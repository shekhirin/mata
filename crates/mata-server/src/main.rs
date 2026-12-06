use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use axum::middleware;
use mata_ankiconnect::AnkiConnectServerConfig;
use mata_sync::SYNC_DB_BYTES_MAX;
use mata_sync::auth::normalize_username;
use mata_sync::backup::ShrinkLimit;
use tokio::net::TcpListener;

use mata_server::accounts::Accounts;
use mata_server::admin;
use mata_server::backup::{self, Backups, Policy, Retention};
use mata_server::http::{self, AppState};
use mata_server::platform::SystemClock;
use mata_server::telemetry::{self, Listener, LogFormat};
use mata_server::users::{AnkiConnectUser, Seeds, Users};

struct Args {
    bind: SocketAddr,
    data_dir: PathBuf,
    ankiconnect: Option<AnkiConnectArgs>,
    backup: Policy,
    upload_bytes_max: usize,
    metrics_bind: Option<SocketAddr>,
    log_format: LogFormat,
}

/// Backup defaults: daily, a tenth of the notes or cards before a backup waits for
/// approval, Anki's own local backup retention, and long enough for one exchange to
/// carry a full collection over a slow uplink.
const BACKUP_INTERVAL_SECS: u64 = 86_400;
const BACKUP_MAX_SHRINK_PER_MILLE: u16 = 100;
const BACKUP_REQUEST_TIMEOUT_SECS: u64 = 900;

struct AnkiConnectArgs {
    bind: SocketAddr,
    user: String,
    api_key: Option<String>,
}

const USAGE: &str = "usage:
  mata-server --bind ADDR --data-dir DIR \
[--ankiconnect [--ankiconnect-bind ADDR] [--ankiconnect-user NAME] [--ankiconnect-api-key KEY]] \
[--backup-interval SECS] [--backup-max-shrink PERCENT] [--backup-keep-daily N] \
[--backup-keep-weekly N] [--backup-keep-monthly N] [--backup-request-timeout SECS] \
[--upload-bytes-max BYTES] [--metrics-bind ADDR] [--log-format text|json]
  mata-server user add NAME --data-dir DIR      password read from stdin
  mata-server user passwd NAME --data-dir DIR   password read from stdin; logs out devices
  mata-server user remove NAME --data-dir DIR   keeps the user's collection on disk
  mata-server user list --data-dir DIR
  mata-server backup set NAME --data-dir DIR [--endpoint URL]
                                                AnkiWeb username and password read from stdin
  mata-server backup status NAME --data-dir DIR
  mata-server backup resolve NAME SNAPSHOT_ID upload|keep --data-dir DIR
  mata-server backup restore NAME SNAPSHOT --data-dir DIR
                                                SNAPSHOT: a file under users/NAME/backups or its id;
                                                needs the server stopped
  mata-server backup remove NAME --data-dir DIR keeps local snapshots

  Sync accounts exist only once created with `user add`; /sync/hostKey never
  registers anyone. Account changes apply to a running server on its next
  request. The --ankiconnect-user owns a local collection and needs no sync
  account (AnkiConnect `sync` reports an error until it has one).

  Backups copy a user's collection and media one way to their backup account
  (AnkiWeb unless --endpoint) every --backup-interval (default a day), and keep
  dated local snapshots under users/NAME/backups. A snapshot that empties the
  collection, loses reviews, or drops more than --backup-max-shrink percent
  (default 10) of its notes or cards waits for approval in the Mata apps or
  `backup resolve`. Media is never deleted from the backup. `backup restore` puts
  back a local snapshot (collection and Mata layer; media stays as it is), keeping
  the current collection under users/NAME/backup first, and makes every device full sync.

  A full upload may carry a collection of fewer than --upload-bytes-max bytes
  (default: Anki's own limit, which Anki clients also apply to downloads).

  Logs go to stderr as text or, with --log-format json, one JSON object per
  line; RUST_LOG filters them (default info). --metrics-bind serves Prometheus
  metrics at GET /metrics on its own listener, kept off the public sync port.
  Traces are exported over OTLP/HTTP when OTEL_EXPORTER_OTLP_ENDPOINT (or
  OTEL_EXPORTER_OTLP_TRACES_ENDPOINT) is set.";

fn parse_args(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut bind = None;
    let mut data_dir = None;
    let mut ankiconnect = false;
    let mut ac_bind = None;
    let mut ac_user = None;
    let mut ac_api_key = None;
    let mut interval = Duration::from_secs(BACKUP_INTERVAL_SECS);
    let mut shrink = BACKUP_MAX_SHRINK_PER_MILLE;
    let mut retention = Retention::ANKI;
    let mut request_timeout = Duration::from_secs(BACKUP_REQUEST_TIMEOUT_SECS);
    let mut upload_bytes_max = SYNC_DB_BYTES_MAX;
    let mut metrics_bind = None;
    let mut log_format = LogFormat::Text;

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
            "--backup-interval" => {
                interval = parse_secs("--backup-interval", &value("--backup-interval")?)?
            }
            "--backup-max-shrink" => shrink = parse_percent(&value("--backup-max-shrink")?)?,
            "--backup-keep-daily" => {
                retention.daily =
                    parse_count("--backup-keep-daily", &value("--backup-keep-daily")?)?
            }
            "--backup-keep-weekly" => {
                retention.weekly =
                    parse_count("--backup-keep-weekly", &value("--backup-keep-weekly")?)?
            }
            "--backup-keep-monthly" => {
                retention.monthly =
                    parse_count("--backup-keep-monthly", &value("--backup-keep-monthly")?)?
            }
            "--backup-request-timeout" => {
                request_timeout = parse_secs(
                    "--backup-request-timeout",
                    &value("--backup-request-timeout")?,
                )?;
            }
            "--upload-bytes-max" => {
                upload_bytes_max = match value("--upload-bytes-max")?.parse::<usize>() {
                    Ok(0) | Err(_) => {
                        return Err(
                            "--upload-bytes-max takes a positive number of bytes".to_string()
                        );
                    }
                    Ok(bytes) => bytes,
                };
            }
            "--metrics-bind" => metrics_bind = Some(parse_addr(&value("--metrics-bind")?)?),
            "--log-format" => log_format = LogFormat::parse(&value("--log-format")?)?,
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
        backup: Policy {
            interval,
            shrink: ShrinkLimit::from_per_mille(shrink)
                .map_err(|err| format!("--backup-max-shrink: {err}"))?,
            retention,
            request_timeout,
        },
        upload_bytes_max,
        metrics_bind,
        log_format,
    })
}

