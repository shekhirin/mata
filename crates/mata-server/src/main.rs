use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::http::StatusCode;
use mata_ankiconnect::{
    AnkiConnectConfig, AnkiConnectServerConfig, AnkiConnectWorkerHandle, HttpMediaSourceFetcher,
};
use mata_core::{Clock, Collection, DeterministicRng, FsMediaStore};
use tokio::net::TcpListener;

/// Wall clock for the server process; deterministic crates only ever see it through `Clock`.
struct SystemClock;

impl SystemClock {
    fn read() -> Result<i64, String> {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|err| format!("system clock is before the Unix epoch: {err}"))?;
        i64::try_from(elapsed.as_millis())
            .map_err(|err| format!("system clock overflows epoch milliseconds: {err}"))
    }
}

impl Clock for SystemClock {
    fn now_epoch_ms(&self) -> i64 {
        match Self::read() {
            Ok(ms) => ms,
            // `main` validates the clock at startup, so this only fires if the host clock
            // is moved before 1970 while running; continuing would corrupt mtimes and ids.
            Err(msg) => panic!("{msg}"),
        }
    }
}

struct Args {
    bind: SocketAddr,
    data_dir: PathBuf,
    ankiconnect: Option<AnkiConnectArgs>,
}

struct AnkiConnectArgs {
    bind: SocketAddr,
    user: String,
    api_key: Option<String>,
}

const USAGE: &str = "usage: mata-server --bind ADDR --data-dir DIR \
[--ankiconnect [--ankiconnect-bind ADDR] [--ankiconnect-user NAME] [--ankiconnect-api-key KEY]]";

