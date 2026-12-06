//! One owning worker thread per user. It holds the user's collection, media
//! folder and sync state, so blocking SQLite/filesystem work never runs on the
//! async runtime and sync and AnkiConnect see a single collection.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Instant;

use axum::body::Bytes;

use mata_ankiconnect::{
    ANKICONNECT_QUEUE_CAPACITY_MAX, AnkiConnectBackend, AnkiConnectConfig, AnkiConnectContext,
    AnkiConnectDispatcher, AnkiConnectError, AnkiConnectRequest, AnkiConnectResponse,
    HttpMediaSourceFetcher, SUPPORTED_ACTIONS, SyncTrigger,
};
use mata_core::{
    Clock, Collection, DeterministicRng, FsMediaStore, MediaStore, ReplayCheckpoint,
    export_layer_file, export_sqlite_file,
};
use mata_sync::framing::spool_body;
use mata_sync::{
    MediaIndex, SyncEndpoint, SyncError, SyncHeader, SyncResponse, SyncResult, UserContext,
    UserSyncState,
};
use tokio::sync::{mpsc, oneshot};

use crate::accounts::Accounts;
use crate::platform::OsRng;
use crate::replay::{self, ReplayChecks, ReplayInputs};
use crate::telemetry;
use mata_core::Rng;

/// The clock every user worker reads, shared so a simulation can drive them all.
pub type SharedClock = Arc<dyn Clock + Send + Sync>;

/// Where each user worker's generator seed comes from. Session keys and note GUIDs
/// need uniqueness, not secrecy, so one seed per worker is enough.
#[derive(Debug, Clone, Copy)]
pub enum Seeds {
    /// From the kernel, once per worker: the server process.
    Os,
    /// Every worker starts from this seed: simulations replay identically.
    Fixed(u64),
}

impl Seeds {
    fn next(self) -> Result<u64, String> {
        match self {
            Self::Os => Ok(OsRng::open()?.next_u64()),
            Self::Fixed(seed) => Ok(seed),
        }
    }
}

/// The user whose collection the headless AnkiConnect daemon serves.
pub struct AnkiConnectUser {
    pub username: String,
    pub api_key: Option<String>,
}

enum Command {
    Sync {
        endpoint: SyncEndpoint,
        header: SyncHeader,
        body: Vec<u8>,
        reply: oneshot::Sender<SyncResponse>,
    },
    AnkiConnect {
        req: AnkiConnectRequest,
        origin: Option<String>,
        reply: oneshot::Sender<AnkiConnectResponse>,
    },
    /// A full upload, already spooled to `path` (or failed while spooling).
    Upload {
        path: PathBuf,
        spooled: SyncResult<u64>,
        limit: usize,
        reply: oneshot::Sender<SyncResponse>,
    },
    /// A full download, written to a file that is already unlinked, so the caller
    /// streams it while the worker moves on and nothing is left behind.
    Download {
        body: Vec<u8>,
        reply: oneshot::Sender<SyncResult<(std::fs::File, u64)>>,
    },
    /// The committed collection, Anki database and Mata layer, as two new files: one
    /// command, so no write lands between them and they restore together.
    Snapshot {
        anki: PathBuf,
        layer: PathBuf,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Answered once the worker has opened (or failed to): its directory exists and
    /// stale spools are gone, so an upload may start spooling there.
    Opened { reply: oneshot::Sender<()> },
    /// The device checkpoints waiting for a replay.
    ReplayCheckpoints {
        reply: oneshot::Sender<Result<Vec<ReplayCheckpoint>, String>>,
    },
    /// Everything a replay of the answers after `after` reads.
    ReplayInputs {
        after: i64,
        reply: oneshot::Sender<Result<ReplayInputs, String>>,
    },
    DeleteReplayCheckpoints {
        revlog_ids: Vec<i64>,
        reply: oneshot::Sender<Result<usize, String>>,
    },
}

impl Command {
    fn kind(&self) -> &'static str {
        match self {
            Self::Sync { .. } => "sync",
            Self::AnkiConnect { .. } => "ankiconnect",
            Self::Upload { .. } => "upload",
            Self::Download { .. } => "download",
            Self::Snapshot { .. } => "snapshot",
            Self::Opened { .. } => "opened",
            Self::ReplayCheckpoints { .. } => "replay_checkpoints",
            Self::ReplayInputs { .. } => "replay_inputs",
            Self::DeleteReplayCheckpoints { .. } => "delete_replay_checkpoints",
        }
    }
}

