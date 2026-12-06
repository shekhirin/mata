//! `/sync/*`, `/msync/*` and Mata's own `/mata/v1/*` HTTP front end: framing, authentication, routing
//! to the user's worker. Collection and media work happens on that worker.

use std::io::Write;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use http_body_util::BodyExt;
use http_body_util::channel::{Channel, Sender};
use mata_sync::backup::ResolveRequest;
use mata_sync::framing::{ORIGINAL_SIZE_HEADER_NAME, SYNC_HEADER_NAME, decode_body};
use mata_sync::protocol::{HostKeyRequest, HostKeyResponse, parse_json};
use mata_sync::{SYNC_DB_BYTES_MAX, SyncEndpoint, SyncError, SyncHeader, SyncResponse};

use crate::accounts::Accounts;
use crate::backup::Backups;
use crate::telemetry::{self, Listener};
use crate::users::{UserHandle, Users};

#[derive(Clone)]
pub struct AppState {
    pub accounts: Arc<Accounts>,
    pub users: Arc<Users>,
    pub backups: Arc<Backups>,
    /// The largest collection a full upload may carry, decoded; also the bound on its
    /// encoded body. Caller policy (`--upload-bytes-max`); the default is Anki's
    /// [`SYNC_DB_BYTES_MAX`], which upstream clients also enforce on downloads.
    pub upload_bytes_max: usize,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        // Full syncs stream their collection; the other endpoints are buffered.
        .route("/sync/upload", post(upload_handler))
        .route("/sync/download", post(download_handler))
        .route("/sync/{method}", post(sync_handler))
        .route("/msync/{method}", post(media_handler))
        .route("/mata/v1/{method}", post(mata_handler))
        .route("/health", get(|| async { StatusCode::OK }))
        // A media upload may carry this much (`SyncEndpoint::body_bytes_max`); full
        // uploads stream against `upload_bytes_max` instead.
        .layer(DefaultBodyLimit::max(SYNC_DB_BYTES_MAX))
        .with_state(state)
        .layer(middleware::from_fn_with_state(
            Listener::Sync,
            telemetry::track,
        ))
}

async fn sync_handler(
    State(state): State<AppState>,
    Path(method): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(state, &format!("sync/{method}"), &headers, body).await
}

async fn upload_handler(State(state): State<AppState>, headers: HeaderMap, body: Body) -> Response {
    let user = match authenticate(&state, &headers) {
        Ok(user) => user,
        Err(err) => return to_http(SyncResponse::error(&err)),
    };
    let limit = state.upload_bytes_max;
    // One chunk in flight: the spooling thread writes as fast as the disk allows, so
    // a deeper queue would only hold more of the body in memory.
    let (tx, rx) = tokio::sync::mpsc::channel(1);
    let (_, resp) = tokio::join!(forward_body(body, tx, limit), user.upload(rx, limit));
    to_http(resp)
}

/// Feeds the raw request body to the spooling thread, ending it with an error once it
/// passes `limit` bytes: the bound a buffered body had (`DefaultBodyLimit`).
async fn forward_body(
    body: Body,
    tx: tokio::sync::mpsc::Sender<mata_sync::SyncResult<Bytes>>,
    limit: usize,
) {
    let mut body = body;
    let mut seen: usize = 0;
    loop {
        let chunk = match body.frame().await {
            None => return,
            Some(Err(err)) => Err(SyncError::BadRequest(format!("reading body: {err}"))),
            Some(Ok(frame)) => match frame.into_data() {
                // Trailers carry nothing a sync body needs.
                Err(_) => continue,
                Ok(data) => {
                    seen = seen.saturating_add(data.len());
                    if seen > limit {
                        Err(SyncError::PayloadTooLarge { limit })
                    } else {
                        Ok(data)
                    }
                }
            },
        };
        let last = chunk.is_err();
        if tx.send(chunk).await.is_err() || last {
            return;
        }
    }
}

async fn download_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let user = match authenticate(&state, &headers) {
        Ok(user) => user,
        Err(err) => return to_http(SyncResponse::error(&err)),
    };
    let (file, len) = match user.download(body.to_vec()).await {
        Ok(found) => found,
        Err(err) => return to_http(SyncResponse::error(&err)),
    };
    // One compressed chunk in flight, as for uploads: the encoder waits for the socket.
    let (sender, channel) = Channel::<Bytes, SyncError>::new(1);
    let runtime = tokio::runtime::Handle::current();
    let span = tracing::Span::current();
    tokio::task::spawn_blocking(move || {
        span.in_scope(|| stream_compressed(file, sender, &runtime));
    });
    let mut out = Response::new(Body::new(channel));
    // What a buffered `(StatusCode, Vec<u8>)` answer carried, less its length, which
    // is not known until the encoder finishes.
    out.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    out.headers_mut()
        .insert(ORIGINAL_SIZE_HEADER_NAME, HeaderValue::from(len));
    out
}

/// Compresses `file` into `sender` as `encode_body` does (one zstd frame at its
/// level), aborting the body on failure so the client sees a broken download rather
/// than a short one.
fn stream_compressed(
    file: std::fs::File,
    mut sender: Sender<Bytes, SyncError>,
    runtime: &tokio::runtime::Handle,
) {
    let written = (|| {
        let out = ChannelWriter {
            sender: &mut sender,
            runtime,
        };
        let mut encoder = zstd::stream::write::Encoder::new(out, zstd::DEFAULT_COMPRESSION_LEVEL)?;
        std::io::copy(&mut std::io::BufReader::new(file), &mut encoder)?;
        encoder.finish()?.flush()
    })();
    if let Err(err) = written {
        tracing::warn!(error = %err, "full download stopped");
        sender.abort(SyncError::Internal(format!("streaming download: {err}")));
    }
}