fn parse_secs(flag: &str, raw: &str) -> Result<Duration, String> {
    match raw.parse::<u64>() {
        Ok(0) | Err(_) => Err(format!(
            "{flag} takes a positive number of seconds, not {raw:?}"
        )),
        Ok(secs) => Ok(Duration::from_secs(secs)),
    }
}

fn parse_count(flag: &str, raw: &str) -> Result<usize, String> {
    raw.parse()
        .map_err(|_| format!("{flag} takes a count, not {raw:?}"))
}

/// `10`, `10%` or `2.5%`, in thousandths: the guard's precision.
fn parse_percent(raw: &str) -> Result<u16, String> {
    let bad = || format!("--backup-max-shrink takes a percentage like 10 or 2.5%, not {raw:?}");
    let digits = raw.strip_suffix('%').unwrap_or(raw);
    let (whole, tenth) = digits.split_once('.').unwrap_or((digits, "0"));
    if tenth.len() != 1 {
        return Err(bad());
    }
    let whole: u16 = whole.parse().map_err(|_| bad())?;
    let tenth: u16 = tenth.parse().map_err(|_| bad())?;
    whole
        .checked_mul(10)
        .and_then(|w| w.checked_add(tenth))
        .ok_or_else(bad)
}

fn parse_addr(raw: &str) -> Result<SocketAddr, String> {
    raw.parse()
        .map_err(|err| format!("invalid socket address {raw:?}: {err}"))
}

async fn run(args: Args) -> Result<(), String> {
    // Installed before anything records, so no early sample is lost.
    let metrics_handle = match args.metrics_bind {
        Some(_) => Some(telemetry::install_metrics(args.backup.request_timeout)?),
        None => None,
    };
    std::fs::create_dir_all(args.data_dir.join("users"))
        .map_err(|err| format!("create {}: {err}", args.data_dir.display()))?;
    // Held until the process exits: `backup restore` refuses while it is.
    let _server_lock = backup::lock_server(&args.data_dir)?;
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
    let users = Arc::new(
        Users::new(
            args.data_dir.clone(),
            Arc::clone(&accounts),
            ankiconnect_user,
            Arc::new(SystemClock),
            Seeds::Os,
        )
        .with_replay_checks(),
    );

    let sync_listener = TcpListener::bind(args.bind)
        .await
        .map_err(|err| format!("bind sync {}: {err}", args.bind))?;
    let backups = Backups::spawn(args.data_dir.clone(), Arc::clone(&users), args.backup);
    let app = http::router(AppState {
        accounts,
        users: Arc::clone(&users),
        backups,
        upload_bytes_max: args.upload_bytes_max,
    });
    // The bound address, not `--bind`: with port 0 (tests, oracles) only this says where.
    let sync_addr = sync_listener
        .local_addr()
        .map_err(|err| format!("sync listener address: {err}"))?;
    let sync = tokio::spawn(async move { axum::serve(sync_listener, app).await });
    println!("sync listening on {sync_addr}");

    let metrics = match (args.metrics_bind, metrics_handle) {
        (Some(bind), Some(handle)) => {
            let listener = TcpListener::bind(bind)
                .await
                .map_err(|err| format!("bind metrics {bind}: {err}"))?;
            let addr = listener
                .local_addr()
                .map_err(|err| format!("metrics listener address: {err}"))?;
            println!("metrics listening on {addr}");
            let app = telemetry::metrics_router(handle);
            Some(tokio::spawn(
                async move { axum::serve(listener, app).await },
            ))
        }
        _ => None,
    };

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
            let app = mata_ankiconnect::router(backend, &server_config).layer(
                middleware::from_fn_with_state(Listener::AnkiConnect, telemetry::track),
            );
            Some(tokio::spawn(
                async move { axum::serve(listener, app).await },
            ))
        }
        _ => None,
    };

    // Whichever listener stops first ends the server; an unconfigured one never does.
    let pending = || tokio::spawn(std::future::pending::<std::io::Result<()>>());
    let ankiconnect = ankiconnect.unwrap_or_else(pending);
    let metrics = metrics.unwrap_or_else(pending);
    let result = tokio::select! {
        r = sync => r,
        r = ankiconnect => r,
        r = metrics => r,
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
    if argv.peek().map(String::as_str) == Some("backup") {
        argv.next();
        return match backup::admin(argv, Duration::from_secs(BACKUP_REQUEST_TIMEOUT_SECS)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(backup::AdminError::Usage(msg)) => {
                eprintln!("{msg}\n{USAGE}");
                ExitCode::from(2)
            }
            Err(backup::AdminError::Failed(msg)) => {
                eprintln!("mata-server backup: {msg}");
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

    // Held until exit: dropping it flushes spans still in the export batch.
    let _tracing = match telemetry::init_tracing(args.log_format) {
        Ok(tracing) => tracing,
        Err(msg) => {
            eprintln!("mata-server: {msg}");
            return ExitCode::FAILURE;
        }
    };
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