/// A command on its way to the worker, with the span of the request that sent it (so
/// the worker's span joins that request's trace) and when it was sent.
struct Queued {
    command: Command,
    span: tracing::Span,
    sent: Instant,
}

impl From<Command> for Queued {
    fn from(command: Command) -> Self {
        Self {
            command,
            span: tracing::Span::current(),
            sent: Instant::now(),
        }
    }
}

/// Spooled uploads and downloads in a user's directory end in this; a worker removes
/// any left behind by a crash when it opens.
const SPOOL_SUFFIX: &str = ".spool";
const DOWNLOAD_SPOOL: &str = "download.spool";

#[derive(Clone)]
pub struct UserHandle {
    tx: mpsc::Sender<Queued>,
    dir: PathBuf,
    /// Names concurrent uploads' spool files apart; they spool off the worker.
    uploads: Arc<AtomicU64>,
}

/// Reads a request body that the HTTP side forwards chunk by chunk, so a full upload
/// is never buffered whole. A chunk's error ends the body and is reported as is.
struct ChunkReader {
    rx: mpsc::Receiver<SyncResult<Bytes>>,
    chunk: Bytes,
}

impl std::io::Read for ChunkReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.chunk.is_empty() {
            match self.rx.blocking_recv() {
                None => return Ok(0),
                Some(Ok(chunk)) => self.chunk = chunk,
                Some(Err(err)) => return Err(std::io::Error::other(err)),
            }
        }
        let n = buf.len().min(self.chunk.len());
        let head = self.chunk.split_to(n);
        buf.get_mut(..n)
            .ok_or_else(|| std::io::Error::other("read buffer shorter than its length"))?
            .copy_from_slice(&head);
        Ok(n)
    }
}

impl UserHandle {
    pub async fn sync(
        &self,
        endpoint: SyncEndpoint,
        header: SyncHeader,
        body: Vec<u8>,
    ) -> SyncResponse {
        let (reply, rx) = oneshot::channel();
        let unavailable = || {
            SyncResponse::error(&SyncError::Internal(
                "user worker is unavailable".to_string(),
            ))
        };
        if self
            .tx
            .send(Queued::from(Command::Sync {
                endpoint,
                header,
                body,
                reply,
            }))
            .await
            .is_err()
        {
            return unavailable();
        }
        rx.await.unwrap_or_else(|_| unavailable())
    }

