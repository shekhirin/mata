//! Anki Sync v11 collection + media sync, driven by `mata-sync`'s client.
//!
//! Design: a sync needs the collection for its whole duration (the client rolls the
//! collection back on any failure), exactly as upstream holds its collection lock while
//! syncing. It therefore runs as one job on the collection's dedicated worker thread, so
//! other calls simply queue behind it; the worker is an owning thread, not an async runtime
//! thread, which is where AGENTS.md allows blocking I/O. HTTP goes through
//! [`SyncHttpTransport`]: the apps implement it with `URLSession` (system TLS, proxies,
//! ATS), and Rust ships a plain-HTTP client for tests and LAN `mata-server`s. Cancellation
//! is checked before every request; the client then restores the collection.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use mata_core::MataError;
use mata_sync::client::{ClientError, ClientMediaState};
use mata_sync::framing::{ORIGINAL_SIZE_HEADER_NAME, SYNC_HEADER_NAME};
use mata_sync::{
    SYNC_DB_BYTES_MAX, SyncClient, SyncEndpoint, SyncOutcome, SyncRequest, SyncResponse,
    SyncTransport, TransportError,
};

use crate::error::{FfiResult, MataFfiError};
use crate::worker::State;

/// Sidecar (`mata_state.db`) key holding what the client knows of the server's media.
const MEDIA_STATE_KEY: &str = "media_sync_state";
const CANCELLED: &str = "sync cancelled";

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SyncSettings {
    /// Sync server base URL (AnkiWeb, `anki-sync-server`, or `mata-server`).
    pub endpoint: String,
    /// From [`sync_login`]; store it (e.g. in the Keychain) instead of the password.
    pub host_key: String,
    pub sync_media: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SyncStage {
    Connecting,
    Changes,
    FullUpload,
    FullDownload,
    Media,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct SyncProgress {
    pub stage: SyncStage,
    /// Requests completed in this stage.
    pub completed: u64,
    /// `None` while the total is unknown (the protocol announces no counts).
    pub total: Option<u64>,
    pub chunks_sent: u64,
    pub chunks_received: u64,
}

/// Progress updates during a sync, delivered on the collection's worker thread.
#[uniffi::export(with_foreign)]
pub trait SyncProgressListener: Send + Sync {
    fn on_progress(&self, progress: SyncProgress);
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HttpHeader {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<HttpHeader>,
    pub body: Vec<u8>,
}

/// Blocking HTTP POST used by sync. Called on the collection worker thread (never the main
/// thread), so an implementation may block until the response arrives. Return an error
/// only when no HTTP response was received.
#[uniffi::export(with_foreign)]
pub trait SyncHttpTransport: Send + Sync {
    fn post(
        &self,
        url: String,
        headers: Vec<HttpHeader>,
        body: Vec<u8>,
    ) -> Result<HttpResponse, MataFfiError>;
}

/// Cancels a running sync from any thread.
#[derive(Debug, Default, uniffi::Object)]
pub struct SyncCancellation {
    cancelled: AtomicBool,
}

#[uniffi::export]
impl SyncCancellation {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CollectionSyncOutcome {
    NoChanges,
    Synced {
        usn: i64,
    },
    /// A full upload or download replaced one side with the other.
    FullSynced {
        direction: FullSyncDirection,
    },
    /// Schemas diverged: call `full_sync` with the direction the user picks. A direction is
    /// offered only when it would not wipe a non-empty side by an empty one.
    FullSyncRequired {
        upload_ok: bool,
        download_ok: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct SyncReport {
    pub collection: CollectionSyncOutcome,
    pub media_synced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FullSyncDirection {
    Upload,
    Download,
}

// ---- transports ------------------------------------------------------------------------

/// Plain-HTTP client for tests and LAN servers. HTTPS is left to the app's transport:
/// the workspace deliberately ships no TLS stack.
struct PlainHttp {
    runtime: tokio::runtime::Runtime,
}

impl PlainHttp {
    fn new() -> FfiResult<Self> {
        Ok(Self {
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        })
    }

    fn post(&self, url: &str, headers: &[HttpHeader], body: Vec<u8>) -> FfiResult<HttpResponse> {
        use http_body_util::{BodyExt, Full, Limited};
        use hyper::body::Bytes;
        use hyper_util::client::legacy::Client;
        use hyper_util::rt::TokioExecutor;

        let uri: hyper::Uri = url
            .parse()
            .map_err(|err| MataFfiError::invalid(format!("invalid sync url {url}: {err}")))?;
        if uri.scheme_str() != Some("http") {
            return Err(MataFfiError::Unsupported {
                message: format!(
                    "{url}: the built-in transport speaks plain HTTP only; pass a \
                     SyncHttpTransport (URLSession) for HTTPS servers such as AnkiWeb"
                ),
            });
        }
        self.runtime.block_on(async move {
            let client = Client::builder(TokioExecutor::new()).build_http::<Full<Bytes>>();
            let mut request = hyper::Request::post(uri);
            for h in headers {
                request = request.header(h.name.as_str(), h.value.as_str());
            }
            let request = request
                .body(Full::new(Bytes::from(body)))
                .map_err(|err| MataFfiError::invalid(format!("building request: {err}")))?;
            let response = client
                .request(request)
                .await
                .map_err(|err| MataFfiError::Network {
                    message: err.to_string(),
                })?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    Some(HttpHeader {
                        name: name.as_str().to_string(),
                        value: value.to_str().ok()?.to_string(),
                    })
                })
                .collect();
            // A full download carries at most one collection, compressed.
            let body = Limited::new(response.into_body(), SYNC_DB_BYTES_MAX)
                .collect()
                .await
                .map_err(|err| MataFfiError::Network {
                    message: format!("reading response: {err}"),
                })?
                .to_bytes()
                .to_vec();
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }
}

enum Http {
    App(Arc<dyn SyncHttpTransport>),
    Plain(PlainHttp),
}

impl Http {
    fn new(app: Option<Arc<dyn SyncHttpTransport>>) -> FfiResult<Self> {
        Ok(match app {
            Some(app) => Http::App(app),
            None => Http::Plain(PlainHttp::new()?),
        })
    }

    fn post(&self, url: &str, headers: Vec<HttpHeader>, body: Vec<u8>) -> FfiResult<HttpResponse> {
        match self {
            Http::App(app) => app.post(url.to_string(), headers, body),
            Http::Plain(plain) => plain.post(url, &headers, body),
        }
    }
}

fn client_version() -> String {
    // Upstream's `name,version,platform` shape.
    format!(
        "mata,{} (ffi),{}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    )
}

fn base_url(endpoint: &str) -> FfiResult<String> {
    let trimmed = endpoint.trim();
    if !(trimmed.starts_with("http://") || trimmed.starts_with("https://")) {
        return Err(MataFfiError::invalid(format!(
            "sync endpoint {endpoint:?} must be an http(s) URL"
        )));
    }
    Ok(if trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/")
    })
}

fn stage_of(endpoint: SyncEndpoint) -> SyncStage {
    match endpoint {
        SyncEndpoint::HostKey | SyncEndpoint::Meta => SyncStage::Connecting,
        SyncEndpoint::Upload => SyncStage::FullUpload,
        SyncEndpoint::Download => SyncStage::FullDownload,
        e if e.is_media() => SyncStage::Media,
        _ => SyncStage::Changes,
    }
}

/// Adapts an HTTP transport to `mata-sync`'s framed requests, reporting progress and
/// honouring cancellation between requests.
struct Transport<'a> {
    http: &'a Http,
    base: String,
    cancel: Option<&'a SyncCancellation>,
    listener: Option<&'a dyn SyncProgressListener>,
    stage: SyncStage,
    completed: u64,
    chunks_sent: u64,
    chunks_received: u64,
    /// The transport error behind the last `Disconnected`, so callers see e.g. `Unsupported`
    /// rather than a generic network failure.
    failure: Option<MataFfiError>,
}

impl<'a> Transport<'a> {
    fn new(
        http: &'a Http,
        endpoint: &str,
        cancel: Option<&'a SyncCancellation>,
        listener: Option<&'a dyn SyncProgressListener>,
    ) -> FfiResult<Self> {
        Ok(Self {
            http,
            base: base_url(endpoint)?,
            cancel,
            listener,
            stage: SyncStage::Connecting,
            completed: 0,
            chunks_sent: 0,
            chunks_received: 0,
            failure: None,
        })
    }

    fn report(&self, stage: SyncStage) {
        if let Some(listener) = self.listener {
            listener.on_progress(SyncProgress {
                stage,
                completed: self.completed,
                total: None,
                chunks_sent: self.chunks_sent,
                chunks_received: self.chunks_received,
            });
        }
    }

    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(SyncCancellation::is_cancelled)
    }
}

impl SyncTransport for Transport<'_> {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        if self.cancelled() {
            return Err(TransportError::Disconnected(CANCELLED.to_string()));
        }
        let stage = stage_of(request.endpoint);
        if stage != self.stage {
            self.stage = stage;
            self.completed = 0;
        }
        let mut headers = vec![HttpHeader {
            name: "Content-Type".to_string(),
            value: "application/octet-stream".to_string(),
        }];
        if let Some(header) = &request.header {
            headers.push(HttpHeader {
                name: SYNC_HEADER_NAME.to_string(),
                value: header.to_json(),
            });
        }
        let url = format!("{}{}", self.base, request.endpoint.path());
        let response = match self.http.post(&url, headers, request.body) {
            Ok(response) => response,
            Err(err) => {
                let message = err.to_string();
                self.failure = Some(err);
                return Err(TransportError::Disconnected(message));
            }
        };
        match request.endpoint {
            SyncEndpoint::Chunk => self.chunks_received += 1,
            SyncEndpoint::ApplyChunk => self.chunks_sent += 1,
            _ => {}
        }
        self.completed += 1;
        self.report(stage);
        let original_size = response
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(ORIGINAL_SIZE_HEADER_NAME))
            .and_then(|h| h.value.parse().ok());
        Ok(SyncResponse {
            status: response.status,
            body: response.body,
            original_size,
        })
    }
}

// ---- errors ----------------------------------------------------------------------------

fn map_client_error(
    err: ClientError,
    cancel: Option<&SyncCancellation>,
    transport_failure: Option<MataFfiError>,
) -> MataFfiError {
    if cancel.is_some_and(SyncCancellation::is_cancelled) {
        return MataFfiError::Cancelled {
            message: CANCELLED.to_string(),
        };
    }
    if let (ClientError::Transport(_), Some(failure)) = (&err, transport_failure) {
        return failure;
    }
    match err {
        ClientError::Transport(TransportError::Disconnected(message)) => {
            MataFfiError::Network { message }
        }
        ClientError::Http {
            status: 401 | 403,
            message,
        } => MataFfiError::Auth {
            message: format!("server rejected the credentials: {message}"),
        },
        ClientError::Core(core) => core.into(),
        other => MataFfiError::Sync {
            message: other.to_string(),
        },
    }
}

// ---- media state -----------------------------------------------------------------------

fn load_media_state(state: &State) -> FfiResult<ClientMediaState> {
    let Some(raw) = state.col.sidecar().get_meta(MEDIA_STATE_KEY)? else {
        return Ok(ClientMediaState::default());
    };
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(MataError::from)?;
    let last_usn = value["last_usn"]
        .as_i64()
        .ok_or_else(|| MataFfiError::invalid("media sync state lacks last_usn"))?;
    let synced: BTreeMap<String, String> =
        serde_json::from_value(value["synced"].clone()).map_err(MataError::from)?;
    Ok(ClientMediaState { last_usn, synced })
}

fn store_media_state(state: &State, media: &ClientMediaState) -> FfiResult<()> {
    let value = serde_json::json!({ "last_usn": media.last_usn, "synced": media.synced });
    state
        .col
        .sidecar()
        .put_meta(MEDIA_STATE_KEY, &value.to_string())?;
    Ok(())
}

// ---- operations ------------------------------------------------------------------------

/// Exchanges credentials for a host key. Touches no collection.
pub(crate) fn login(
    endpoint: &str,
    username: &str,
    password: &str,
    transport: Option<Arc<dyn SyncHttpTransport>>,
) -> FfiResult<String> {
    let http = Http::new(transport)?;
    let mut t = Transport::new(&http, endpoint, None, None)?;
    let client = SyncClient::login(&mut t, username, password, &client_version())
        .map_err(|err| map_client_error(err, None, t.failure.take()))?;
    Ok(client.host_key().to_string())
}

/// After any change of collection contents from a sync: caches built from the old contents
/// are invalid, and undo must not cross a sync boundary (the server has the old rows).
fn after_collection_change(state: &mut State) -> FfiResult<()> {
    state.notetype_styles = None;
    state.col.sidecar().clear_undo_checkpoints()?;
    Ok(())
}

fn sync_media_if_requested(
    state: &mut State,
    settings: &SyncSettings,
    client: &SyncClient,
    t: &mut Transport<'_>,
    cancel: Option<&SyncCancellation>,
) -> FfiResult<bool> {
    if !settings.sync_media {
        return Ok(false);
    }
    let mut media_state = load_media_state(state)?;
    let result = client.sync_media(t, &mut state.media, &mut media_state);
    // Persist progress even on failure: the client only advances past completed batches.
    store_media_state(state, &media_state)?;
    result.map_err(|err| map_client_error(err, cancel, t.failure.take()))?;
    Ok(true)
}

pub(crate) fn sync(
    state: &mut State,
    settings: &SyncSettings,
    transport: Option<Arc<dyn SyncHttpTransport>>,
    listener: Option<&dyn SyncProgressListener>,
    cancel: Option<&SyncCancellation>,
) -> FfiResult<SyncReport> {
    let http = Http::new(transport)?;
    let mut t = Transport::new(&http, &settings.endpoint, cancel, listener)?;
    t.report(SyncStage::Connecting);
    let client = SyncClient::from_host_key(&settings.host_key, &client_version());
    let outcome = client.sync(
        &mut t,
        &mut state.col,
        state.clock.as_ref(),
        state.rng.as_mut(),
    );
    let collection = match outcome {
        Ok(SyncOutcome::NoChanges) => CollectionSyncOutcome::NoChanges,
        Ok(SyncOutcome::Normal { usn }) => {
            after_collection_change(state)?;
            CollectionSyncOutcome::Synced { usn }
        }
        Err(ClientError::FullSyncRequired {
            server_empty,
            local_empty,
        }) => {
            // Media follows a full sync, which the user has to choose first.
            t.report(SyncStage::Finished);
            return Ok(SyncReport {
                collection: CollectionSyncOutcome::FullSyncRequired {
                    upload_ok: !local_empty,
                    download_ok: !server_empty,
                },
                media_synced: false,
            });
        }
        Err(err) => return Err(map_client_error(err, cancel, t.failure.take())),
    };
    let media_synced = sync_media_if_requested(state, settings, &client, &mut t, cancel)?;
    t.report(SyncStage::Finished);
    Ok(SyncReport {
        collection,
        media_synced,
    })
}

pub(crate) fn full_sync(
    state: &mut State,
    settings: &SyncSettings,
    direction: FullSyncDirection,
    transport: Option<Arc<dyn SyncHttpTransport>>,
    listener: Option<&dyn SyncProgressListener>,
    cancel: Option<&SyncCancellation>,
) -> FfiResult<SyncReport> {
    let http = Http::new(transport)?;
    let mut t = Transport::new(&http, &settings.endpoint, cancel, listener)?;
    t.report(SyncStage::Connecting);
    let client = SyncClient::from_host_key(&settings.host_key, &client_version());
    let result = match direction {
        FullSyncDirection::Upload => client.full_upload(&mut t, &mut state.col),
        FullSyncDirection::Download => client.full_download(&mut t, &mut state.col),
    };
    result.map_err(|err| map_client_error(err, cancel, t.failure.take()))?;
    after_collection_change(state)?;
    let media_synced = sync_media_if_requested(state, settings, &client, &mut t, cancel)?;
    t.report(SyncStage::Finished);
    Ok(SyncReport {
        collection: CollectionSyncOutcome::FullSynced { direction },
        media_synced,
    })
}

/// Runs `f` on a fresh OS thread and awaits it, keeping network waits off both the caller's
/// executor and the collection worker.
pub(crate) async fn on_thread<T, F>(name: &str, f: F) -> FfiResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> FfiResult<T> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let _ = tx.send(f());
        })?;
    rx.await
        .map_err(|_| MataFfiError::unavailable(format!("{name} thread exited")))?
}
