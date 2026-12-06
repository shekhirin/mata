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

use mata_core::format::media::scan as scan_media;
use mata_core::{
    DiskFile, MataError, MediaApplied, MediaScan, MediaStamp, ServerSupport, StudyDaysServer,
};
use mata_sync::client::{ClientError, ClientMediaState, ClientVersion, ScannedMedia};
use mata_sync::framing::{ORIGINAL_SIZE_HEADER_NAME, SYNC_HEADER_NAME};
use mata_sync::{
    LayerOutcome, ReplayCheckpointsOutcome, SYNC_DB_BYTES_MAX, StudyDaysOutcome, SyncClient,
    SyncEndpoint, SyncOutcome, SyncRequest, SyncResponse, SyncTransport, TransportError,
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

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SyncReport {
    pub collection: CollectionSyncOutcome,
    pub media_synced: bool,
    /// The exchange of study days (cards left per day) that follows the collection.
    pub study_days: StudyDaysSync,
    pub layer: LayerSync,
    /// The server moved this account to another sync host (AnkiWeb answers `meta` with 308
    /// Permanent Redirect). Persist it as the endpoint, together with the host key, and use
    /// it for every later sync, including the full sync a `FullSyncRequired` asks for.
    pub new_endpoint: Option<String>,
}

/// The Mata layer exchange (history, schema changes) with a Mata server.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum LayerSync {
    /// The collection still needs a full sync, which comes first.
    NotAttempted,
    /// Not a Mata server: the collection syncs in Anki's format only.
    Unsupported,
    Exchanged {
        schema_changes_applied: u64,
        rows_received: u64,
        /// Anki rows found to differ from the server's after the sync, which one more
        /// sync then carried.
        rows_repaired: u64,
        schema_in_sync: bool,
    },
    /// The exchange failed; the Anki sync went ahead on its own, and the next sync
    /// retries the exchange. A schema change the server lacks then still needs a full
    /// sync, which the collection outcome reports.
    Failed { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum StudyDaysSync {
    /// The collection still needs a full sync, which comes first.
    NotAttempted,
    Exchanged,
    /// Not a Mata sync server: this device stops recording study days.
    Unsupported,
    /// The collection synced but the study days did not; the next sync retries. Not an
    /// error of the whole sync, whose collection changes are already committed on both
    /// sides.
    Failed {
        message: String,
    },
}

/// What the sync server offers beyond Anki's protocol, as its last answers showed.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct ServerFeatures {
    pub study_days: FeatureSupport,
    /// Why the last study-days exchange failed, while the next sync has yet to retry it.
    pub study_days_error: Option<String>,
}

/// The study days this device holds (`mata_core::study_days`).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct StudyDaysInfo {
    /// First tracked day, as days since 1970-01-01 of its local date.
    pub since: i32,
    pub records: Vec<StudyDayInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct StudyDayInfo {
    pub day: i32,
    /// Fewest reviews and learning cards any device saw left that day.
    pub cards_left: u32,
}

pub(crate) fn study_days(state: &State) -> FfiResult<Option<StudyDaysInfo>> {
    Ok(state.col.sidecar().study_days()?.map(|days| StudyDaysInfo {
        since: days.since.0,
        records: days
            .records
            .iter()
            .map(|r| StudyDayInfo {
                day: r.day.0,
                cards_left: r.cards_left,
            })
            .collect(),
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FeatureSupport {
    /// No sync has reached the server since login.
    Unknown,
    Supported,
    Unsupported,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum FullSyncDirection {
    Upload,
    Download,
}

// ---- transports ------------------------------------------------------------------------

/// Plain-HTTP client for tests and LAN servers. HTTPS is left to the app's transport:
/// the workspace deliberately ships no TLS stack.
pub(crate) struct PlainHttp {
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

pub(crate) enum Http {
    App(Arc<dyn SyncHttpTransport>),
    Plain(PlainHttp),
}

impl Http {
    pub(crate) fn new(app: Option<Arc<dyn SyncHttpTransport>>) -> FfiResult<Self> {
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

/// Identifies as an upstream-compatible client so AnkiWeb accepts it (it rejects
/// unknown client names and malformed version strings with HTTP 400), with Mata's own
/// name and version in the free-form build-hash slot so it stays recognizable.
pub(crate) fn client_version() -> ClientVersion {
    ClientVersion::upstream(
        "anki",
        mata_sync::UPSTREAM_ANKI_VERSION,
        &format!("mata-{}", env!("CARGO_PKG_VERSION")),
        std::env::consts::OS,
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

/// The W3C `traceparent` header every request of one sync operation carries, so a
/// Mata server files them, media phase included, under one trace. Only random ids:
/// the app exports no spans, and servers that do not trace (AnkiWeb) ignore it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TraceParent(String);

impl TraceParent {
    pub(crate) const HEADER: &'static str = "traceparent";

    pub(crate) fn new() -> Self {
        let trace = (u128::from(random_u64()) << 64) | u128::from(random_u64());
        // Version 00, sampled: a server that traces at all keeps the whole sync.
        Self(format!("00-{trace:032x}-{:016x}-01", random_u64()))
    }
}

/// Process-seeded randomness from std's hasher keys, which is all ids need: they only
/// have to differ, and nothing about them is secret. All-zero ids (invalid, so a
/// server starts its own trace) are as likely as any other 64-bit value.
fn random_u64() -> u64 {
    use std::hash::{BuildHasher, RandomState};
    RandomState::new().hash_one(())
}

/// Adapts an HTTP transport to `mata-sync`'s framed requests, reporting progress and
/// honouring cancellation between requests.
pub(crate) struct Transport<'a> {
    http: &'a Http,
    pub(crate) trace: TraceParent,
    base: String,
    /// The endpoint the caller configured; `base` differs after a followed redirect.
    configured: String,
    cancel: Option<&'a SyncCancellation>,
    listener: Option<&'a dyn SyncProgressListener>,
    stage: SyncStage,
    completed: u64,
    chunks_sent: u64,
    chunks_received: u64,
    /// The transport error behind the last `Disconnected`, so callers see e.g. `Unsupported`
    /// rather than a generic network failure.
    pub(crate) failure: Option<MataFfiError>,
}

impl<'a> Transport<'a> {
    pub(crate) fn new(
        http: &'a Http,
        endpoint: &str,
        cancel: Option<&'a SyncCancellation>,
        listener: Option<&'a dyn SyncProgressListener>,
        trace: TraceParent,
    ) -> FfiResult<Self> {
        let base = base_url(endpoint)?;
        Ok(Self {
            http,
            trace,
            configured: base.clone(),
            base,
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

    /// The redirect target the app should persist, if a redirect was followed.
    fn new_endpoint(&self) -> Option<String> {
        (self.base != self.configured).then(|| self.base.clone())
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
        headers.push(HttpHeader {
            name: TraceParent::HEADER.to_string(),
            value: self.trace.0.clone(),
        });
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
        let header = |name: &str| {
            response
                .headers
                .iter()
                .find(|h| h.name.eq_ignore_ascii_case(name))
                .map(|h| h.value.clone())
        };
        let original_size = header(ORIGINAL_SIZE_HEADER_NAME).and_then(|v| v.parse().ok());
        let location = header("location");
        Ok(SyncResponse {
            status: response.status,
            body: response.body,
            original_size,
            location,
        })
    }

    fn redirect(&mut self, endpoint: &str) -> Result<(), TransportError> {
        let target = base_url(endpoint).map_err(|err| TransportError::Redirect(err.to_string()))?;
        // The host key travels with every request: never let a redirect downgrade TLS.
        if self.base.starts_with("https://") && !target.starts_with("https://") {
            return Err(TransportError::Redirect(format!(
                "refusing to move from {} to insecure {target}",
                self.base
            )));
        }
        self.base = target;
        Ok(())
    }
}

// ---- errors ----------------------------------------------------------------------------

pub(crate) fn map_client_error(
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
            status: 401 | 403, ..
        } => MataFfiError::Auth {
            message: "Login expired or rejected — sign in again".to_string(),
        },
        ClientError::Http { status, message } => MataFfiError::Sync {
            message: http_summary(status, &message),
        },
        ClientError::Core(core) => core.into(),
        other => MataFfiError::Sync {
            message: other.to_string(),
        },
    }
}

/// Longest server text shown to the user; error pages (nginx, proxies) can be kilobytes.
const HTTP_SUMMARY_CHARS_MAX: usize = 200;

/// A one-line, user-facing description of a failed sync request. Servers and proxies
/// answer errors with HTML pages, which must not be dumped into the UI verbatim: keep the
/// page's `<title>` (or its text), collapse whitespace and cap the length.
pub(crate) fn http_summary(status: u16, body: &str) -> String {
    if (500..600).contains(&status) {
        return format!("Server error {status} — try again later");
    }
    let title = body.find("<title>").and_then(|start| {
        let rest = &body[start + "<title>".len()..];
        rest.find("</title>").map(|end| &rest[..end])
    });
    let mut text = String::new();
    let mut in_tag = false;
    for ch in title.unwrap_or(body).chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                text.push(' ');
            }
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let reason: String = collapsed.chars().take(HTTP_SUMMARY_CHARS_MAX).collect();
    let ellipsis = if collapsed.chars().count() > HTTP_SUMMARY_CHARS_MAX {
        "…"
    } else {
        ""
    };
    if reason.is_empty() {
        format!("Server answered {status}")
    } else if reason.starts_with(&status.to_string()) {
        format!("Server answered {reason}{ellipsis}")
    } else {
        format!("Server answered {status}: {reason}{ellipsis}")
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
    // Absent in states written before the scan cache existed: the next sync hashes the
    // folder once and fills it.
    let scanned = match value.get("scanned") {
        None => BTreeMap::new(),
        Some(raw) => {
            let rows: BTreeMap<String, (u64, i64, String)> =
                serde_json::from_value(raw.clone()).map_err(MataError::from)?;
            rows.into_iter()
                .map(|(fname, (len, modified, sha1))| {
                    (
                        fname,
                        ScannedMedia {
                            stamp: MediaStamp { len, modified },
                            sha1,
                        },
                    )
                })
                .collect()
        }
    };
    Ok(ClientMediaState {
        last_usn,
        synced,
        scanned,
    })
}

pub(crate) fn store_media_state(state: &State, media: &ClientMediaState) -> FfiResult<()> {
    let scanned: BTreeMap<&str, (u64, i64, &str)> = media
        .scanned
        .iter()
        .map(|(fname, s)| {
            (
                fname.as_str(),
                (s.stamp.len, s.stamp.modified, s.sha1.as_str()),
            )
        })
        .collect();
    let value = serde_json::json!({
        "last_usn": media.last_usn,
        "synced": media.synced,
        "scanned": scanned,
    });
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
    let mut t = Transport::new(&http, endpoint, None, None, TraceParent::new())?;
    let client = SyncClient::login(&mut t, username, password, client_version())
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

/// What a collection sync leaves for the media phase. Media runs off the collection
/// worker (see [`sync_media_detached`]): a large media folder can take minutes, and the
/// app must stay usable meanwhile — upstream likewise syncs media separately.
pub(crate) struct MediaPlan {
    /// Sync base for media: the account's host after any redirect `meta` followed.
    pub base: String,
    /// The collection phase's trace: media is the same sync.
    pub trace: TraceParent,
    pub state: ClientMediaState,
    pub index: MediaIndexWork,
}

/// The media index's part of a media sync: the folder is hashed off the collection
/// worker together with the sync, and what both found is recorded back on it.
pub(crate) enum MediaIndexWork {
    /// What the folder held when the index last looked; scanning failed or has not run.
    Unscanned(BTreeMap<String, DiskFile>),
    Scanned {
        scan: MediaScan,
        /// What media sync wrote and deleted, as far as it got.
        applied: Vec<MediaApplied>,
    },
}

/// Records what the media phase found and did in the media index. The scan goes first:
/// it is the folder before the sync touched it.
pub(crate) fn record_media_index(state: &mut State, index: &MediaIndexWork) -> FfiResult<()> {
    let MediaIndexWork::Scanned { scan, applied } = index else {
        return Ok(());
    };
    let clock = state.clock.as_ref();
    state.col.apply_media_scan(scan, clock)?;
    state.col.apply_media_sync(applied, clock)?;
    Ok(())
}

/// The collection part of a sync, run on the collection worker.
pub(crate) struct CollectionPhase {
    pub report: SyncReport,
    pub media: Option<MediaPlan>,
}

fn media_plan(
    state: &State,
    settings: &SyncSettings,
    t: &Transport<'_>,
) -> FfiResult<Option<MediaPlan>> {
    if !settings.sync_media {
        return Ok(None);
    }
    Ok(Some(MediaPlan {
        base: t.base.clone(),
        trace: t.trace.clone(),
        state: load_media_state(state)?,
        index: MediaIndexWork::Unscanned(state.col.media_disk_state()?),
    }))
}

/// Media sync, off the collection worker, through its own handle on the media folder.
/// `plan.state` reflects every completed batch even when this fails, so callers persist
/// it either way.
pub(crate) fn sync_media_detached(
    media_root: &std::path::Path,
    settings: &SyncSettings,
    plan: &mut MediaPlan,
    transport: Option<Arc<dyn SyncHttpTransport>>,
    listener: Option<&dyn SyncProgressListener>,
    cancel: Option<&SyncCancellation>,
) -> FfiResult<()> {
    let http = Http::new(transport)?;
    // No listener on the transport: its per-request reports carry no totals and would
    // flicker the UI between "N/M" and an indeterminate state.
    let mut t = Transport::new(&http, &plan.base, cancel, None, plan.trace.clone())?;
    let mut media = mata_core::FsMediaStore::open_dir_tagged(media_root, "sync")?;
    // The index's hashes replace the client's scan, so a file edited under the same
    // name (which keeps Anki's size-and-mtime check guessing) is hashed and uploaded.
    if let MediaIndexWork::Unscanned(base) = &mut plan.index {
        let scan = scan_media(std::mem::take(base), &media)?;
        plan.state.adopt_scan(&scan.on_disk);
        plan.index = MediaIndexWork::Scanned {
            scan,
            applied: Vec::new(),
        };
    }
    let mut applied = Vec::new();
    let client = SyncClient::from_host_key(&settings.host_key, client_version());
    let report = |stage: SyncStage, completed: u64, total: Option<u64>| {
        if let Some(listener) = listener {
            listener.on_progress(SyncProgress {
                stage,
                completed,
                total,
                chunks_sent: 0,
                chunks_received: 0,
            });
        }
    };
    let synced = client
        .sync_media_logged(
            &mut t,
            &mut media,
            &mut plan.state,
            &mut |p| report(SyncStage::Media, p.done, Some(p.total)),
            &mut applied,
        )
        .map_err(|err| map_client_error(err, cancel, t.failure.take()));
    if let MediaIndexWork::Scanned { applied: log, .. } = &mut plan.index {
        log.extend(applied);
    }
    synced?;
    report(SyncStage::Finished, 0, None);
    Ok(())
}

/// Shares study days once the collection is in sync. Only a 404 says the server lacks
/// them; any other failure leaves the device recording, to retry on the next sync.
fn exchange_study_days(
    state: &State,
    client: &SyncClient,
    t: &mut Transport<'_>,
    cancel: Option<&SyncCancellation>,
) -> FfiResult<StudyDaysSync> {
    let sidecar = state.col.sidecar();
    let (support, result) = match client.sync_study_days(t, &state.col) {
        Ok(StudyDaysOutcome::Exchanged { .. }) => {
            (ServerSupport::Supported, StudyDaysSync::Exchanged)
        }
        Ok(StudyDaysOutcome::Unsupported) => {
            (ServerSupport::Unsupported, StudyDaysSync::Unsupported)
        }
        Err(err) => {
            let message = map_client_error(err, cancel, t.failure.take()).to_string();
            let Some(held) = sidecar.study_days_server()? else {
                // Nothing known about this server yet: the next sync asks again.
                return Ok(StudyDaysSync::Failed { message });
            };
            sidecar.set_study_days_server(&StudyDaysServer {
                last_error: Some(message.clone()),
                ..held
            })?;
            return Ok(StudyDaysSync::Failed { message });
        }
    };
    sidecar.set_study_days_server(&StudyDaysServer {
        endpoint: t.base.clone(),
        support,
        last_error: None,
    })?;
    Ok(result)
}

/// Hands the server the replay checkpoints recorded since the last sync, last of the
/// collection phase so the server already holds every answer and layer row they describe.
/// Only a server that took the study days is asked. A failure keeps them for the next sync
/// rather than failing this one: they are diagnostics, not the user's data.
fn send_replay_checkpoints(
    state: &State,
    client: &SyncClient,
    t: &mut Transport<'_>,
    study_days: &StudyDaysSync,
) -> FfiResult<()> {
    if !matches!(study_days, StudyDaysSync::Exchanged) {
        return Ok(());
    }
    let sidecar = state.col.sidecar();
    let pending = sidecar.replay_checkpoints()?;
    if pending.is_empty() {
        return Ok(());
    }
    match client.send_replay_checkpoints(t, &pending) {
        Ok(ReplayCheckpointsOutcome::Stored | ReplayCheckpointsOutcome::Unsupported) => {
            let ids: Vec<i64> = pending.iter().map(|c| c.revlog_id).collect();
            sidecar.delete_replay_checkpoints(&ids)?;
        }
        Err(_) => {
            t.failure.take();
        }
    }
    Ok(())
}

/// Whether a layer exchange checks the Anki rows against the server's: only right
/// after a successful Anki sync, when both sides should agree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LayerCheck {
    Skip,
    AfterSync,
}

fn exchange_layer(
    state: &mut State,
    client: &SyncClient,
    t: &mut Transport<'_>,
    server: &str,
    cancel: Option<&SyncCancellation>,
    check: LayerCheck,
) -> FfiResult<LayerSync> {
    let outcome = match check {
        LayerCheck::Skip => client.sync_layer(t, &state.col, server, state.clock.as_ref()),
        LayerCheck::AfterSync => {
            client.sync_layer_after_sync(t, &state.col, server, state.clock.as_ref())
        }
    };
    Ok(match outcome {
        Ok(LayerOutcome::Unsupported) => LayerSync::Unsupported,
        Ok(LayerOutcome::Exchanged {
            ops_replayed,
            rows_changed,
            rows_repaired,
            schema_in_sync,
        }) => {
            if ops_replayed > 0 {
                // Notes were re-laid out under the app's caches.
                after_collection_change(state)?;
            }
            LayerSync::Exchanged {
                schema_changes_applied: ops_replayed as u64,
                rows_received: rows_changed as u64,
                rows_repaired: rows_repaired as u64,
                schema_in_sync,
            }
        }
        Err(err) => LayerSync::Failed {
            message: map_client_error(err, cancel, t.failure.take()).to_string(),
        },
    })
}

/// `later` with `earlier`'s counts added: one sync's exchanges reported as one.
fn add_layer(earlier: LayerSync, later: LayerSync) -> LayerSync {
    let LayerSync::Exchanged {
        schema_changes_applied: ops,
        rows_received: rows,
        rows_repaired: repaired,
        ..
    } = earlier
    else {
        return later;
    };
    match later {
        LayerSync::Exchanged {
            schema_changes_applied,
            rows_received,
            rows_repaired,
            schema_in_sync,
        } => LayerSync::Exchanged {
            schema_changes_applied: ops + schema_changes_applied,
            rows_received: rows + rows_received,
            rows_repaired: repaired + rows_repaired,
            schema_in_sync,
        },
        other => other,
    }
}

pub(crate) fn server_features(state: &State) -> FfiResult<ServerFeatures> {
    let server = state.col.sidecar().study_days_server()?;
    Ok(ServerFeatures {
        study_days: match server.as_ref().map(|s| s.support) {
            None => FeatureSupport::Unknown,
            Some(ServerSupport::Supported) => FeatureSupport::Supported,
            Some(ServerSupport::Unsupported) => FeatureSupport::Unsupported,
        },
        study_days_error: server.and_then(|s| s.last_error),
    })
}

pub(crate) fn sync(
    state: &mut State,
    settings: &SyncSettings,
    transport: Option<Arc<dyn SyncHttpTransport>>,
    listener: Option<&dyn SyncProgressListener>,
    cancel: Option<&SyncCancellation>,
) -> FfiResult<CollectionPhase> {
    let http = Http::new(transport)?;
    let mut t = Transport::new(
        &http,
        &settings.endpoint,
        cancel,
        listener,
        TraceParent::new(),
    )?;
    t.report(SyncStage::Connecting);
    let client = SyncClient::from_host_key(&settings.host_key, client_version());
    let mut outcome = client.sync(
        &mut t,
        &mut state.col,
        state.clock.as_ref(),
        state.rng.as_mut(),
    );
    // Anki answers a schema change on either side with a full sync. A Mata server can
    // replay the change instead: exchange the layer and, if that brought both schemas
    // together, sync again. Only on this path, so Anki servers see exactly Anki's
    // request sequence. Not when just one side is empty (no cards): that is a first
    // upload or download, where a full sync loses nothing. Both empty still hold decks
    // and notetypes a full sync would discard.
    let mut layer = None;
    if let Err(ClientError::FullSyncRequired {
        server_empty,
        local_empty,
    }) = outcome
        && server_empty == local_empty
    {
        let exchanged = exchange_layer(
            state,
            &client,
            &mut t,
            &settings.endpoint,
            cancel,
            LayerCheck::Skip,
        )?;
        if matches!(
            exchanged,
            LayerSync::Exchanged {
                schema_in_sync: true,
                ..
            }
        ) {
            outcome = client.sync(
                &mut t,
                &mut state.col,
                state.clock.as_ref(),
                state.rng.as_mut(),
            );
        }
        layer = Some(exchanged);
    }
    let mut layer = layer.unwrap_or(LayerSync::NotAttempted);
    let mut collection = match outcome {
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
            return Ok(CollectionPhase {
                report: SyncReport {
                    collection: CollectionSyncOutcome::FullSyncRequired {
                        upload_ok: !local_empty,
                        download_ok: !server_empty,
                    },
                    media_synced: false,
                    study_days: StudyDaysSync::NotAttempted,
                    layer,
                    new_endpoint: t.new_endpoint(),
                },
                media: None,
            });
        }
        Err(err) => return Err(map_client_error(err, cancel, t.failure.take())),
    };
    let study_days = exchange_study_days(state, &client, &mut t, cancel)?;
    // After the Anki sync, so history recorded while merging it reaches the server. A
    // server already found not to be Mata's is not asked twice.
    if !matches!(layer, LayerSync::Unsupported) {
        layer = add_layer(
            layer,
            exchange_layer(
                state,
                &client,
                &mut t,
                &settings.endpoint,
                cancel,
                LayerCheck::AfterSync,
            )?,
        );
        // Repaired rows wait in Anki's own sync state (pending here, re-stamped there):
        // one more sync carries them, and its layer exchange what that merge recorded.
        // Unchecked, so a sync is at most this one extra round.
        if let LayerSync::Exchanged {
            rows_repaired: 1.., ..
        } = layer
        {
            match client.sync(
                &mut t,
                &mut state.col,
                state.clock.as_ref(),
                state.rng.as_mut(),
            ) {
                Ok(SyncOutcome::NoChanges) => {}
                Ok(SyncOutcome::Normal { usn }) => {
                    after_collection_change(state)?;
                    collection = CollectionSyncOutcome::Synced { usn };
                }
                Err(err) => return Err(map_client_error(err, cancel, t.failure.take())),
            }
            layer = add_layer(
                layer,
                exchange_layer(
                    state,
                    &client,
                    &mut t,
                    &settings.endpoint,
                    cancel,
                    LayerCheck::Skip,
                )?,
            );
        }
    }
    send_replay_checkpoints(state, &client, &mut t, &study_days)?;
    let media = media_plan(state, settings, &t)?;
    if media.is_none() {
        t.report(SyncStage::Finished);
    }
    Ok(CollectionPhase {
        report: SyncReport {
            collection,
            media_synced: false,
            study_days,
            layer,
            new_endpoint: t.new_endpoint(),
        },
        media,
    })
}

pub(crate) fn full_sync(
    state: &mut State,
    settings: &SyncSettings,
    direction: FullSyncDirection,
    transport: Option<Arc<dyn SyncHttpTransport>>,
    listener: Option<&dyn SyncProgressListener>,
    cancel: Option<&SyncCancellation>,
) -> FfiResult<CollectionPhase> {
    let http = Http::new(transport)?;
    let mut t = Transport::new(
        &http,
        &settings.endpoint,
        cancel,
        listener,
        TraceParent::new(),
    )?;
    t.report(SyncStage::Connecting);
    let client = SyncClient::from_host_key(&settings.host_key, client_version());
    let result = match direction {
        FullSyncDirection::Upload => {
            client.full_upload(&mut t, &mut state.col, state.clock.as_ref())
        }
        FullSyncDirection::Download => client.full_download(&mut t, &mut state.col),
    };
    result.map_err(|err| map_client_error(err, cancel, t.failure.take()))?;
    after_collection_change(state)?;
    let study_days = exchange_study_days(state, &client, &mut t, cancel)?;
    // Both sides hold the same collection now; the layer catches up on history.
    let layer = exchange_layer(
        state,
        &client,
        &mut t,
        &settings.endpoint,
        cancel,
        LayerCheck::Skip,
    )?;
    send_replay_checkpoints(state, &client, &mut t, &study_days)?;
    let media = media_plan(state, settings, &t)?;
    if media.is_none() {
        t.report(SyncStage::Finished);
    }
    Ok(CollectionPhase {
        report: SyncReport {
            collection: CollectionSyncOutcome::FullSynced { direction },
            media_synced: false,
            study_days,
            layer,
            new_endpoint: t.new_endpoint(),
        },
        media,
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
