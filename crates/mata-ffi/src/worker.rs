use std::collections::BTreeMap;
use std::thread;

use mata_core::{Clock, Collection, FsMediaStore, Rng};
use tokio::sync::{mpsc, oneshot};

use crate::error::{FfiResult, MataFfiError};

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
    /// restyle notetypes (imports, AnkiConnect `createModel`).
    pub notetype_styles: Option<BTreeMap<i64, NotetypeStyle>>,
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
    pub(crate) fn spawn(state: State) -> FfiResult<Self> {
        // Shared with AnkiConnect traffic, so reuse its queue policy rather than a new cap.
        let (tx, mut rx) = mpsc::channel::<Job>(mata_ankiconnect::ANKICONNECT_QUEUE_CAPACITY_MAX);
        thread::Builder::new()
            .name("mata-collection".to_string())
            .spawn(move || {
                let mut state = state;
                while let Some(job) = rx.blocking_recv() {
                    job(&mut state);
                }
            })?;
        Ok(Self { tx })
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
