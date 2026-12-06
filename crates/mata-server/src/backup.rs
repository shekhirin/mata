//! Scheduled one-way backup of each user's collection and media to an Anki sync server
//! (AnkiWeb by default), plus dated local snapshots of the collection.
//!
//! Per user, under `users/NAME/`:
//! - `backup/account.json` (0600): the backup account's host key and sync endpoint, from
//!   `mata-server backup set`. Its password is never stored.
//! - `backup/ledger.json`: [`Ledger`], what the backup holds and any snapshot waiting
//!   for approval; `backup/pending.anki2` is that snapshot.
//! - `backups/`: zstd-compressed local snapshots, rotated like Anki's own backups. Each
//!   is a pair: `collection-STAMP-ID.anki2.zst`, the Anki database (`ID` is the AnkiWeb
//!   snapshot id), and `collection-STAMP-ID.mata.zst`, its Mata layer, written first
//!   so a snapshot whose Anki half exists is whole. `backup restore` puts back both,
//!   keeping the collection it replaces as `backup/before-restore-STAMP.*.zst`.
//!
//! The server and the `backup` CLI both change the ledger, so every change is a
//! read-modify-write under an exclusive lock on `backup/lock`. The scheduler never holds
//! it across network I/O, so status and decisions from devices never wait on an upload.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use mata_core::{
    Clock, Collection, FsMediaStore, SYNC_DB_BYTES_MAX, export_layer_file, export_sqlite_file,
    restore_from_files,
};
use mata_sync::auth::normalize_username;
use mata_sync::backup::{
    BackupStatus, Ledger, Phase, Plan, Resolution, ResolveError, ShrinkLimit, Snapshot,
    StatusPhase, remote_summary, upload_snapshot,
};
use mata_sync::framing::{ORIGINAL_SIZE_HEADER_NAME, SYNC_HEADER_NAME};
use mata_sync::{
    ClientVersion, MirrorMediaState, SyncClient, SyncRequest, SyncResponse, SyncTransport,
    TransportError,
};
use serde::{Deserialize, Serialize};

use crate::platform::SystemClock;
use crate::telemetry;
use crate::users::Users;

pub const ANKIWEB_ENDPOINT: &str = "https://sync.ankiweb.net/";
const ACCOUNT_FILE: &str = "account.json";
const LEDGER_FILE: &str = "ledger.json";
const PENDING_FILE: &str = "pending.anki2";
const LOCK_FILE: &str = "lock";
const SNAPSHOT_PREFIX: &str = "collection-";
const SNAPSHOT_SUFFIX: &str = ".anki2.zst";
/// The Mata layer beside a local snapshot: its name with this for [`SNAPSHOT_SUFFIX`].
const LAYER_SUFFIX: &str = ".mata.zst";
/// A run's uncompressed copy of the collection, in `backup/` while it is checked,
/// uploaded and compressed; removed at the end of the run.
const RUN_ANKI_FILE: &str = "run.anki2";
const RUN_LAYER_FILE: &str = "run.mata";
/// `backup restore` decompresses a snapshot here, in the user's directory, first.
const RESTORE_ANKI_FILE: &str = "restore.anki2";
const RESTORE_LAYER_FILE: &str = "restore.mata";
/// What `backup restore` keeps of the collection it replaces, in `backup/`.
const RESTORE_POINT_PREFIX: &str = "before-restore-";
/// Held by a serving process for its lifetime, so `backup restore` never rewrites a
/// collection a user's worker has open.
const SERVER_LOCK_FILE: &str = "server.lock";
/// Characters of the snapshot id in a local snapshot's name: enough to tell
/// consecutive snapshots apart, which is all the name needs to do.
const SNAPSHOT_NAME_ID_LEN: usize = 12;

/// How many local snapshots to keep: the newest per day, then per week, then per month.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    pub daily: usize,
    pub weekly: usize,
    pub monthly: usize,
}

impl Retention {
    /// Anki's own backup defaults (Preferences → Backups).
    pub const ANKI: Self = Self {
        daily: 12,
        weekly: 10,
        monthly: 9,
    };

