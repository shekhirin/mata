mod accounts;
mod admin;
mod http;
mod platform;
mod users;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use mata_ankiconnect::AnkiConnectServerConfig;
use mata_sync::auth::normalize_username;
use tokio::net::TcpListener;

use crate::accounts::Accounts;
use crate::http::AppState;
use crate::platform::SystemClock;
use crate::users::{AnkiConnectUser, Users};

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

const USAGE: &str = "usage:
  mata-server --bind ADDR --data-dir DIR \
[--ankiconnect [--ankiconnect-bind ADDR] [--ankiconnect-user NAME] [--ankiconnect-api-key KEY]]
  mata-server user add NAME --data-dir DIR      password read from stdin
  mata-server user passwd NAME --data-dir DIR   password read from stdin; logs out devices
  mata-server user remove NAME --data-dir DIR   keeps the user's collection on disk
  mata-server user list --data-dir DIR

  Sync accounts exist only once created with `user add`; /sync/hostKey never
  registers anyone. Account changes apply to a running server on its next
  request. The --ankiconnect-user owns a local collection and needs no sync
  account (AnkiConnect `sync` reports an error until it has one).";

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

async fn run(args: Args) -> Result<(), String> {
    std::fs::create_dir_all(args.data_dir.join("users"))
        .map_err(|err| format!("create {}: {err}", args.data_dir.display()))?;
    let accounts = Arc::new(Accounts::load(&args.data_dir)?);
    let ankiconnect_user = match &args.ankiconnect {
        Some(ac) => Some(AnkiConnectUser {
            username: normalize_username(&ac.user)
                .map_err(|err| format!("--ankiconnect-user: {err}"))?,
            api_key: ac.api_key.clone(),
        }),
        None => None,
    };
    let ankiconnect_username = ankiconnect_user.as_ref().map(|u| u.username.clone());
    let users = Arc::new(Users::new(
        args.data_dir.clone(),
        Arc::clone(&accounts),
        ankiconnect_user,
    ));

    let sync_listener = TcpListener::bind(args.bind)
        .await
        .map_err(|err| format!("bind sync {}: {err}", args.bind))?;
    let app = http::router(AppState {
        accounts,
        users: Arc::clone(&users),
    });
    // The bound address, not `--bind`: with port 0 (tests, oracles) only this says where.
    let sync_addr = sync_listener
        .local_addr()
        .map_err(|err| format!("sync listener address: {err}"))?;
    let sync = tokio::spawn(async move { axum::serve(sync_listener, app).await });
    println!("sync listening on {sync_addr}");

    let ankiconnect = match (&args.ankiconnect, ankiconnect_username) {
        (Some(ac), Some(username)) => {
            // Spawn eagerly so a broken collection is reported at startup.
            let backend = Arc::new(users.get(&username));
            let server_config = AnkiConnectServerConfig {
                bind_addr: ac.bind,
                ..AnkiConnectServerConfig::default()
            };
            let listener = TcpListener::bind(ac.bind)
                .await
                .map_err(|err| format!("bind ankiconnect {}: {err}", ac.bind))?;
            let ac_addr = listener
                .local_addr()
                .map_err(|err| format!("ankiconnect listener address: {err}"))?;
            println!("ankiconnect listening on {ac_addr} (user {username})");
            Some(tokio::spawn(async move {
                mata_ankiconnect::serve(listener, backend, &server_config).await
            }))
        }
        _ => None,
    };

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
    let mut argv = std::env::args().skip(1).peekable();
    if argv.peek().map(String::as_str) == Some("user") {
        argv.next();
        return match admin::run(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(admin::AdminError::Usage(msg)) => {
                eprintln!("{msg}\n{USAGE}");
                ExitCode::from(2)
            }
            Err(admin::AdminError::Failed(msg)) => {
                eprintln!("mata-server user: {msg}");
                ExitCode::FAILURE
            }
        };
    }
    let args = match parse_args(argv) {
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
