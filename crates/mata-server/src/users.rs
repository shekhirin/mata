//! One owning worker thread per user. It holds the user's collection, media
//! folder and sync state, so blocking SQLite/filesystem work never runs on the
//! async runtime and sync and AnkiConnect see a single collection.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use mata_ankiconnect::{
    ANKICONNECT_QUEUE_CAPACITY_MAX, AnkiConnectBackend, AnkiConnectConfig, AnkiConnectContext,
    AnkiConnectDispatcher, AnkiConnectError, AnkiConnectRequest, AnkiConnectResponse,
    HttpMediaSourceFetcher, SyncTrigger,
};
use mata_core::{Clock, Collection, DeterministicRng, FsMediaStore, MediaStore, export_sqlite_bytes};
use mata_sync::{
    MediaIndex, SyncEndpoint, SyncError, SyncHeader, SyncResponse, UserContext, UserSyncState,
};
use tokio::sync::{mpsc, oneshot};

use crate::accounts::Accounts;
use crate::platform::OsRng;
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
    /// The committed collection as SQLite bytes, for backups.
    Export {
        reply: oneshot::Sender<Result<Vec<u8>, String>>,
    },
}

#[derive(Clone)]
pub struct UserHandle {
    tx: mpsc::Sender<Command>,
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
            .send(Command::Sync {
                endpoint,
                header,
                body,
                reply,
            })
            .await
            .is_err()
        {
            return unavailable();
        }
        rx.await.unwrap_or_else(|_| unavailable())
    }

    /// For threads outside the async runtime (the backup scheduler). Only the copy runs
    /// on the worker; validating it is the caller's work, so syncs wait no longer.
    pub fn export_blocking(&self) -> Result<Vec<u8>, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .blocking_send(Command::Export { reply })
            .map_err(|_| "user worker is unavailable".to_string())?;
        rx.blocking_recv()
            .map_err(|_| "user worker dropped the export".to_string())?
    }
}

impl AnkiConnectBackend for UserHandle {
    fn dispatch(
        &self,
        req: AnkiConnectRequest,
        origin: Option<String>,
    ) -> Pin<Box<dyn Future<Output = AnkiConnectResponse> + Send + '_>> {
        Box::pin(async move {
            let (reply, rx) = oneshot::channel();
            if self
                .tx
                .send(Command::AnkiConnect { req, origin, reply })
                .await
                .is_err()
            {
                return AnkiConnectResponse::err("collection worker is unavailable");
            }
            rx.await
                .unwrap_or_else(|_| AnkiConnectResponse::err("collection worker dropped response"))
        })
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
    col: Collection,
    media: FsMediaStore,
    sync: UserSyncState,
    clock: SharedClock,
    rng: DeterministicRng,
    ankiconnect: Option<AnkiConnectState>,
}

impl Worker {
    fn open(
        dir: &Path,
        username: &str,
        ankiconnect: Option<AnkiConnectState>,
        clock: SharedClock,
        seeds: Seeds,
    ) -> Result<Self, String> {
        let media_dir = dir.join("collection.media");
        std::fs::create_dir_all(&media_dir)
            .map_err(|err| format!("create {}: {err}", media_dir.display()))?;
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
            col,
            media,
            sync: UserSyncState::new(index),
            clock,
            rng: DeterministicRng::from_seed(seed),
            ankiconnect,
        })
    }

    fn run(mut self, mut rx: mpsc::Receiver<Command>) {
        while let Some(cmd) = rx.blocking_recv() {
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
                    let _ = reply.send(self.sync.handle(ctx, endpoint, &header, &body));
                }
                Command::AnkiConnect { req, origin, reply } => {
                    let resp = match &self.ankiconnect {
                        None => {
                            AnkiConnectResponse::err("AnkiConnect is not enabled for this user")
                        }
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
                Command::Export { reply } => {
                    let _ = reply.send(export_sqlite_bytes(&self.col).map_err(|err| err.to_string()));
                }
            }
        }
    }
}

/// Answers every command with an error when the user's data cannot be opened,
/// keeping the failure visible instead of silently dropping requests.
fn run_failed(reason: String, mut rx: mpsc::Receiver<Command>) {
    while let Some(cmd) = rx.blocking_recv() {
        match cmd {
            Command::Sync { reply, .. } => {
                let _ = reply.send(SyncResponse::error(&SyncError::Internal(reason.clone())));
            }
            Command::AnkiConnect { reply, .. } => {
                let _ = reply.send(AnkiConnectResponse::err(reason.clone()));
            }
            Command::Export { reply } => {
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
            handles: Mutex::new(BTreeMap::new()),
        }
    }

    /// Returns the user's worker, spawning it on first use. `username` must
    /// already be normalized (it names the user's directory).
    pub fn get(&self, username: &str) -> UserHandle {
        let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(handle) = handles.get(username) {
            return handle.clone();
        }
        let (tx, rx) = mpsc::channel(ANKICONNECT_QUEUE_CAPACITY_MAX);
        let handle = UserHandle { tx };
        handles.insert(username.to_string(), handle.clone());
        drop(handles);

        let dir = self.data_dir.join("users").join(username);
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
        let (clock, seeds) = (Arc::clone(&self.clock), self.seeds);
        thread::spawn(move || match Worker::open(&dir, &username, ankiconnect, clock, seeds) {
            Ok(worker) => worker.run(rx),
            Err(reason) => {
                eprintln!("mata-server: {reason}");
                run_failed(reason, rx);
            }
        });
        handle
    }
}