struct ChannelWriter<'a> {
    sender: &'a mut Sender<Bytes, SyncError>,
    runtime: &'a tokio::runtime::Handle,
}

impl Write for ChannelWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let chunk = Bytes::copy_from_slice(buf);
        self.runtime
            .block_on(self.sender.send_data(chunk))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "client went away"))?;
        metrics::counter!(telemetry::SYNC_FULL_DOWNLOAD_BYTES).increment(buf.len() as u64);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn media_handler(
    State(state): State<AppState>,
    Path(method): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(state, &format!("msync/{method}"), &headers, body).await
}

async fn mata_handler(
    State(state): State<AppState>,
    Path(method): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(state, &format!("mata/v1/{method}"), &headers, body).await
}

fn to_http(resp: SyncResponse) -> Response {
    // Error bodies are the error's message: the reason a client gives up, worth keeping.
    if resp.status >= 500 {
        tracing::error!(status = resp.status, error = %String::from_utf8_lossy(&resp.body), "sync request failed");
    } else if resp.status >= 400 {
        tracing::info!(status = resp.status, error = %String::from_utf8_lossy(&resp.body), "sync request refused");
    }
    let status = StatusCode::from_u16(resp.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut out = (status, resp.body).into_response();
    if let Some(size) = resp.original_size
        && let Ok(value) = HeaderValue::from_str(&size.to_string())
    {
        out.headers_mut().insert(ORIGINAL_SIZE_HEADER_NAME, value);
    }
    out
}

async fn handle(state: AppState, path: &str, headers: &HeaderMap, body: Bytes) -> Response {
    let Some(endpoint) = SyncEndpoint::from_path(path) else {
        return (StatusCode::NOT_FOUND, format!("unknown endpoint /{path}")).into_response();
    };
    let header = match parse_header(headers) {
        Ok(header) => header,
        Err(err) => return to_http(SyncResponse::error(&err)),
    };

    if endpoint == SyncEndpoint::HostKey {
        return to_http(SyncResponse::from_result(host_key(&state, &body).await));
    }
    let Some(username) = state.accounts.user_for_host_key(&header.host_key) else {
        return to_http(SyncResponse::error(&SyncError::Forbidden));
    };
    if matches!(
        endpoint,
        SyncEndpoint::BackupStatus | SyncEndpoint::BackupResolve
    ) {
        return to_http(SyncResponse::from_result(
            backup(&state, endpoint, username, &body).await,
        ));
    }
    let user = state.users.get(&username);
    to_http(user.sync(endpoint, header, body.to_vec()).await)
}

fn parse_header(headers: &HeaderMap) -> Result<SyncHeader, SyncError> {
    headers
        .get(SYNC_HEADER_NAME)
        .ok_or_else(|| SyncError::BadRequest("missing anki-sync header".to_string()))
        .and_then(|raw| {
            raw.to_str()
                .map_err(|_| SyncError::BadRequest("anki-sync header is not ASCII".to_string()))
        })
        .and_then(SyncHeader::parse)
}

/// The user a full-sync request belongs to, checked as [`handle`] checks the others
/// and before its body is read, so an unauthenticated upload is never spooled.
fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<UserHandle, SyncError> {
    let header = parse_header(headers)?;
    let username = state
        .accounts
        .user_for_host_key(&header.host_key)
        .ok_or(SyncError::Forbidden)?;
    Ok(state.users.get(&username))
}

/// Backups live on the backup scheduler's files, not the user's sync worker, so an
/// upload in progress never delays a device's status check or decision.
async fn backup(
    state: &AppState,
    endpoint: SyncEndpoint,
    username: String,
    body: &[u8],
) -> Result<SyncResponse, SyncError> {
    let body = decode_body(body, endpoint.body_bytes_max())?;
    let request: Option<ResolveRequest> = match endpoint {
        SyncEndpoint::BackupResolve => Some(parse_json(&body)?),
        _ => None,
    };
    let backups = Arc::clone(&state.backups);
    let task = tokio::task::spawn_blocking(move || match request {
        None => backups.status(&username).map(Ok),
        Some(req) => backups.resolve(&username, &req.snapshot_id, req.resolution),
    });
    let outcome = task
        .await
        .map_err(|err| SyncError::Internal(format!("backup task failed: {err}")))?
        .map_err(SyncError::Internal)?;
    let status = outcome.map_err(|err| SyncError::Conflict(err.to_string()))?;
    Ok(SyncResponse::ok_json(&status))
}

async fn host_key(state: &AppState, body: &[u8]) -> Result<SyncResponse, SyncError> {
    let body = decode_body(body, SyncEndpoint::HostKey.body_bytes_max())?;
    let req: HostKeyRequest = parse_json(&body)?;
    let accounts = Arc::clone(&state.accounts);
    let key =
        tokio::task::spawn_blocking(move || accounts.login_blocking(&req.username, &req.password))
            .await
            .map_err(|err| SyncError::Internal(format!("login task failed: {err}")))??;
    Ok(SyncResponse::ok_json(&HostKeyResponse { key }))
}