    /// `/sync/upload`: spools `chunks` (the raw body) to a file in the user's directory
    /// on the blocking pool, so a slow uplink never holds the worker, then has the
    /// worker validate it and copy it in. `limit` bounds the decoded collection.
    pub async fn upload(
        &self,
        chunks: mpsc::Receiver<SyncResult<Bytes>>,
        limit: usize,
    ) -> SyncResponse {
        // A worker that is still opening creates the user's directory and removes every
        // spool in it, this one included; a new user's first request can be an upload.
        let (opened, rx) = oneshot::channel();
        if self
            .tx
            .send(Command::Opened { reply: opened }.into())
            .await
            .is_err()
            || rx.await.is_err()
        {
            return unavailable();
        }
        let n = self.uploads.fetch_add(1, Ordering::Relaxed);
        let path = self.dir.join(format!("upload-{n}{SPOOL_SUFFIX}"));
        let spool_path = path.clone();
        let spooled = tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&spool_path)
                .map_err(|err| {
                    SyncError::Internal(format!("create {}: {err}", spool_path.display()))
                })?;
            let reader = ChunkReader {
                rx: chunks,
                chunk: Bytes::new(),
            };
            spool_body(reader, &mut std::io::BufWriter::new(file), limit)
        })
        .await
        .unwrap_or_else(|err| {
            Err(SyncError::Internal(format!(
                "upload spool task failed: {err}"
            )))
        });
        let (reply, rx) = oneshot::channel();
        let command = Command::Upload {
            path: path.clone(),
            spooled,
            limit,
            reply,
        };
        if self.tx.send(command.into()).await.is_err() {
            let _ = tokio::task::spawn_blocking(move || remove_spool(&path)).await;
            return unavailable();
        }
        rx.await.unwrap_or_else(|_| unavailable())
    }

    /// `/sync/download`: the collection as an open, already unlinked file and its length.
    pub async fn download(&self, body: Vec<u8>) -> SyncResult<(std::fs::File, u64)> {
        let gone = || SyncError::Internal("user worker is unavailable".to_string());
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Command::Download { body, reply }.into())
            .await
            .map_err(|_| gone())?;
        rx.await.map_err(|_| gone())?
    }

    /// For threads outside the async runtime (the backup scheduler): the committed
    /// collection as two new files, Anki database at `anki` and Mata layer at `layer`.
    /// Only the copy runs on the worker; validating it is the caller's work, so syncs
    /// wait no longer.
    pub fn snapshot_blocking(&self, anki: &Path, layer: &Path) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .blocking_send(
                Command::Snapshot {
                    anki: anki.to_path_buf(),
                    layer: layer.to_path_buf(),
                    reply,
                }
                .into(),
            )
            .map_err(|_| "user worker is unavailable".to_string())?;
        rx.blocking_recv()
            .map_err(|_| "user worker dropped the snapshot".to_string())?
    }

    /// For the replay thread: runs the command `make` builds on the worker and waits.
    fn ask_blocking<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, String>>) -> Command,
    ) -> Result<T, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .blocking_send(make(reply).into())
            .map_err(|_| "user worker is unavailable".to_string())?;
        rx.blocking_recv()
            .map_err(|_| "user worker dropped the request".to_string())?
    }

    pub fn replay_checkpoints_blocking(&self) -> Result<Vec<ReplayCheckpoint>, String> {
        self.ask_blocking(|reply| Command::ReplayCheckpoints { reply })
    }

    pub fn replay_inputs_blocking(&self, after: i64) -> Result<ReplayInputs, String> {
        self.ask_blocking(|reply| Command::ReplayInputs { after, reply })
    }

    pub fn delete_replay_checkpoints_blocking(
        &self,
        revlog_ids: Vec<i64>,
    ) -> Result<usize, String> {
        self.ask_blocking(|reply| Command::DeleteReplayCheckpoints { revlog_ids, reply })
    }
}

fn unavailable() -> SyncResponse {
    SyncResponse::error(&SyncError::Internal(
        "user worker is unavailable".to_string(),
    ))
}

fn remove_spool(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("remove {}: {err}", path.display())),
    }
}

fn remove_stale_spools(dir: &Path) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|err| format!("list {}: {err}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("list {}: {err}", dir.display()))?;
        if entry.file_name().to_string_lossy().ends_with(SPOOL_SUFFIX) {
            remove_spool(&entry.path())?;
        }
    }
    Ok(())
}

impl AnkiConnectBackend for UserHandle {
    fn dispatch(
        &self,
        req: AnkiConnectRequest,
        origin: Option<String>,
    ) -> Pin<Box<dyn Future<Output = AnkiConnectResponse> + Send + '_>> {
        // A client names any action it likes; only the ones there are become labels.
        let action = SUPPORTED_ACTIONS
            .iter()
            .copied()
            .find(|known| *known == req.action)
            .unwrap_or("unsupported");
        let span = tracing::info_span!("ankiconnect", action, version = req.version);
        let answer = async move {
            let started = Instant::now();
            let (reply, rx) = oneshot::channel();
            let resp = if self
                .tx
                .send(Command::AnkiConnect { req, origin, reply }.into())
                .await
                .is_err()
            {
                AnkiConnectResponse::err("collection worker is unavailable")
            } else {
                rx.await.unwrap_or_else(|_| {
                    AnkiConnectResponse::err("collection worker dropped response")
                })
            };
            let outcome = match &resp.error {
                None => "ok",
                Some(error) => {
                    // Refusals (duplicates, bad fields) are ordinary answers, not faults.
                    tracing::debug!(error = %error, "action refused");
                    "error"
                }
            };
            metrics::counter!(telemetry::ANKICONNECT_REQUESTS, "action" => action, "outcome" => outcome)
                .increment(1);
            metrics::histogram!(telemetry::ANKICONNECT_DURATION, "action" => action)
                .record(started.elapsed());
            resp
        };
        Box::pin(tracing::Instrument::instrument(answer, span))
    }
}

