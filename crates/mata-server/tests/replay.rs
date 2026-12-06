//! Replay checks through a real server process: a Mata device syncs its answers and the
//! counts it recorded after them, and the server's replay of the same answers agrees.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mata_ffi::{
    CollectionSyncOutcome, FullSyncDirection, MataCollection, NewNoteInput, Rating, StudyDaysSync,
    StudyScope, SyncSettings,
};

type TestResult = Result<(), String>;

const BIN: &str = env!("CARGO_BIN_EXE_mata-server");
/// How long the server may take to replay a few answers on a loaded CI machine.
const REPLAY_WAIT: Duration = Duration::from_secs(120);

struct Server {
    child: Child,
    sync: String,
    metrics: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn serve(data_dir: &Path) -> Result<Server, String> {
    let mut child = Command::new(BIN)
        .args([
            "--bind",
            "127.0.0.1:0",
            "--metrics-bind",
            "127.0.0.1:0",
            "--data-dir",
        ])
        .arg(data_dir)
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let (mut sync, mut metrics) = (None, None);
    while sync.is_none() || metrics.is_none() {
        let line = lines
            .next()
            .ok_or("server exited")?
            .map_err(|e| e.to_string())?;
        if let Some(addr) = line.strip_prefix("sync listening on ") {
            sync = Some(addr.to_string());
        } else if let Some(addr) = line.strip_prefix("metrics listening on ") {
            metrics = Some(addr.to_string());
        }
    }
    std::thread::spawn(move || for _ in lines {});
    Ok(Server {
        child,
        sync: sync.ok_or("no sync address")?,
        metrics: metrics.ok_or("no metrics address")?,
    })
}

fn add_user(data_dir: &Path, name: &str, password: &str) -> TestResult {
    let mut child = Command::new(BIN)
        .args(["user", "add", name, "--data-dir"])
        .arg(data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        writeln!(stdin, "{password}").map_err(|e| e.to_string())?;
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "user add: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

fn temp_dir(name: &str) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join(format!("mata-server-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// The sum of every `mata_replay_checks_total` sample carrying all of `labels`.
fn replay_checks(server: &Server, labels: &[(&str, &str)]) -> Result<f64, String> {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent();
    let scrape = agent
        .get(format!("http://{}/metrics", server.metrics))
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let mut total = 0.0;
    for line in scrape.lines() {
        let Some(rest) = line.strip_prefix("mata_replay_checks_total{") else {
            continue;
        };
        let Some((series, value)) = rest.split_once("} ") else {
            continue;
        };
        if labels
            .iter()
            .all(|(k, v)| series.contains(&format!("{k}=\"{v}\"")))
        {
            total += value.trim().parse::<f64>().map_err(|e| e.to_string())?;
        }
    }
    Ok(total)
}

fn wait_for_checks(server: &Server, labels: &[(&str, &str)], at_least: f64) -> TestResult {
    let started = Instant::now();
    loop {
        let seen = replay_checks(server, labels)?;
        if seen >= at_least {
            return Ok(());
        }
        if started.elapsed() > REPLAY_WAIT {
            return Err(format!(
                "{seen} replay checks with {labels:?} after {REPLAY_WAIT:?}, wanted {at_least}"
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

async fn study(col: &MataCollection, ratings: &[Rating]) -> TestResult {
    let session = col
        .study_session(StudyScope::Collection)
        .await
        .map_err(|e| e.to_string())?;
    for rating in ratings {
        let next = session
            .next_card()
            .await
            .map_err(|e| e.to_string())?
            .ok_or("ran out of cards")?;
        session
            .answer(next.card.id, *rating, 3_000)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn sync(col: &MataCollection, settings: &SyncSettings) -> TestResult {
    let report = col
        .sync(settings.clone(), None, None, None)
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        matches!(
            report.collection,
            CollectionSyncOutcome::Synced { .. } | CollectionSyncOutcome::NoChanges
        ),
        "{:?}",
        report.collection
    );
    assert_eq!(report.study_days, StudyDaysSync::Exchanged);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_replays_a_devices_answers_to_the_same_counts() -> TestResult {
    let data_dir = temp_dir("replay-data")?;
    let device_dir = temp_dir("replay-device")?;
    add_user(&data_dir, "learner", "secret")?;
    let server = serve(&data_dir)?;
    let endpoint = format!("http://{}/", server.sync);

    let col: Arc<MataCollection> = MataCollection::open(device_dir.to_string_lossy().into_owned())
        .map_err(|e| e.to_string())?;
    let basic = col
        .notetypes()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|nt| nt.name == "Basic")
        .ok_or("no Basic notetype")?
        .id;
    for i in 0..8 {
        col.add_note(NewNoteInput {
            deck_id: 1,
            notetype_id: basic,
            fields: vec![format!("front {i}"), "back".to_string()],
            tags: vec![],
            allow_duplicate: false,
        })
        .await
        .map_err(|e| e.to_string())?;
    }
    let host_key = mata_ffi::sync_login(
        endpoint.clone(),
        "learner".to_string(),
        "secret".to_string(),
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    let settings = SyncSettings {
        endpoint,
        host_key,
        sync_media: false,
    };
    let first = col
        .sync(settings.clone(), None, None, None)
        .await
        .map_err(|e| e.to_string())?;
    if matches!(
        first.collection,
        CollectionSyncOutcome::FullSyncRequired { .. }
    ) {
        col.full_sync(
            settings.clone(),
            FullSyncDirection::Upload,
            None,
            None,
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
    }
    // Study days are exchanged from here on, so the device records checkpoints.
    sync(&col, &settings).await?;

    // The server's copy starts from the collection as it is when the first checkpoints
    // arrive, so those come too late to compare.
    study(&col, &[Rating::Good, Rating::Again, Rating::Good]).await?;
    sync(&col, &settings).await?;
    wait_for_checks(&server, &[("reason", "late")], 3.0)?;

    study(
        &col,
        &[Rating::Again, Rating::Easy, Rating::Hard, Rating::Good],
    )
    .await?;
    sync(&col, &settings).await?;
    wait_for_checks(&server, &[("user", "learner")], 7.0)?;
    let comparable = replay_checks(&server, &[("result", "match")])?
        + replay_checks(&server, &[("result", "within_tolerance")])?;
    assert_eq!(comparable, 4.0, "every answer after the seed compares");
    assert_eq!(replay_checks(&server, &[("result", "mismatch")])?, 0.0);

    drop(server);
    let _ = std::fs::remove_dir_all(&data_dir);
    let _ = std::fs::remove_dir_all(&device_dir);
    Ok(())
}
