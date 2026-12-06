use std::collections::BTreeMap;
use std::thread;

use mata_core::{Clock, Collection, FsMediaStore, Rng};
use tokio::sync::{mpsc, oneshot};

use crate::error::{FfiResult, MataFfiError};
use crate::scheduling::LoadedModel;

/// Everything the collection worker owns. Only the worker thread ever touches it, so no
/// locks are needed and SQLite connections never cross threads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotetypeStyle {
    pub css: String,
    pub is_cloze: bool,
}

pub(crate) struct State {
    pub col: Collection,
    pub media: FsMediaStore,
    pub clock: Box<dyn Clock + Send>,
    pub rng: Box<dyn Rng + Send>,
    /// Notetype styling keyed by notetype id; rebuilt lazily after anything that can add or
    /// restyle notetypes (imports, AnkiConnect `createModel`, sync).
    pub notetype_styles: Option<BTreeMap<i64, NotetypeStyle>>,
    /// The built-in RWKV model. Built on this thread and never moved: the Metal backend
    /// holds GPU objects that are not `Send`.
    pub model: LoadedModel,
    /// Device time zone, seconds east of UTC; with the collection's rollover hour it sets
    /// Anki's day boundary. Swift reports it because Rust has no time zone database here.
    pub utc_offset_secs: i32,
    /// RWKV-Instant ranking of the last queue build, reused while still valid (see
    /// `scheduling::RankingCache`).
    pub instant_ranking: Option<crate::scheduling::RankingCache>,
    /// A full RWKV history replay in progress, advanced in slices between other requests
    /// (see `scheduling::advance_rwkv_rebuild`).
    pub rwkv_rebuild: Option<mata_scheduler::Rebuild>,
}

type Job = Box<dyn FnOnce(&mut State) + Send>;

/// Bounded-channel handle to the dedicated thread owning [`State`].
///
/// Methods are `async` so Swift never blocks a UI thread on SQLite; the channels are tokio
/// sync primitives, which need no tokio runtime, so UniFFI's foreign executor drives them.
#[derive(Clone)]
pub(crate) struct Worker {
    tx: mpsc::Sender<Job>,
}

impl Worker {
    /// Spawns the worker and builds its [`State`] on the worker thread itself (so the state
    /// may hold thread-bound resources), returning once `init` has succeeded or failed.
    pub(crate) fn spawn<F>(init: F) -> FfiResult<Self>
    where
        F: FnOnce() -> FfiResult<State> + Send + 'static,
    {
        // Shared with AnkiConnect traffic, so reuse its queue policy rather than a new cap.
        let (tx, mut rx) = mpsc::channel::<Job>(mata_ankiconnect::ANKICONNECT_QUEUE_CAPACITY_MAX);
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<FfiResult<()>>(1);
        thread::Builder::new()
            .name("mata-collection".to_string())
            .spawn(move || {
                let mut state = match init() {
                    Ok(state) => {
                        let _ = ready_tx.send(Ok(()));
                        state
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                while let Some(job) = rx.blocking_recv() {
                    job(&mut state);
                }
            })?;
        ready_rx
            .recv()
            .map_err(|_| MataFfiError::unavailable("collection worker exited during startup"))??;
        Ok(Self { tx })
    }

    /// [`Self::call`] for threads outside any async runtime (the sync server's replay
    /// checks, `crate::replay`); blocks the calling thread until the worker answers.
    pub(crate) fn call_blocking<T, F>(&self, f: F) -> FfiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut State) -> FfiResult<T> + Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        let job: Job = Box::new(move |state| {
            let _ = reply_tx.send(f(state));
        });
        self.tx
            .blocking_send(job)
            .map_err(|_| MataFfiError::unavailable("collection worker has stopped"))?;
        reply_rx
            .blocking_recv()
            .map_err(|_| MataFfiError::unavailable("collection worker dropped the request"))?
    }

    /// Runs `f` on the worker thread and awaits its result.
    pub(crate) async fn call<T, F>(&self, f: F) -> FfiResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut State) -> FfiResult<T> + Send + 'static,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        let job: Job = Box::new(move |state| {
            // The caller may have been cancelled (Swift task cancellation); dropping the
            // result is then the correct outcome.
            let _ = reply_tx.send(f(state));
        });
        self.tx
            .send(job)
            .await
            .map_err(|_| MataFfiError::unavailable("collection worker has stopped"))?;
        reply_rx
            .await
            .map_err(|_| MataFfiError::unavailable("collection worker dropped the request"))?
    }
}