/// AnkiConnect `sync` on the server: the server *is* the sync remote, so local
/// writes are already visible to devices. It succeeds only if the daemon's user
/// has a sync account devices can log into.
struct AccountSyncTrigger {
    accounts: Arc<Accounts>,
    username: String,
}

impl SyncTrigger for AccountSyncTrigger {
    fn trigger_sync(
        &self,
        _col: &mut Collection,
        _media: &mut dyn MediaStore,
        _clock: &dyn Clock,
    ) -> Result<(), AnkiConnectError> {
        if self.accounts.has_user(&self.username) {
            Ok(())
        } else {
            Err(AnkiConnectError::SyncNotConfigured)
        }
    }
}

struct AnkiConnectState {
    config: AnkiConnectConfig,
    fetcher: HttpMediaSourceFetcher,
    trigger: AccountSyncTrigger,
}

struct Worker {
    dir: PathBuf,
    col: Collection,
    media: FsMediaStore,
    sync: UserSyncState,
    clock: SharedClock,
    rng: DeterministicRng,
    ankiconnect: Option<AnkiConnectState>,
    /// Wakes the replay thread, when there is one, after devices store checkpoints. One
    /// slot: a wake already waiting covers every later batch.
    replay_wake: Option<SyncSender<()>>,
}

impl Worker {
    fn open(
        dir: &Path,
        username: &str,
        ankiconnect: Option<AnkiConnectState>,
        clock: SharedClock,
        seeds: Seeds,
        replay_wake: Option<SyncSender<()>>,
    ) -> Result<Self, String> {
        let media_dir = dir.join("collection.media");
        std::fs::create_dir_all(&media_dir)
            .map_err(|err| format!("create {}: {err}", media_dir.display()))?;
        remove_stale_spools(dir)?;
        let anki_db = dir.join("collection.anki2");
        let is_new = !anki_db
            .try_exists()
            .map_err(|err| format!("stat {}: {err}", anki_db.display()))?;
        let mut col = Collection::open_files(&anki_db, &dir.join("mata_state.db"), clock.as_ref())
            .map_err(|err| format!("open collection for {username:?}: {err}"))?;
        // AnkiConnect clients (Yomitan, Hoshi Reader) assume Anki's stock
        // notetypes exist; plain sync users start empty and get theirs from
        // their first upload.
        if is_new && ankiconnect.is_some() {
            col.add_stock_notetypes(clock.as_ref())
                .map_err(|err| format!("add stock notetypes for {username:?}: {err}"))?;
        }
        let media = FsMediaStore::open_dir(&media_dir)
            .map_err(|err| format!("open media dir {}: {err}", media_dir.display()))?;
        let index = MediaIndex::open(&dir.join("media.db"))
            .map_err(|err| format!("open media index for {username:?}: {err}"))?;
        let seed = seeds.next()?;
        Ok(Self {
            dir: dir.to_path_buf(),
            col,
            media,
            sync: UserSyncState::new(index),
            clock,
            rng: DeterministicRng::from_seed(seed),
            ankiconnect,
            replay_wake,
        })
    }

    fn run(mut self, mut rx: mpsc::Receiver<Queued>) {
        while let Some(queued) = rx.blocking_recv() {
            let kind = queued.command.kind();
            metrics::histogram!(telemetry::WORKER_QUEUE_WAIT, "command" => kind)
                .record(queued.sent.elapsed());
            let started = Instant::now();
            let span = tracing::info_span!(parent: &queued.span, "worker", command = kind);
            span.in_scope(|| self.handle(queued.command));
            metrics::histogram!(telemetry::WORKER_COMMAND_DURATION, "command" => kind)
                .record(started.elapsed());
        }
    }