    fn keeps_any(self) -> bool {
        self.daily + self.weekly + self.monthly > 0
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Policy {
    pub interval: Duration,
    pub shrink: ShrinkLimit,
    pub retention: Retention,
    /// Bounds one HTTP exchange with the backup server, so a stalled connection fails
    /// the run (and is retried next run) instead of stopping every user's backups.
    pub request_timeout: Duration,
}

impl Policy {
    fn interval_ms(&self) -> i64 {
        i64::try_from(self.interval.as_millis()).unwrap_or(i64::MAX)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Account {
    username: String,
    host_key: String,
    endpoint: String,
}

fn client_version() -> ClientVersion {
    // AnkiWeb rejects unknown client names, as for the apps (mata-ffi).
    ClientVersion::upstream(
        "anki",
        mata_sync::UPSTREAM_ANKI_VERSION,
        &format!("mata-server-{}", env!("CARGO_PKG_VERSION")),
        std::env::consts::OS,
    )
}

/// Sync requests over HTTP(S), handing redirects back to the client as upstream expects.
pub struct HttpTransport {
    agent: ureq::Agent,
    base: String,
}

fn base_url(endpoint: &str) -> Result<String, String> {
    let trimmed = endpoint.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(format!("sync endpoint {endpoint:?} must be an http(s) URL"));
    }
    Ok(if trimmed.ends_with('/') {
        trimmed.to_string()
    } else {
        format!("{trimmed}/")
    })
}

impl HttpTransport {
    pub fn new(endpoint: &str, timeout: Duration) -> Result<Self, String> {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .timeout_global(Some(timeout))
            .build()
            .new_agent();
        Ok(Self {
            agent,
            base: base_url(endpoint)?,
        })
    }

    pub fn base(&self) -> &str {
        &self.base
    }
}

impl SyncTransport for HttpTransport {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        let url = format!("{}{}", self.base, request.endpoint.path());
        let mut builder = self
            .agent
            .post(&url)
            .header("Content-Type", "application/octet-stream");
        if let Some(header) = &request.header {
            builder = builder.header(SYNC_HEADER_NAME, header.to_json());
        }
        let mut response = builder
            .send(&request.body[..])
            .map_err(|err| TransportError::Disconnected(err.to_string()))?;
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let original_size = header(ORIGINAL_SIZE_HEADER_NAME).and_then(|v| v.parse().ok());
        let location = header("location");
        let status = response.status().as_u16();
        // The largest body the protocol sends is a full download of a collection.
        let body = response
            .body_mut()
            .with_config()
            .limit(u64::try_from(SYNC_DB_BYTES_MAX).unwrap_or(u64::MAX))
            .read_to_vec()
            .map_err(|err| TransportError::Disconnected(err.to_string()))?;
        Ok(SyncResponse {
            status,
            body,
            original_size,
            location,
        })
    }

    fn redirect(&mut self, endpoint: &str) -> Result<(), TransportError> {
        let target = base_url(endpoint).map_err(TransportError::Redirect)?;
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

fn user_dir(data_dir: &Path, user: &str) -> PathBuf {
    data_dir.join("users").join(user)
}

fn backup_dir(data_dir: &Path, user: &str) -> PathBuf {
    user_dir(data_dir, user).join("backup")
}

fn io(what: &str, path: &Path) -> impl FnOnce(std::io::Error) -> String {
    let path = path.display().to_string();
    let what = what.to_string();
    move |err| format!("{what} {path}: {err}")
}

/// Writes `bytes` to `path` atomically (rename over it), readable only by its owner.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(io("create", &tmp))?;
    file.write_all(bytes).map_err(io("write", &tmp))?;
    file.sync_all().map_err(io("sync", &tmp))?;
    fs::rename(&tmp, path).map_err(io("rename to", path))
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("read {}: {err}", path.display())),
    }
}

fn remove_optional(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("remove {}: {err}", path.display())),
    }
}

/// One user's backup state on disk, locked for the lifetime of the value.
struct Locked {
    dir: PathBuf,
    _lock: File,
}

impl Locked {
    fn open(data_dir: &Path, user: &str) -> Result<Self, String> {
        let dir = backup_dir(data_dir, user);
        fs::create_dir_all(&dir).map_err(io("create", &dir))?;
        let path = dir.join(LOCK_FILE);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(io("open", &path))?;
        lock.lock().map_err(io("lock", &path))?;
        Ok(Self { dir, _lock: lock })
    }

    fn account(&self) -> Result<Option<Account>, String> {
        let path = self.dir.join(ACCOUNT_FILE);
        read_optional(&path)?
            .map(|bytes| {
                serde_json::from_slice(&bytes)
                    .map_err(|err| format!("parse {}: {err}", path.display()))
            })
            .transpose()
    }

    fn set_account(&self, account: &Account) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(account).map_err(|err| err.to_string())?;
        write_private(&self.dir.join(ACCOUNT_FILE), &json)
    }

    fn ledger(&self) -> Result<Ledger, String> {
        let path = self.dir.join(LEDGER_FILE);
        Ok(match read_optional(&path)? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map_err(|err| format!("parse {}: {err}", path.display()))?,
            None => Ledger::default(),
        })
    }

    fn set_ledger(&self, ledger: &Ledger) -> Result<(), String> {
        let json = serde_json::to_vec_pretty(ledger).map_err(|err| err.to_string())?;
        write_private(&self.dir.join(LEDGER_FILE), &json)
    }

    fn update<T>(&self, change: impl FnOnce(&mut Ledger) -> T) -> Result<T, String> {
        let mut ledger = self.ledger()?;
        let out = change(&mut ledger);
        self.set_ledger(&ledger)?;
        Ok(out)
    }

    fn pending(&self, clock: &dyn Clock) -> Result<Option<Snapshot>, String> {
        let path = self.dir.join(PENDING_FILE);
        read_optional(&path)?
            .map(|bytes| {
                Snapshot::from_sqlite(bytes, clock)
                    .map_err(|err| format!("{}: {err}", path.display()))
            })
            .transpose()
    }

    fn set_pending(&self, snapshot: &Snapshot) -> Result<(), String> {
        write_private(&self.dir.join(PENDING_FILE), snapshot.sqlite())
    }

    fn clear_pending(&self) -> Result<(), String> {
        remove_optional(&self.dir.join(PENDING_FILE))
    }

    /// Forgets everything about the backup account, keeping local snapshots.
    fn reset(&self) -> Result<(), String> {
        for file in [ACCOUNT_FILE, LEDGER_FILE, PENDING_FILE] {
            remove_optional(&self.dir.join(file))?;
        }
        Ok(())
    }
}

