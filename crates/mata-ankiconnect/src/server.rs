use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::thread;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::HeaderName;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use mata_core::{Clock, Collection, MediaStore, Rng};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use crate::dispatcher::{
    AnkiConnectConfig, AnkiConnectContext, AnkiConnectDispatcher, GuiHooks, SyncTrigger,
};
use crate::media::MediaSourceFetcher;
use crate::types::{AnkiConnectRequest, AnkiConnectResponse};
use crate::{ANKICONNECT_BODY_BYTES_MAX, ANKICONNECT_DEFAULT_PORT, ANKICONNECT_QUEUE_CAPACITY_MAX};

const ACCESS_CONTROL_ALLOW_PRIVATE_NETWORK: HeaderName =
    HeaderName::from_static("access-control-allow-private-network");

/// Async backend abstraction bridging the `axum` HTTP layer to a collection owner.
///
/// `mata-server` implements this trait to route AnkiConnect traffic to the same
/// owning user worker that handles Sync v11 and Media Sync requests.
pub trait AnkiConnectBackend: Send + Sync + 'static {
    fn dispatch(
        &self,
        req: AnkiConnectRequest,
        origin: Option<String>,
    ) -> Pin<Box<dyn Future<Output = AnkiConnectResponse> + Send + '_>>;
}

struct WorkerCommand {
    req: AnkiConnectRequest,
    origin: Option<String>,
    reply: oneshot::Sender<AnkiConnectResponse>,
}

/// Bounded-channel handle to a dedicated OS thread owning `Collection` and `MediaStore`.
#[derive(Clone)]
pub struct AnkiConnectWorkerHandle {
    tx: mpsc::Sender<WorkerCommand>,
}

impl AnkiConnectWorkerHandle {
    /// Spawns a dedicated owning worker thread for `col` and `media`.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn<M, C, R, F>(
        col: Collection,
        media: M,
        clock: C,
        rng: R,
        fetcher: F,
        config: AnkiConnectConfig,
        gui_hooks: Option<Box<dyn GuiHooks>>,
        sync_trigger: Option<Box<dyn SyncTrigger>>,
    ) -> Self
    where
        M: MediaStore + Send + 'static,
        C: Clock + Send + 'static,
        R: Rng + Send + 'static,
        F: MediaSourceFetcher + 'static,
    {
        let (handle, _join) = Self::spawn_with_join(
            col,
            media,
            clock,
            rng,
            fetcher,
            config,
            gui_hooks,
            sync_trigger,
            ANKICONNECT_QUEUE_CAPACITY_MAX,
        );
        handle
    }

    /// Spawns a dedicated owning worker thread with an explicit bounded channel capacity
    /// and returns its [`thread::JoinHandle`] for deterministic shutdown.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_join<M, C, R, F>(
        mut col: Collection,
        mut media: M,
        clock: C,
        mut rng: R,
        fetcher: F,
        config: AnkiConnectConfig,
        gui_hooks: Option<Box<dyn GuiHooks>>,
        sync_trigger: Option<Box<dyn SyncTrigger>>,
        queue_capacity: usize,
    ) -> (Self, thread::JoinHandle<()>)
    where
        M: MediaStore + Send + 'static,
        C: Clock + Send + 'static,
        R: Rng + Send + 'static,
        F: MediaSourceFetcher + 'static,
    {
        assert!(queue_capacity > 0, "worker queue capacity must be > 0");
        let bounded_cap = queue_capacity.min(ANKICONNECT_QUEUE_CAPACITY_MAX);
        let (tx, mut rx) = mpsc::channel::<WorkerCommand>(bounded_cap);

        let join = thread::spawn(move || {
            while let Some(cmd) = rx.blocking_recv() {
                let mut ctx = AnkiConnectContext {
                    col: &mut col,
                    media: &mut media,
                    clock: &clock,
                    rng: &mut rng,
                    fetcher: &fetcher,
                    gui_hooks: gui_hooks.as_deref(),
                    sync_trigger: sync_trigger.as_deref(),
                    config: &config,
                };
                let resp =
                    AnkiConnectDispatcher::dispatch(&mut ctx, &cmd.req, cmd.origin.as_deref());
                let _ = cmd.reply.send(resp);
            }
        });

        (Self { tx }, join)
    }
}