    fn handle(&mut self, cmd: Command) {
        match cmd {
            Command::Sync {
                endpoint,
                header,
                body,
                reply,
            } => {
                let ctx = UserContext {
                    col: &mut self.col,
                    media: &mut self.media,
                    clock: self.clock.as_ref(),
                    rng: &mut self.rng,
                };
                let resp = self.sync.handle(ctx, endpoint, &header, &body);
                if endpoint == SyncEndpoint::ReplayCheckpoints
                    && resp.status == 200
                    && let Some(wake) = &self.replay_wake
                {
                    // Full: a wake is already waiting. Disconnected: the thread is gone,
                    // and its failure was logged.
                    let _ = wake.try_send(());
                }
                let _ = reply.send(resp);
            }
            Command::AnkiConnect { req, origin, reply } => {
                let resp = match &self.ankiconnect {
                    None => AnkiConnectResponse::err("AnkiConnect is not enabled for this user"),
                    Some(ac) => {
                        let media = &mut self.media;
                        let clock = self.clock.as_ref();
                        let rng = &mut self.rng;
                        let outcome = self.sync.run_local_op(&mut self.col, clock, |col| {
                            let mut ctx = AnkiConnectContext {
                                col,
                                media,
                                clock,
                                rng,
                                fetcher: &ac.fetcher,
                                gui_hooks: None,
                                sync_trigger: Some(&ac.trigger),
                                config: &ac.config,
                            };
                            AnkiConnectDispatcher::dispatch(&mut ctx, &req, origin.as_deref())
                        });
                        outcome.unwrap_or_else(|err| AnkiConnectResponse::err(err.to_string()))
                    }
                };
                let _ = reply.send(resp);
            }
            Command::Upload {
                path,
                spooled,
                limit,
                reply,
            } => {
                let resp = self
                    .sync
                    .handle_spooled_upload(&mut self.col, spooled, &path, limit);
                let resp = match remove_spool(&path) {
                    Ok(()) => resp,
                    Err(reason) => SyncResponse::error(&SyncError::Internal(reason)),
                };
                let _ = reply.send(resp);
            }
            Command::Download { body, reply } => {
                let _ = reply.send(self.download(&body));
            }
            Command::Snapshot { anki, layer, reply } => {
                let written = export_layer_file(&self.col, &layer)
                    .and_then(|()| export_sqlite_file(&self.col, &anki))
                    .map_err(|err| err.to_string());
                let _ = reply.send(written);
            }
            Command::Opened { reply } => {
                let _ = reply.send(());
            }
            Command::ReplayCheckpoints { reply } => {
                let _ = reply.send(
                    self.col
                        .sidecar()
                        .replay_checkpoints()
                        .map_err(|err| err.to_string()),
                );
            }
            Command::ReplayInputs { after, reply } => {
                let _ = reply.send(self.replay_inputs(after));
            }
            Command::DeleteReplayCheckpoints { revlog_ids, reply } => {
                let _ = reply.send(
                    self.col
                        .sidecar()
                        .delete_replay_checkpoints(&revlog_ids)
                        .map_err(|err| err.to_string()),
                );
            }
        }
    }
}

impl Worker {
    fn replay_inputs(&self, after: i64) -> Result<ReplayInputs, String> {
        Ok(ReplayInputs {
            answers: mata_ffi::replay::answers_after(&self.col, after)
                .map_err(|err| err.to_string())?,
            checkpoints: self
                .col
                .sidecar()
                .replay_checkpoints()
                .map_err(|err| err.to_string())?,
            live: mata_ffi::replay::summary(&self.col).map_err(|err| err.to_string())?,
        })
    }

    fn download(&mut self, body: &[u8]) -> SyncResult<(std::fs::File, u64)> {
        let path = self.dir.join(DOWNLOAD_SPOOL);
        // Downloads run one at a time here, and each unlinks its file before the
        // next, so one name serves them all.
        remove_spool(&path).map_err(SyncError::Internal)?;
        let written =
            self.sync
                .handle_file_download(&mut self.col, self.clock.as_ref(), body, &path);
        let opened = written.and_then(|len| {
            let file = std::fs::File::open(&path)
                .map_err(|err| SyncError::Internal(format!("open {}: {err}", path.display())))?;
            Ok((file, len))
        });
        remove_spool(&path).map_err(SyncError::Internal)?;
        opened
    }
}

