//! Embedded AnkiConnect server (Yomitan, Hoshi Reader, ASBPlayer) for the macOS app.

use std::collections::BTreeSet;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use mata_ankiconnect::{
    AnkiConnectBackend, AnkiConnectConfig, AnkiConnectContext, AnkiConnectDispatcher,
    AnkiConnectError, AnkiConnectRequest, AnkiConnectResponse, AnkiConnectServerConfig, GuiHooks,
    HttpMediaSourceFetcher,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::{FfiResult, MataFfiError};
use crate::worker::Worker;

/// Actions that can add or restyle notetypes, invalidating the render style cache. `multi`
/// is included because it may wrap any of them.
const NOTETYPE_MUTATING_ACTIONS: &[&str] = &["createModel", "multi"];

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AnkiConnectSettings {
    /// `host:port`; `127.0.0.1:8765` is what Yomitan and other extensions expect. Port `0`
    /// picks a free port (see [`AnkiConnectServer::bound_address`]).
    pub bind_address: String,
    /// When set, requests must carry this `key` (AnkiConnect `apiKey`).
    pub api_key: Option<String>,
    /// Origins granted by `requestPermission` without prompting.
    pub allowed_origins: Vec<String>,
}

/// GUI actions requested by browser extensions, forwarded to the app. Called on the
/// collection worker thread: hop to the main actor before touching UI.
#[uniffi::export(with_foreign)]
pub trait AnkiConnectGuiCallbacks: Send + Sync {
    fn gui_browse(&self, query: String, card_ids: Vec<i64>);
    fn gui_add_cards(&self, note_id: Option<i64>);
}

struct GuiAdapter(Arc<dyn AnkiConnectGuiCallbacks>);

impl GuiHooks for GuiAdapter {
    fn on_gui_browse(&self, query: &str, card_ids: &[i64]) -> Result<(), AnkiConnectError> {
        self.0.gui_browse(query.to_string(), card_ids.to_vec());
        Ok(())
    }

    fn on_gui_add_cards(&self, note_id: Option<i64>) -> Result<(), AnkiConnectError> {
        self.0.gui_add_cards(note_id);
        Ok(())
    }
}

struct Dispatch {
    config: AnkiConnectConfig,
    gui: Option<GuiAdapter>,
    fetcher: HttpMediaSourceFetcher,
}

/// Routes HTTP requests onto the collection worker so AnkiConnect writes and app edits
/// share one owner and are serialized.
struct WorkerBackend {
    worker: Worker,
    dispatch: Arc<Dispatch>,
}

impl AnkiConnectBackend for WorkerBackend {
    fn dispatch(
        &self,
        req: AnkiConnectRequest,
        origin: Option<String>,
    ) -> Pin<Box<dyn Future<Output = AnkiConnectResponse> + Send + '_>> {
        let dispatch = Arc::clone(&self.dispatch);
        Box::pin(async move {
            let result = self
                .worker
                .call(move |state| {
                    let mut ctx = AnkiConnectContext {
                        col: &mut state.col,
                        media: &mut state.media,
                        clock: state.clock.as_ref(),
                        rng: state.rng.as_mut(),
                        fetcher: &dispatch.fetcher,
                        gui_hooks: dispatch.gui.as_ref().map(|g| g as &dyn GuiHooks),
                        sync_trigger: None,
                        config: &dispatch.config,
                    };
                    let resp = AnkiConnectDispatcher::dispatch(&mut ctx, &req, origin.as_deref());
                    if NOTETYPE_MUTATING_ACTIONS.contains(&req.action.as_str()) {
                        state.notetype_styles = None;
                    }
                    Ok(resp)
                })
                .await;
            result.unwrap_or_else(|err| AnkiConnectResponse::err(err.to_string()))
        })
    }
}

struct Running {
    runtime: tokio::runtime::Runtime,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<std::io::Result<()>>,
}

/// A running AnkiConnect HTTP server. Dropping it also stops the server.
#[derive(uniffi::Object)]
pub struct AnkiConnectServer {
    bound: SocketAddr,
    running: Mutex<Option<Running>>,
}

impl AnkiConnectServer {
    pub(crate) fn start(
        worker: Worker,
        settings: AnkiConnectSettings,
        gui: Option<Arc<dyn AnkiConnectGuiCallbacks>>,
    ) -> FfiResult<Self> {
        let bind: SocketAddr = settings.bind_address.parse().map_err(|err| {
            MataFfiError::invalid(format!(
                "invalid bind address {:?}: {err}",
                settings.bind_address
            ))
        })?;
        // One I/O thread is enough: it only parses HTTP and forwards to the collection
        // worker, which does all real work serially anyway.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("mata-ankiconnect")
            .enable_io()
            .enable_time()
            .build()?;
        // Bind synchronously so callers learn about a busy port immediately.
        let std_listener = std::net::TcpListener::bind(bind)?;
        std_listener.set_nonblocking(true)?;
        let bound = std_listener.local_addr()?;
        let listener = {
            let _guard = runtime.enter();
            tokio::net::TcpListener::from_std(std_listener)?
        };

        let backend = Arc::new(WorkerBackend {
            worker,
            dispatch: Arc::new(Dispatch {
                config: AnkiConnectConfig {
                    api_key: settings.api_key,
                    allowed_origins: settings
                        .allowed_origins
                        .into_iter()
                        .collect::<BTreeSet<_>>(),
                    ..AnkiConnectConfig::default()
                },
                gui: gui.map(GuiAdapter),
                fetcher: HttpMediaSourceFetcher::new(),
            }),
        });
        let server_config = AnkiConnectServerConfig {
            bind_addr: bound,
            ..AnkiConnectServerConfig::default()
        };
        let (shutdown, shutdown_rx) = oneshot::channel::<()>();
        let task = runtime.spawn(async move {
            mata_ankiconnect::serve_with_shutdown(listener, backend, &server_config, async {
                let _ = shutdown_rx.await;
            })
            .await
        });
        Ok(Self {
            bound,
            running: Mutex::new(Some(Running {
                runtime,
                shutdown,
                task,
            })),
        })
    }

    fn take_running(&self) -> Option<Running> {
        match self.running.lock() {
            Ok(mut guard) => guard.take(),
            // A poisoned lock only means a previous stop panicked mid-take; the slot is
            // still the source of truth.
            Err(poisoned) => poisoned.into_inner().take(),
        }
    }
}

#[uniffi::export]
impl AnkiConnectServer {
    /// The actual listening address (useful when binding port `0`).
    pub fn bound_address(&self) -> String {
        self.bound.to_string()
    }

    pub fn is_running(&self) -> bool {
        match self.running.lock() {
            Ok(guard) => guard.is_some(),
            Err(poisoned) => poisoned.into_inner().is_some(),
        }
    }

    /// Stops accepting connections, waits for in-flight requests, then releases the port.
    /// Idempotent.
    pub async fn stop(&self) -> FfiResult<()> {
        let Some(running) = self.take_running() else {
            return Ok(());
        };
        let _ = running.shutdown.send(());
        let served = running.task.await;
        // `shutdown_background` never blocks, so this is safe from any executor (UniFFI's
        // foreign executor or a tokio test runtime).
        running.runtime.shutdown_background();
        match served {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => Err(MataFfiError::from(err)),
            Err(err) => Err(MataFfiError::unavailable(format!(
                "ankiconnect server task failed: {err}"
            ))),
        }
    }
}

impl Drop for AnkiConnectServer {
    fn drop(&mut self) {
        if let Some(running) = self.take_running() {
            let _ = running.shutdown.send(());
            running.runtime.shutdown_background();
        }
    }
}