fn status_of(
    account: Option<&Account>,
    ledger: &Ledger,
    policy: &Policy,
    running: bool,
) -> BackupStatus {
    let Some(account) = account else {
        return BackupStatus {
            backup_user: None,
            phase: StatusPhase::NotConfigured,
            backup: None,
            last_success_ms: None,
            last_failure: None,
            next_run_ms: None,
            running: false,
        };
    };
    BackupStatus {
        backup_user: Some(account.username.clone()),
        phase: (&ledger.phase).into(),
        backup: ledger.baseline.as_ref().map(|s| s.counts()),
        last_success_ms: ledger.last_success_ms,
        last_failure: ledger.last_failure.clone(),
        next_run_ms: next_run_ms(ledger, policy),
        running,
    }
}

/// `None` means as soon as the scheduler sees the account.
fn next_run_ms(ledger: &Ledger, policy: &Policy) -> Option<i64> {
    if ledger.approved().is_some() {
        return ledger.last_run_ms;
    }
    ledger
        .last_run_ms
        .map(|t| t.saturating_add(policy.interval_ms()))
}

/// The running server's side of backups: the scheduler thread and what devices ask.
pub struct Backups {
    data_dir: PathBuf,
    policy: Policy,
    running: Arc<Mutex<BTreeSet<String>>>,
    wake: SyncSender<()>,
}

impl Backups {
    pub fn spawn(data_dir: PathBuf, users: Arc<Users>, policy: Policy) -> Arc<Self> {
        // One pending wake is all a sleeping scheduler needs to rescan.
        let (wake, rx) = std::sync::mpsc::sync_channel(1);
        let running = Arc::new(Mutex::new(BTreeSet::new()));
        let mut scheduler = Scheduler {
            data_dir: data_dir.clone(),
            users,
            policy,
            running: Arc::clone(&running),
            mirrors: BTreeMap::new(),
            clock: SystemClock,
        };
        thread::spawn(move || scheduler.run(&rx));
        Arc::new(Self {
            data_dir,
            policy,
            running,
            wake,
        })
    }

    /// Asks the scheduler to look again now: for an approval, or an account the CLI added.
    pub fn wake(&self) {
        match self.wake.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => {}
            Err(TrySendError::Disconnected(())) => {
                tracing::error!("backup scheduler stopped")
            }
        }
    }

    fn is_running(&self, user: &str) -> bool {
        self.running
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(user)
    }

    /// Blocking: reads the user's backup files.
    pub fn status(&self, user: &str) -> Result<BackupStatus, String> {
        let locked = Locked::open(&self.data_dir, user)?;
        let account = locked.account()?;
        let ledger = locked.ledger()?;
        drop(locked);
        self.wake();
        Ok(status_of(
            account.as_ref(),
            &ledger,
            &self.policy,
            self.is_running(user),
        ))
    }

    /// Blocking. `Ok(Err(_))` when the snapshot is no longer the one waiting.
    pub fn resolve(
        &self,
        user: &str,
        snapshot_id: &str,
        resolution: Resolution,
    ) -> Result<Result<BackupStatus, ResolveError>, String> {
        let locked = Locked::open(&self.data_dir, user)?;
        let Some(account) = locked.account()? else {
            return Ok(Err(ResolveError::Superseded(snapshot_id.to_string())));
        };
        let outcome = locked.update(|ledger| ledger.resolve(snapshot_id, resolution))?;
        if outcome.is_ok() && resolution == Resolution::Keep {
            locked.clear_pending()?;
        }
        let ledger = locked.ledger()?;
        drop(locked);
        if outcome.is_ok() {
            tracing::info!(
                user,
                snapshot = snapshot_id,
                ?resolution,
                "backup snapshot resolved"
            );
            self.wake();
        }
        Ok(outcome
            .map(|()| status_of(Some(&account), &ledger, &self.policy, self.is_running(user))))
    }
}

struct Mirror {
    account: Account,
    state: MirrorMediaState,
}

struct Scheduler {
    data_dir: PathBuf,
    users: Arc<Users>,
    policy: Policy,
    running: Arc<Mutex<BTreeSet<String>>>,
    /// What each user's backup server holds of their media. Rebuilt from the server's
    /// change list after a restart; its local hashes are rebuilt by one rescan.
    mirrors: BTreeMap<String, Mirror>,
    clock: SystemClock,
}