fn parse_args(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut bind = None;
    let mut data_dir = None;
    let mut ankiconnect = false;
    let mut ac_bind = None;
    let mut ac_user = None;
    let mut ac_api_key = None;

    while let Some(flag) = argv.next() {
        let mut value = |name: &str| {
            argv.next()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag.as_str() {
            "--bind" => bind = Some(parse_addr(&value("--bind")?)?),
            "--data-dir" => data_dir = Some(PathBuf::from(value("--data-dir")?)),
            "--ankiconnect" => ankiconnect = true,
            "--ankiconnect-bind" => ac_bind = Some(parse_addr(&value("--ankiconnect-bind")?)?),
            "--ankiconnect-user" => ac_user = Some(value("--ankiconnect-user")?),
            "--ankiconnect-api-key" => ac_api_key = Some(value("--ankiconnect-api-key")?),
            "-h" | "--help" => return Err(USAGE.to_string()),
            other => return Err(format!("unknown argument: {other}\n{USAGE}")),
        }
    }

    if !ankiconnect && (ac_bind.is_some() || ac_user.is_some() || ac_api_key.is_some()) {
        return Err("--ankiconnect-* options require --ankiconnect".to_string());
    }

    Ok(Args {
        bind: bind.ok_or_else(|| format!("--bind is required\n{USAGE}"))?,
        data_dir: data_dir.ok_or_else(|| format!("--data-dir is required\n{USAGE}"))?,
        ankiconnect: ankiconnect.then(|| AnkiConnectArgs {
            bind: ac_bind.unwrap_or_else(|| AnkiConnectServerConfig::default().bind_addr),
            user: ac_user.unwrap_or_else(|| "default".to_string()),
            api_key: ac_api_key,
        }),
    })
}

fn parse_addr(raw: &str) -> Result<SocketAddr, String> {
    raw.parse()
        .map_err(|err| format!("invalid socket address {raw:?}: {err}"))
}

/// Per-user storage root. Usernames become directory names, so reject anything that
/// could escape `data_dir` or collide on case-insensitive filesystems.
fn user_dir(data_dir: &Path, user: &str) -> Result<PathBuf, String> {
    let valid = !user.is_empty()
        && user
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !valid {
        return Err(format!(
            "invalid user name {user:?}: use lowercase ASCII letters, digits, '_' or '-'"
        ));
    }
    Ok(data_dir.join("users").join(user))
}

fn spawn_ankiconnect_worker(
    data_dir: &Path,
    args: &AnkiConnectArgs,
) -> Result<AnkiConnectWorkerHandle, String> {
    let dir = user_dir(data_dir, &args.user)?;
    let media_dir = dir.join("collection.media");
    std::fs::create_dir_all(&media_dir)
        .map_err(|err| format!("create {}: {err}", media_dir.display()))?;

    let clock = SystemClock;
    let anki_db = dir.join("collection.anki2");
    let is_new = !anki_db
        .try_exists()
        .map_err(|err| format!("stat {}: {err}", anki_db.display()))?;
    let mut col = Collection::open_files(&anki_db, &dir.join("mata_state.db"), &clock)
        .map_err(|err| format!("open collection for {:?}: {err}", args.user))?;
    if is_new {
        col.add_stock_notetypes(&clock)
            .map_err(|err| format!("add stock notetypes for {:?}: {err}", args.user))?;
    }
    let media = FsMediaStore::open_dir(&media_dir)
        .map_err(|err| format!("open media dir {}: {err}", media_dir.display()))?;
    // Only seeds GUID/ID entropy; reproducibility is a non-goal for the live server.
    let seed = clock.now_epoch_ms().cast_unsigned() ^ u64::from(std::process::id()).rotate_left(32);

    let config = AnkiConnectConfig {
        api_key: args.api_key.clone(),
        ..AnkiConnectConfig::default()
    };
    Ok(AnkiConnectWorkerHandle::spawn(
        col,
        media,
        clock,
        DeterministicRng::from_seed(seed),
        HttpMediaSourceFetcher::new(),
        config,
        None,
        None,
    ))
}

/// Sync v11 / Media Sync routes are not implemented yet (M4); answer explicitly rather
/// than letting clients hang or misinterpret a 404.
fn sync_router() -> Router {
    Router::new().fallback(|| async {
        (
            StatusCode::NOT_IMPLEMENTED,
            "mata-server: Anki Sync v11 is not implemented yet",
        )
    })
}

async fn run(args: Args) -> Result<(), String> {
    std::fs::create_dir_all(&args.data_dir)
        .map_err(|err| format!("create {}: {err}", args.data_dir.display()))?;

    let sync_listener = TcpListener::bind(args.bind)
        .await
        .map_err(|err| format!("bind sync {}: {err}", args.bind))?;
    let sync = tokio::spawn(async move { axum::serve(sync_listener, sync_router()).await });

    let ankiconnect = match &args.ankiconnect {
        Some(ac) => {
            let backend = Arc::new(spawn_ankiconnect_worker(&args.data_dir, ac)?);
            let server_config = AnkiConnectServerConfig {
                bind_addr: ac.bind,
                ..AnkiConnectServerConfig::default()
            };
            let listener = TcpListener::bind(ac.bind)
                .await
                .map_err(|err| format!("bind ankiconnect {}: {err}", ac.bind))?;
            println!("ankiconnect listening on {}", ac.bind);
            Some(tokio::spawn(async move {
                mata_ankiconnect::serve(listener, backend, &server_config).await
            }))
        }
        None => None,
    };
    println!("sync listening on {}", args.bind);

    let result = match ankiconnect {
        Some(ac) => tokio::select! {
            r = sync => r,
            r = ac => r,
        },
        None => sync.await,
    };
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(format!("server error: {err}")),
        Err(err) => Err(format!("server task failed: {err}")),
    }
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::from(2);
        }
    };
    println!(
        "mata-server v{} (Anki Sync v{}, AnkiConnect v{})",
        env!("CARGO_PKG_VERSION"),
        mata_sync::ANKI_SYNC_PROTOCOL_VERSION,
        mata_ankiconnect::ANKICONNECT_API_VERSION,
    );

    if let Err(msg) = SystemClock::read() {
        eprintln!("mata-server: {msg}");
        return ExitCode::FAILURE;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("mata-server: failed to build tokio runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("mata-server: {msg}");
            ExitCode::FAILURE
        }
    }
}
