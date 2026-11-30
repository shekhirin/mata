//! The real `mata-server` HTTP stack driven in-process: requests go through axum's
//! routing, `anki-sync` header parsing, body limits, the account file and the per-user
//! worker threads exactly as from the network, but no socket is opened and every clock
//! the workers read is the simulation's.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use mata_core::{Clock, DeterministicRng};
use mata_server::accounts::{ACCOUNTS_FILE, Accounts};
use mata_server::backup::{Backups, Policy, Retention};
use mata_server::http::{AppState, router};
use mata_server::users::{Seeds, SharedClock, Users};
use mata_sync::AccountRegistry;
use mata_sync::backup::ShrinkLimit;
use mata_sync::framing::{ORIGINAL_SIZE_HEADER_NAME, SYNC_HEADER_NAME};
use mata_sync::{SYNC_DB_BYTES_MAX, SyncRequest, SyncResponse};
use tower::ServiceExt as _;

/// Logins verify a stored hash the same way at any iteration count; production's
/// count would make every simulated login take a large share of a second.
const LOGIN_ITERATIONS: u32 = 1;

/// No backup account exists in a simulation, so the scheduler only ever finds nothing
/// to do; it still runs, as in the server process, with no limit that could matter.
fn backup_policy() -> Result<Policy, String> {
    Ok(Policy {
        interval: Duration::MAX,
        shrink: ShrinkLimit::from_per_mille(ShrinkLimit::PER_MILLE_MAX)
            .map_err(|e| e.to_string())?,
        retention: Retention::ANKI,
        request_timeout: Duration::MAX,
    })
}

/// A status neither axum nor the server ever sends, so no client mistakes it for an
/// answer.
pub const NO_ANSWER_STATUS: u16 = 599;

/// The simulation's clock, shared with every user worker the server starts.
struct SimClock(Arc<AtomicI64>);

impl Clock for SimClock {
    fn now_epoch_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

pub struct HttpServer {
    data_dir: PathBuf,
    now_ms: Arc<AtomicI64>,
    seed: u64,
    restarts: u64,
    runtime: tokio::runtime::Runtime,
    /// Why the last restart failed to boot, which every later request is answered with.
    router: Result<Router, String>,
}

impl HttpServer {
    /// A server with `users` (name, password), keeping its files in a fresh directory
    /// named by `scenario` and `seed` that is removed when the server is dropped.
    pub fn start(
        scenario: &str,
        seed: u64,
        now_ms: i64,
        users: &[(&str, &str)],
    ) -> Result<Self, String> {
        let data_dir =
            std::env::temp_dir().join(format!("mata-sim-{scenario}-{}-{seed}", std::process::id()));
        if data_dir.exists() {
            std::fs::remove_dir_all(&data_dir)
                .map_err(|e| format!("clear {}: {e}", data_dir.display()))?;
        }
        std::fs::create_dir_all(data_dir.join("users"))
            .map_err(|e| format!("create {}: {e}", data_dir.display()))?;
        let mut rng = DeterministicRng::from_seed(seed);
        let mut registry = AccountRegistry::new();
        for (name, password) in users {
            registry
                .add_user(name, password, &mut rng, LOGIN_ITERATIONS)
                .map_err(|e| e.to_string())?;
        }
        let accounts: Vec<_> = registry.accounts().collect();
        let json = serde_json::to_vec(&accounts).map_err(|e| e.to_string())?;
        std::fs::write(data_dir.join(ACCOUNTS_FILE), json)
            .map_err(|e| format!("write accounts: {e}"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let now_ms = Arc::new(AtomicI64::new(now_ms));
        let router = boot(&data_dir, &now_ms, seed)?;
        Ok(Self {
            data_dir,
            now_ms,
            seed,
            restarts: 0,
            runtime,
            router: Ok(router),
        })
    }

    pub fn set_now(&self, now_ms: i64) {
        self.now_ms.store(now_ms, Ordering::SeqCst);
    }

    /// A process restart: every in-memory session and user worker is gone, the files
    /// stay. Workers draw from a new seed, as a new process would, so session keys of
    /// the previous run are never reissued.
    pub fn restart(&mut self) {
        self.restarts += 1;
        // Dropping the old router stops its backup scheduler, which drops its workers.
        self.router = Err("restarting".to_string());
        self.router = boot(
            &self.data_dir,
            &self.now_ms,
            self.seed.wrapping_add(self.restarts),
        );
    }

    /// What a client receives for `request`; a server that fails to answer at all
    /// (which the HTTP stack never should) is reported as status
    /// [`NO_ANSWER_STATUS`] so callers see it.
    pub fn handle(&mut self, request: SyncRequest) -> SyncResponse {
        let answer = match &self.router {
            Ok(router) => self.runtime.block_on(call(router.clone(), request)),
            Err(reason) => Err(format!("server failed to boot: {reason}")),
        };
        answer.unwrap_or_else(|err| SyncResponse {
            status: NO_ANSWER_STATUS,
            body: err.into_bytes(),
            original_size: None,
            location: None,
        })
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

fn boot(data_dir: &std::path::Path, now_ms: &Arc<AtomicI64>, seed: u64) -> Result<Router, String> {
    let accounts = Arc::new(Accounts::load(data_dir)?);
    let clock: SharedClock = Arc::new(SimClock(Arc::clone(now_ms)));
    let users = Arc::new(Users::new(
        data_dir.to_path_buf(),
        Arc::clone(&accounts),
        None,
        clock,
        Seeds::Fixed(seed),
    ));
    let backups = Backups::spawn(data_dir.to_path_buf(), Arc::clone(&users), backup_policy()?);
    // The server's default, so uploads are bounded as in production.
    Ok(router(AppState {
        accounts,
        users,
        backups,
        upload_bytes_max: SYNC_DB_BYTES_MAX,
    }))
}

async fn call(router: Router, request: SyncRequest) -> Result<SyncResponse, String> {
    let mut builder = axum::http::Request::post(format!("/{}", request.endpoint.path()))
        .header("content-type", "application/octet-stream");
    if let Some(header) = &request.header {
        builder = builder.header(SYNC_HEADER_NAME, header.to_json());
    }
    let req = builder
        .body(Body::from(request.body))
        .map_err(|e| e.to_string())?;
    let resp = match router.oneshot(req).await {
        Ok(resp) => resp,
        Err(never) => match never {},
    };
    let status = resp.status().as_u16();
    let original_size = resp
        .headers()
        .get(ORIGINAL_SIZE_HEADER_NAME)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    let location = resp
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = axum::body::to_bytes(resp.into_body(), SYNC_DB_BYTES_MAX)
        .await
        .map_err(|e| e.to_string())?;
    Ok(SyncResponse {
        status,
        body: body.to_vec(),
        original_size,
        location,
    })
}