/// Answers every command with an error when the user's data cannot be opened,
/// keeping the failure visible instead of silently dropping requests.
fn run_failed(reason: String, mut rx: mpsc::Receiver<Queued>) {
    while let Some(Queued { command, .. }) = rx.blocking_recv() {
        match command {
            Command::Sync { reply, .. } => {
                let _ = reply.send(SyncResponse::error(&SyncError::Internal(reason.clone())));
            }
            Command::AnkiConnect { reply, .. } => {
                let _ = reply.send(AnkiConnectResponse::err(reason.clone()));
            }
            Command::Upload { path, reply, .. } => {
                let _ = remove_spool(&path);
                let _ = reply.send(SyncResponse::error(&SyncError::Internal(reason.clone())));
            }
            Command::Download { reply, .. } => {
                let _ = reply.send(Err(SyncError::Internal(reason.clone())));
            }
            Command::Snapshot { reply, .. } => {
                let _ = reply.send(Err(reason.clone()));
            }
            Command::Opened { reply } => {
                let _ = reply.send(());
            }
            Command::ReplayCheckpoints { reply } => {
                let _ = reply.send(Err(reason.clone()));
            }
            Command::ReplayInputs { reply, .. } => {
                let _ = reply.send(Err(reason.clone()));
            }
            Command::DeleteReplayCheckpoints { reply, .. } => {
                let _ = reply.send(Err(reason.clone()));
            }
        }
    }
}

pub struct Users {
    data_dir: PathBuf,
    accounts: Arc<Accounts>,
    ankiconnect_user: Option<AnkiConnectUser>,
    clock: SharedClock,
    seeds: Seeds,
    replay: ReplayChecks,
    handles: Mutex<BTreeMap<String, UserHandle>>,
}

impl Users {
    pub fn new(
        data_dir: PathBuf,
        accounts: Arc<Accounts>,
        ankiconnect_user: Option<AnkiConnectUser>,
        clock: SharedClock,
        seeds: Seeds,
    ) -> Self {
        Self {
            data_dir,
            accounts,
            ankiconnect_user,
            clock,
            seeds,
            replay: ReplayChecks::Off,
            handles: Mutex::new(BTreeMap::new()),
        }
    }

    /// Replays the answers devices sync and judges the counts they recorded
    /// (`crate::replay`). Off by default: it runs the RWKV model on the server's CPU.
    pub fn with_replay_checks(mut self) -> Self {
        self.replay = ReplayChecks::On;
        self
    }

    /// Returns the user's worker, spawning it on first use. `username` must
    /// already be normalized (it names the user's directory).
    pub fn get(&self, username: &str) -> UserHandle {
        let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = handles.get(username) {
            return handle.clone();
        }
        let (tx, rx) = mpsc::channel(ANKICONNECT_QUEUE_CAPACITY_MAX);
        let dir = self.data_dir.join("users").join(username);
        let handle = UserHandle {
            tx,
            dir: dir.clone(),
            uploads: Arc::new(AtomicU64::new(0)),
        };
        handles.insert(username.to_string(), handle.clone());
        drop(handles);

        let username = username.to_string();
        let ankiconnect = self
            .ankiconnect_user
            .as_ref()
            .filter(|ac| ac.username == username)
            .map(|ac| AnkiConnectState {
                config: AnkiConnectConfig {
                    api_key: ac.api_key.clone(),
                    ..AnkiConnectConfig::default()
                },
                fetcher: HttpMediaSourceFetcher::new(),
                trigger: AccountSyncTrigger {
                    accounts: Arc::clone(&self.accounts),
                    username: username.clone(),
                },
            });
        let replay_wake = match self.replay {
            ReplayChecks::Off => None,
            ReplayChecks::On => {
                let (wake, woken) = std::sync::mpsc::sync_channel(1);
                replay::spawn(handle.clone(), username.clone(), dir.join("replay"), woken);
                Some(wake)
            }
        };
        let (clock, seeds) = (Arc::clone(&self.clock), self.seeds);
        thread::spawn(move || {
            match Worker::open(&dir, &username, ankiconnect, clock, seeds, replay_wake) {
                Ok(worker) => worker.run(rx),
                Err(reason) => {
                    tracing::error!(user = %username, error = %reason, "user collection unavailable");
                    run_failed(reason, rx);
                }
            }
        });
        handle
    }
}