impl Scheduler {
    fn run(&mut self, wake: &Receiver<()>) {
        loop {
            let next = match self.tick() {
                Ok(next) => next,
                Err(err) => {
                    tracing::error!(error = %err, "backup scheduler");
                    None
                }
            };
            let wait = next.map_or(self.policy.interval, |due| {
                Duration::from_millis(
                    u64::try_from(due.saturating_sub(self.clock.now_epoch_ms())).unwrap_or(0),
                )
            });
            match wake.recv_timeout(wait) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn configured_users(&self) -> Result<Vec<String>, String> {
        let root = self.data_dir.join("users");
        let mut out = Vec::new();
        for entry in fs::read_dir(&root).map_err(io("list", &root))? {
            let entry = entry.map_err(io("list", &root))?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if entry.path().join("backup").join(ACCOUNT_FILE).is_file() {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    /// Runs every due backup; returns when the next one is due.
    fn tick(&mut self) -> Result<Option<i64>, String> {
        let mut next: Option<i64> = None;
        for user in self.configured_users()? {
            let ledger = Locked::open(&self.data_dir, &user)?.ledger()?;
            let now = self.clock.now_epoch_ms();
            let due = next_run_ms(&ledger, &self.policy).is_none_or(|at| at <= now);
            if due {
                let span = tracing::info_span!("backup.run", user = %user);
                let _entered = span.enter();
                self.set_running(&user, true);
                let started = Instant::now();
                let outcome = self.run_user(&user);
                metrics::histogram!(telemetry::BACKUP_RUN_DURATION).record(started.elapsed());
                self.set_running(&user, false);
                let label = if outcome.is_ok() {
                    "success"
                } else {
                    "failure"
                };
                metrics::counter!(telemetry::BACKUP_RUNS, "outcome" => label).increment(1);
                if let Err(err) = outcome {
                    tracing::error!(error = %err, "backup failed");
                    let now = self.clock.now_epoch_ms();
                    Locked::open(&self.data_dir, &user)?.update(|l| l.failed(err, now))?;
                }
            }
            let ledger = Locked::open(&self.data_dir, &user)?.ledger()?;
            report(&user, &ledger);
            if let Some(at) = next_run_ms(&ledger, &self.policy) {
                next = Some(next.map_or(at, |n| n.min(at)));
            }
        }
        Ok(next)
    }

    fn set_running(&self, user: &str, on: bool) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if on {
            running.insert(user.to_string());
        } else {
            running.remove(user);
        }
    }

    fn run_user(&mut self, user: &str) -> Result<(), String> {
        let started = self.clock.now_epoch_ms();
        let (account, ledger) = {
            let locked = Locked::open(&self.data_dir, user)?;
            let Some(account) = locked.account()? else {
                return Ok(());
            };
            let ledger = locked.update(|l| {
                l.last_run_ms = Some(started);
                l.clone()
            })?;
            (account, ledger)
        };
        let mut transport = HttpTransport::new(&account.endpoint, self.policy.request_timeout)?;
        let client = SyncClient::from_host_key(&account.host_key, client_version());
        let result = self.run_with(user, &account, &ledger, &client, &mut transport);
        if transport.base() != account.endpoint {
            // AnkiWeb moved the account; keep talking to where it lives now.
            let locked = Locked::open(&self.data_dir, user)?;
            if locked.account()?.as_ref() == Some(&account) {
                locked.set_account(&Account {
                    endpoint: transport.base().to_string(),
                    ..account.clone()
                })?;
            }
        }
        result
    }

    fn run_with(
        &mut self,
        user: &str,
        account: &Account,
        ledger: &Ledger,
        client: &SyncClient,
        transport: &mut HttpTransport,
    ) -> Result<(), String> {
        let clock = self.clock;
        if ledger.baseline.is_none() {
            // The guard compares against what the backup holds, before the first upload too.
            let held = remote_summary(client, transport, &clock)
                .map_err(|err| format!("read backup: {err}"))?;
            Locked::open(&self.data_dir, user)?.update(|l| {
                if l.baseline.is_none() {
                    l.baseline = held;
                }
            })?;
        }

        let approved = {
            let locked = Locked::open(&self.data_dir, user)?;
            match locked.ledger()?.approved().map(|s| s.id()) {
                Some(id) => {
                    let snapshot = locked
                        .pending(&clock)?
                        .ok_or("the approved snapshot's file is missing")?;
                    if snapshot.summary().id() != id {
                        return Err(format!(
                            "the pending snapshot file is not the approved snapshot {id}"
                        ));
                    }
                    Some(snapshot)
                }
                None => None,
            }
        };
        if let Some(snapshot) = approved {
            self.upload(user, client, transport, &snapshot)?;
            Locked::open(&self.data_dir, user)?.clear_pending()?;
        }

        let run = RunFiles::new(&backup_dir(&self.data_dir, user))?;
        self.users
            .get(user)
            .snapshot_blocking(&run.anki, &run.layer)?;
        let sqlite = fs::read(&run.anki).map_err(io("read", &run.anki))?;
        let snapshot =
            Snapshot::from_sqlite(sqlite, &clock).map_err(|err| format!("snapshot: {err}"))?;
        keep_local(
            &user_dir(&self.data_dir, user),
            self.policy.retention,
            clock.now_epoch_ms(),
            &snapshot,
            &run,
        )?;
        run.remove()?;
        let plan = {
            let locked = Locked::open(&self.data_dir, user)?;
            let now = clock.now_epoch_ms();
            let plan = locked.update(|l| l.plan(snapshot.summary(), self.policy.shrink, now))?;
            if let Plan::Block(blocked) = &plan {
                locked.set_pending(&snapshot)?;
                locked.update(|l| l.block(blocked.clone()))?;
            }
            plan
        };
        match plan {
            Plan::Skip => {}
            Plan::Upload => self.upload(user, client, transport, &snapshot)?,
            Plan::Block(blocked) => {
                tracing::warn!(
                    snapshot = blocked.id(),
                    findings = ?blocked.findings,
                    "backup snapshot waits for approval"
                );
            }
        }

        let media_dir = user_dir(&self.data_dir, user).join("collection.media");
        let media = FsMediaStore::open_dir_tagged(&media_dir, "backup")
            .map_err(|err| format!("open media: {err}"))?;
        let mirror = match self.mirrors.remove(user) {
            Some(mirror) if mirror.account == *account => mirror,
            _ => Mirror {
                account: account.clone(),
                state: MirrorMediaState::default(),
            },
        };
        let mirror = self.mirrors.entry(user.to_string()).or_insert(mirror);
        client
            .mirror_media(transport, &media, &mut mirror.state, &mut |_| {})
            .map_err(|err| format!("media: {err}"))?;
        let now = clock.now_epoch_ms();
        Locked::open(&self.data_dir, user)?.update(|l| {
            l.last_success_ms = Some(now);
            l.last_failure = None;
        })?;
        Ok(())
    }

    fn upload(
        &self,
        user: &str,
        client: &SyncClient,
        transport: &mut HttpTransport,
        snapshot: &Snapshot,
    ) -> Result<(), String> {
        let clock = self.clock;
        upload_snapshot(client, transport, snapshot, &clock)
            .map_err(|err| format!("upload: {err}"))?;
        let now = clock.now_epoch_ms();
        Locked::open(&self.data_dir, user)?.update(|l| l.uploaded(snapshot.summary(), now))?;
        let c = snapshot.summary().counts();
        tracing::info!(
            snapshot = snapshot.summary().id(),
            notes = c.notes,
            cards = c.cards,
            reviews = c.reviews,
            "backup uploaded"
        );
        Ok(())
    }
}

/// The user's backup state as gauges, from the ledger every tick reads anyway.
fn report(user: &str, ledger: &Ledger) {
    let user = user.to_string();
    if let Some(ms) = ledger.last_success_ms {
        // Epoch milliseconds fit an f64 exactly for the next quarter million years.
        metrics::gauge!(telemetry::BACKUP_LAST_SUCCESS, "user" => user.clone())
            .set(ms as f64 / 1000.0);
    }
    let waiting = matches!(ledger.phase, Phase::Blocked { .. });
    metrics::gauge!(telemetry::BACKUP_AWAITING_APPROVAL, "user" => user).set(if waiting {
        1.0
    } else {
        0.0
    });
}

/// A run's uncompressed copy of the collection (see [`RUN_ANKI_FILE`]).
struct RunFiles {
    anki: PathBuf,
    layer: PathBuf,
}

impl RunFiles {
    /// Clears what an interrupted run left: `VACUUM INTO` writes only new files.
    fn new(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(io("create", dir))?;
        let run = Self {
            anki: dir.join(RUN_ANKI_FILE),
            layer: dir.join(RUN_LAYER_FILE),
        };
        run.remove()?;
        Ok(run)
    }

    fn remove(&self) -> Result<(), String> {
        remove_optional(&self.anki)?;
        remove_optional(&self.layer)
    }
}

/// Writes a local snapshot of `run` when the collection changed since the newest one,
/// then rotates. Local snapshots are what a bug that got past the guard can be undone from.
fn keep_local(
    user_dir: &Path,
    retention: Retention,
    now_ms: i64,
    snapshot: &Snapshot,
    run: &RunFiles,
) -> Result<(), String> {
    if !retention.keeps_any() {
        return Ok(());
    }
    let dir = write_local(user_dir, now_ms, snapshot, run)?;
    for stale in rotate(&local_snapshots(&dir)?, retention) {
        remove_optional(&dir.join(&stale.file))?;
        remove_optional(&dir.join(layer_name(&stale.file)))?;
    }
    Ok(())
}

/// Writes a local snapshot of `run` unless the newest one already holds it; returns
/// the snapshots' directory.
fn write_local(
    user_dir: &Path,
    now_ms: i64,
    snapshot: &Snapshot,
    run: &RunFiles,
) -> Result<PathBuf, String> {
    let dir = user_dir.join("backups");
    fs::create_dir_all(&dir).map_err(io("create", &dir))?;
    let names = local_snapshots(&dir)?;
    let id = snapshot.summary().id();
    let short = id
        .get(..SNAPSHOT_NAME_ID_LEN)
        .ok_or_else(|| format!("snapshot id {id:?} is too short to name"))?;
    if !names.last().is_some_and(|newest| newest.id == short) {
        let name = format!(
            "{SNAPSHOT_PREFIX}{}-{short}{SNAPSHOT_SUFFIX}",
            format_utc(now_ms)
        );
        // The layer first: an Anki half without its layer is a snapshot cut short.
        compress_private(&run.layer, &dir.join(layer_name(&name)))?;
        compress_private(&run.anki, &dir.join(&name))?;
    }
    Ok(dir)
}

/// The layer file of the local snapshot named `anki_file`.
fn layer_name(anki_file: &str) -> String {
    let stem = anki_file.strip_suffix(SNAPSHOT_SUFFIX).unwrap_or(anki_file);
    format!("{stem}{LAYER_SUFFIX}")
}

/// [`write_private`] of `from` compressed, streamed rather than loaded.
fn compress_private(from: &Path, to: &Path) -> Result<(), String> {
    let tmp = to.with_extension("tmp");
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .map_err(io("create", &tmp))?;
    let source = File::open(from).map_err(io("open", from))?;
    // Level 0 is zstd's default, as local snapshots were always written.
    let mut encoder =
        zstd::stream::write::Encoder::new(file, 0).map_err(io("compress into", &tmp))?;
    std::io::copy(&mut std::io::BufReader::new(source), &mut encoder)
        .map_err(io("compress into", &tmp))?;
    let file = encoder.finish().map_err(io("compress into", &tmp))?;
    file.sync_all().map_err(io("sync", &tmp))?;
    fs::rename(&tmp, to).map_err(io("rename to", to))
}

fn decompress(from: &Path, to: &Path) -> Result<(), String> {
    let source = File::open(from).map_err(io("open", from))?;
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(to)
        .map_err(io("create", to))?;
    zstd::stream::copy_decode(source, file).map_err(io("decompress into", to))
}

/// Takes the data directory's server lock, failing at once when another process holds
/// it. The lock lasts as long as the returned file is open.
pub fn lock_server(data_dir: &Path) -> Result<File, String> {
    fs::create_dir_all(data_dir).map_err(io("create", data_dir))?;
    let path = data_dir.join(SERVER_LOCK_FILE);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&path)
        .map_err(io("open", &path))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(fs::TryLockError::WouldBlock) => Err(format!(
            "another mata-server holds {}; stop it first",
            path.display()
        )),
        Err(fs::TryLockError::Error(err)) => Err(format!("lock {}: {err}", path.display())),
    }
}

/// Puts back the user's local snapshot `which` (its file name or snapshot id, the
/// newest when several share an id): Anki database and Mata layer together, after
/// keeping the collection as it was as a snapshot of its own. The caller holds
/// [`lock_server`]. Returns the snapshot's file name.
///
/// The restored collection's schema stamp moves on, so every device is asked for a
/// one-way sync instead of merging changes the server no longer has.
fn restore_local(user_dir: &Path, which: &str, clock: &dyn Clock) -> Result<String, String> {
    let dir = user_dir.join("backups");
    let names = local_snapshots(&dir)?;
    let chosen = names
        .iter()
        .rev()
        .find(|s| s.file == which || s.id == which)
        .ok_or_else(|| format!("no local snapshot {which:?} under {}", dir.display()))?;
    let layer = dir.join(layer_name(&chosen.file));
    if !layer.try_exists().map_err(io("stat", &layer))? {
        return Err(format!(
            "{} has no Mata layer ({} is missing): it predates layer snapshots, so restoring it would pair it with another state",
            chosen.file,
            layer.display()
        ));
    }
    let staged = RunFiles {
        anki: user_dir.join(RESTORE_ANKI_FILE),
        layer: user_dir.join(RESTORE_LAYER_FILE),
    };
    staged.remove()?;
    let restored = (|| {
        decompress(&dir.join(&chosen.file), &staged.anki)?;
        decompress(&layer, &staged.layer)?;
        let mut col = Collection::open_files(
            &user_dir.join("collection.anki2"),
            &user_dir.join("mata_state.db"),
            clock,
        )
        .map_err(|err| format!("open collection: {err}"))?;
        keep_restore_point(user_dir, &col, clock)?;
        restore_from_files(&mut col, &staged.anki, &staged.layer)
            .map_err(|err| format!("restore {}: {err}", chosen.file))?;
        let now = clock.now_epoch_ms();
        col.anki_connection()
            .execute(
                "UPDATE col SET scm = max(scm + 1, ?1), mod = ?1 WHERE id = 1",
                [now],
            )
            .map_err(|err| format!("force a one-way sync: {err}"))?;
        Ok(chosen.file.clone())
    })();
    staged.remove()?;
    restored
}

/// The collection as it stands, kept before a restore replaces it, so a restore of the
/// wrong snapshot can itself be undone. Kept as is, unchecked: a collection being
/// restored over is often a broken one. Outside `backups/`, so rotation never drops it.
fn keep_restore_point(user_dir: &Path, col: &Collection, clock: &dyn Clock) -> Result<(), String> {
    let dir = user_dir.join("backup");
    let run = RunFiles::new(&dir)?;
    export_layer_file(col, &run.layer).map_err(|err| format!("export layer: {err}"))?;
    export_sqlite_file(col, &run.anki).map_err(|err| format!("export collection: {err}"))?;
    let name = format!(
        "{RESTORE_POINT_PREFIX}{}{SNAPSHOT_SUFFIX}",
        format_utc(clock.now_epoch_ms())
    );
    compress_private(&run.layer, &dir.join(layer_name(&name)))?;
    compress_private(&run.anki, &dir.join(&name))?;
    run.remove()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LocalSnapshot {
    file: String,
    day: i64,
    month: (i64, u32),
    id: String,
}

/// Local snapshots, oldest first.
fn local_snapshots(dir: &Path) -> Result<Vec<LocalSnapshot>, String> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).map_err(io("list", dir))? {
        let entry = entry.map_err(io("list", dir))?;
        let Ok(file) = entry.file_name().into_string() else {
            continue;
        };
        if let Some(snapshot) = parse_snapshot_name(&file) {
            out.push(snapshot);
        }
    }
    // The UTC timestamp leads the name, so names sort by age.
    out.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(out)
}

fn parse_snapshot_name(file: &str) -> Option<LocalSnapshot> {
    let stem = file
        .strip_prefix(SNAPSHOT_PREFIX)?
        .strip_suffix(SNAPSHOT_SUFFIX)?;
    // 2026-11-30T12-00-00Z-<id>
    let (stamp, id) = stem.split_at_checked(20)?;
    let id = id.strip_prefix('-')?;
    let year: i64 = stamp.get(0..4)?.parse().ok()?;
    let month: u32 = stamp.get(5..7)?.parse().ok()?;
    let day: u32 = stamp.get(8..10)?.parse().ok()?;
    Some(LocalSnapshot {
        file: file.to_string(),
        day: days_from_civil(year, month, day),
        month: (year, month),
        id: id.to_string(),
    })
}

/// Which snapshots to delete: walking newest to oldest, each keeps its slot if it is
/// the newest of its day within the daily count, else of its week, else of its month.
fn rotate(oldest_first: &[LocalSnapshot], keep: Retention) -> Vec<LocalSnapshot> {
    let (mut days, mut weeks, mut months) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let mut stale = Vec::new();
    for snapshot in oldest_first.iter().rev() {
        let week = snapshot.day.div_euclid(7);
        let covered = days.contains(&snapshot.day);
        if days.len() < keep.daily && !covered {
            days.insert(snapshot.day);
        } else if weeks.len() < keep.weekly && !covered && !weeks.contains(&week) {
            weeks.insert(week);
        } else if months.len() < keep.monthly
            && !covered
            && !weeks.contains(&week)
            && !months.contains(&snapshot.month)
        {
            months.insert(snapshot.month);
        } else {
            stale.push(snapshot.clone());
        }
    }
    stale
}

/// Days since 1970-01-01 of a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = u32::try_from(doy - (153 * mp + 2) / 5 + 1).unwrap_or(1);
    let month = u32::try_from(if mp < 10 { mp + 3 } else { mp - 9 }).unwrap_or(1);
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// `2026-11-30T12-00-00Z`: ISO 8601 with `-` for `:`, which file names cannot hold everywhere.
fn format_utc(epoch_ms: i64) -> String {
    let secs = epoch_ms.div_euclid(1000);
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}-{:02}-{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

pub enum AdminError {
    Usage(String),
    Failed(String),
}

/// `mata-server backup ...`.
pub fn admin(mut argv: impl Iterator<Item = String>, timeout: Duration) -> Result<(), AdminError> {
    let usage = |msg: &str| AdminError::Usage(msg.to_string());
    let action = argv.next().ok_or_else(|| usage("missing backup command"))?;
    let mut positional = Vec::new();
    let mut data_dir = None;
    let mut endpoint = ANKIWEB_ENDPOINT.to_string();
    while let Some(arg) = argv.next() {
        match arg.as_str() {
            "--data-dir" => {
                data_dir = Some(PathBuf::from(
                    argv.next()
                        .ok_or_else(|| usage("--data-dir requires a value"))?,
                ))
            }
            "--endpoint" => {
                endpoint = argv
                    .next()
                    .ok_or_else(|| usage("--endpoint requires a value"))?
            }
            flag if flag.starts_with('-') => {
                return Err(AdminError::Usage(format!("unknown argument: {flag}")));
            }
            _ => positional.push(arg),
        }
    }
    let data_dir = data_dir.ok_or_else(|| usage("--data-dir is required"))?;
    let mut positional = positional.into_iter();
    let name = positional
        .next()
        .ok_or_else(|| usage("missing user NAME"))?;
    let user = normalize_username(&name).map_err(|err| AdminError::Usage(err.to_string()))?;
    if !crate::accounts::list(&data_dir)
        .map_err(AdminError::Failed)?
        .contains(&user)
    {
        return Err(AdminError::Failed(format!(
            "no sync account {user:?} (create it with `user add`)"
        )));
    }
    let failed = AdminError::Failed;
    let extra = |mut rest: std::vec::IntoIter<String>| match rest.next() {
        Some(arg) => Err(AdminError::Usage(format!("unexpected argument: {arg}"))),
        None => Ok(()),
    };
    match action.as_str() {
        "set" => {
            extra(positional)?;
            let username = read_line("AnkiWeb username: ").map_err(failed)?;
            let password = crate::admin::read_password().map_err(failed)?;
            let mut transport = HttpTransport::new(&endpoint, timeout).map_err(failed)?;
            let client = SyncClient::login(&mut transport, &username, &password, client_version())
                .map_err(|err| AdminError::Failed(format!("log in to {endpoint}: {err}")))?;
            // `meta` moves the account to its sync host now, so every run starts there.
            let meta = client
                .meta(&mut transport)
                .map_err(|err| AdminError::Failed(format!("meta: {err}")))?;
            if !meta.should_continue {
                return Err(AdminError::Failed(format!(
                    "{endpoint} refused: {}",
                    meta.server_message
                )));
            }
            let locked = Locked::open(&data_dir, &user).map_err(failed)?;
            locked.reset().map_err(failed)?;
            let account = Account {
                username,
                host_key: client.host_key().to_string(),
                endpoint: transport.base().to_string(),
            };
            locked.set_account(&account).map_err(failed)?;
            println!(
                "{user} now backs up to {} at {}; a running server starts at its next device sync or scheduled run",
                account.username, account.endpoint
            );
        }
        "status" => {
            extra(positional)?;
            let locked = Locked::open(&data_dir, &user).map_err(failed)?;
            let ledger = locked.ledger().map_err(failed)?;
            let account = locked.account().map_err(failed)?;
            let policy = Policy {
                interval: Duration::ZERO,
                shrink: ShrinkLimit::from_per_mille(0)
                    .map_err(|e| AdminError::Failed(e.to_string()))?,
                retention: Retention::ANKI,
                request_timeout: timeout,
            };
            let mut status = status_of(account.as_ref(), &ledger, &policy, false);
            // The interval is the server's flag, unknown here.
            status.next_run_ms = None;
            println!(
                "{}",
                serde_json::to_string_pretty(&status)
                    .map_err(|e| AdminError::Failed(e.to_string()))?
            );
        }
        "resolve" => {
            let id = positional
                .next()
                .ok_or_else(|| usage("missing SNAPSHOT_ID"))?;
            let resolution = match positional.next().as_deref() {
                Some("upload") => Resolution::Upload,
                Some("keep") => Resolution::Keep,
                _ => return Err(usage("resolve takes SNAPSHOT_ID upload|keep")),
            };
            extra(positional)?;
            let locked = Locked::open(&data_dir, &user).map_err(failed)?;
            locked
                .update(|l| l.resolve(&id, resolution))
                .map_err(failed)?
                .map_err(|err| AdminError::Failed(err.to_string()))?;
            if resolution == Resolution::Keep {
                locked.clear_pending().map_err(failed)?;
            }
            println!(
                "resolved {id}: {resolution:?}; a running server acts on it at its next device sync or scheduled run"
            );
        }
        "restore" => {
            let which = positional
                .next()
                .ok_or_else(|| usage("missing SNAPSHOT (a file under backups/ or its id)"))?;
            extra(positional)?;
            let _server = lock_server(&data_dir).map_err(failed)?;
            let file =
                restore_local(&user_dir(&data_dir, &user), &which, &SystemClock).map_err(failed)?;
            println!(
                "restored {user} from {file}; the collection before it was kept under {}. Every device \
                 now needs a one-way sync: choose download there.",
                user_dir(&data_dir, &user).join("backups").display()
            );
        }
        "remove" => {
            extra(positional)?;
            Locked::open(&data_dir, &user)
                .map_err(failed)?
                .reset()
                .map_err(failed)?;
            println!(
                "{user} no longer backs up; local snapshots under {} were kept",
                user_dir(&data_dir, &user).join("backups").display()
            );
        }
        other => {
            return Err(AdminError::Usage(format!(
                "unknown backup command: {other}"
            )));
        }
    }
    Ok(())
}

fn read_line(prompt: &str) -> Result<String, String> {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
    }
    let mut line = String::new();
    stdin
        .lock()
        .read_line(&mut line)
        .map_err(|err| format!("read stdin: {err}"))?;
    let line = line.trim().to_string();
    if line.is_empty() {
        return Err("empty username on stdin".to_string());
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(file: &str) -> LocalSnapshot {
        parse_snapshot_name(file).unwrap_or_else(|| panic!("{file}"))
    }

    #[test]
    fn dates_round_trip_and_format() {
        for days in [-1, 0, 59, 365, 11_016, 20_787, 100_000] {
            let (y, m, d) = civil_from_days(days);
            assert_eq!(days_from_civil(y, m, d), days);
        }
        assert_eq!(format_utc(0), "1970-01-01T00-00-00Z");
        assert_eq!(format_utc(1_796_040_000_000), "2026-11-30T12-00-00Z");
        let s = snap(&format!(
            "collection-{}-0123456789ab.anki2.zst",
            format_utc(1_796_040_000_000)
        ));
        assert_eq!((s.month, s.id.as_str()), ((2026, 11), "0123456789ab"));
        assert!(parse_snapshot_name("collection-junk.anki2.zst").is_none());
    }

    #[test]
    fn rotation_keeps_the_newest_per_day_then_week_then_month() {
        // One snapshot every 12 hours for 120 days.
        let names: Vec<LocalSnapshot> = (0..240)
            .map(|i| {
                snap(&format!(
                    "collection-{}-{i:012}.anki2.zst",
                    format_utc(1_790_000_000_000 + i * 43_200_000)
                ))
            })
            .collect();
        let keep = Retention {
            daily: 3,
            weekly: 2,
            monthly: 2,
        };
        let stale = rotate(&names, keep);
        let kept: Vec<&LocalSnapshot> = names.iter().filter(|n| !stale.contains(n)).collect();
        assert_eq!(kept.len(), 7);
        assert_eq!(
            kept.last().map(|n| &n.file),
            names.last().map(|n| &n.file),
            "the newest is always kept"
        );
        let mut days: Vec<i64> = kept.iter().map(|n| n.day).collect();
        days.dedup();
        assert_eq!(days.len(), 7, "one per slot");
        assert_eq!(
            rotate(
                &names,
                Retention {
                    daily: 0,
                    weekly: 0,
                    monthly: 0
                }
            )
            .len(),
            names.len()
        );
    }
}