impl AnkiConnectBackend for AnkiConnectWorkerHandle {
    fn dispatch(
        &self,
        req: AnkiConnectRequest,
        origin: Option<String>,
    ) -> Pin<Box<dyn Future<Output = AnkiConnectResponse> + Send + '_>> {
        Box::pin(async move {
            let (reply_tx, reply_rx) = oneshot::channel();
            let cmd = WorkerCommand {
                req,
                origin,
                reply: reply_tx,
            };
            if self.tx.send(cmd).await.is_err() {
                return AnkiConnectResponse::err("ankiconnect worker is unavailable");
            }
            match reply_rx.await {
                Ok(resp) => resp,
                Err(_) => AnkiConnectResponse::err("ankiconnect worker dropped response"),
            }
        })
    }
}

/// HTTP server configuration for AnkiConnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnkiConnectServerConfig {
    pub bind_addr: SocketAddr,
    pub body_bytes_max: usize,
}

impl Default for AnkiConnectServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], ANKICONNECT_DEFAULT_PORT)),
            body_bytes_max: ANKICONNECT_BODY_BYTES_MAX,
        }
    }
}

/// Builds the CORS + Chrome PNA-ready `axum::Router` for AnkiConnect v5/v6.
pub fn router(backend: Arc<dyn AnkiConnectBackend>, config: &AnkiConnectServerConfig) -> Router {
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::mirror_request())
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers(AllowHeaders::any());

    Router::new()
        .route(
            "/",
            post(handle_post).get(handle_get).options(handle_options),
        )
        .with_state(backend)
        .layer(DefaultBodyLimit::max(config.body_bytes_max))
        .layer(cors)
        .layer(middleware::from_fn(inject_cors_pna_headers))
}

/// Serves the AnkiConnect HTTP JSON-RPC endpoint on an already-bound [`TcpListener`].
pub async fn serve(
    listener: TcpListener,
    backend: Arc<dyn AnkiConnectBackend>,
    config: &AnkiConnectServerConfig,
) -> Result<(), std::io::Error> {
    axum::serve(listener, router(backend, config)).await
}

/// Serves the AnkiConnect HTTP JSON-RPC endpoint with graceful shutdown.
pub async fn serve_with_shutdown<F>(
    listener: TcpListener,
    backend: Arc<dyn AnkiConnectBackend>,
    config: &AnkiConnectServerConfig,
    shutdown: F,
) -> Result<(), std::io::Error>
where
    F: Future<Output = ()> + Send + 'static,
{
    axum::serve(listener, router(backend, config))
        .with_graceful_shutdown(shutdown)
        .await
}

async fn handle_get() -> impl IntoResponse {
    (StatusCode::OK, "AnkiConnect v.6")
}

async fn handle_options() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn handle_post(
    State(backend): State<Arc<dyn AnkiConnectBackend>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let origin = headers
        .get(http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let value: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(err) => {
            return (
                StatusCode::OK,
                Json(AnkiConnectResponse::err(format!(
                    "invalid JSON request: {err}"
                ))),
            )
                .into_response();
        }
    };

    let req = match AnkiConnectRequest::from_value(&value, None) {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::OK,
                Json(AnkiConnectResponse::err(err.to_string())),
            )
                .into_response();
        }
    };

    let response = backend.dispatch(req, origin).await;
    (StatusCode::OK, Json(response)).into_response()
}

async fn inject_cors_pna_headers(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let origin_header = req.headers().get(http::header::ORIGIN).cloned();

    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();

    headers.insert(
        ACCESS_CONTROL_ALLOW_PRIVATE_NETWORK,
        HeaderValue::from_static("true"),
    );

    if !headers.contains_key(http::header::ACCESS_CONTROL_ALLOW_ORIGIN) {
        let allow_origin = origin_header.unwrap_or_else(|| HeaderValue::from_static("*"));
        headers.insert(http::header::ACCESS_CONTROL_ALLOW_ORIGIN, allow_origin);
    }

    if method == Method::OPTIONS {
        if !headers.contains_key(http::header::ACCESS_CONTROL_ALLOW_METHODS) {
            headers.insert(
                http::header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, POST, OPTIONS"),
            );
        }
        if !headers.contains_key(http::header::ACCESS_CONTROL_ALLOW_HEADERS) {
            headers.insert(
                http::header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("*"),
            );
        }
    }

    resp
}
