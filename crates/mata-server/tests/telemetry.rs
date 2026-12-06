//! Telemetry through a real server process: requests on both listeners show up as
//! Prometheus series on the metrics listener, and JSON logs are one object per line.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;

type TestResult = Result<(), String>;

const BIN: &str = env!("CARGO_BIN_EXE_mata-server");
/// The trace id of the W3C example traceparent.
const CLIENT_TRACE: &str = "0af7651916cd43dd8448eb211c80319c";

struct Server {
    child: Child,
    sync: String,
    ankiconnect: String,
    metrics: String,
    stderr: mpsc::Receiver<String>,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn serve(data_dir: &PathBuf) -> Result<Server, String> {
    let mut child = Command::new(BIN)
        .args([
            "--bind",
            "127.0.0.1:0",
            "--ankiconnect",
            "--ankiconnect-bind",
            "127.0.0.1:0",
            "--metrics-bind",
            "127.0.0.1:0",
            "--log-format",
            "json",
            "--data-dir",
        ])
        .arg(data_dir)
        .env("RUST_LOG", "debug")
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut all = String::new();
        let _ = stderr.read_to_string(&mut all);
        let _ = tx.send(all);
    });
    let mut lines = BufReader::new(stdout).lines();
    let (mut sync, mut ankiconnect, mut metrics) = (None, None, None);
    while sync.is_none() || ankiconnect.is_none() || metrics.is_none() {
        let line = lines
            .next()
            .ok_or("server exited")?
            .map_err(|e| e.to_string())?;
        if let Some(addr) = line.strip_prefix("sync listening on ") {
            sync = Some(addr.to_string());
        } else if let Some(addr) = line.strip_prefix("metrics listening on ") {
            metrics = Some(addr.to_string());
        } else if let Some(rest) = line.strip_prefix("ankiconnect listening on ") {
            ankiconnect = rest.split_whitespace().next().map(str::to_string);
        }
    }
    std::thread::spawn(move || for _ in lines {});
    Ok(Server {
        child,
        sync: sync.ok_or("no sync address")?,
        ankiconnect: ankiconnect.ok_or("no ankiconnect address")?,
        metrics: metrics.ok_or("no metrics address")?,
        stderr: rx,
    })
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// A sample line of `name` carrying every one of `labels`, in whatever order.
fn has_series(scrape: &str, name: &str, labels: &[(&str, &str)]) -> bool {
    scrape.lines().any(|line| {
        line.strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('{'))
            .is_some_and(|rest| {
                labels
                    .iter()
                    .all(|(k, v)| rest.contains(&format!("{k}=\"{v}\"")))
            })
    })
}

#[test]
fn requests_become_metrics_and_json_logs() -> TestResult {
    let dir = std::env::temp_dir().join(format!("mata-server-telemetry-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut server = serve(&dir)?;
    let agent = agent();

    let health = agent
        .get(format!("http://{}/health", server.sync))
        .call()
        .map_err(|e| e.to_string())?;
    assert_eq!(health.status().as_u16(), 200);
    // What a Mata app sends with every request of one sync.
    let joined = agent
        .get(format!("http://{}/health", server.sync))
        .header(
            "traceparent",
            format!("00-{CLIENT_TRACE}-b7ad6b7169203331-01"),
        )
        .call()
        .map_err(|e| e.to_string())?;
    assert_eq!(joined.status().as_u16(), 200);
    let made_up = agent
        .get(format!("http://{}/no/such/path", server.sync))
        .call()
        .map_err(|e| e.to_string())?;
    assert_eq!(made_up.status().as_u16(), 404);
    let mut version = agent
        .post(format!("http://{}/", server.ankiconnect))
        .send(r#"{"action":"version","version":6}"#)
        .map_err(|e| e.to_string())?;
    let body = version
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    assert!(body.contains("\"result\""), "AnkiConnect answered {body}");

    let scrape = agent
        .get(format!("http://{}/metrics", server.metrics))
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .read_to_string()
        .map_err(|e| e.to_string())?;
    let expect = |name: &str, labels: &[(&str, &str)]| {
        if has_series(&scrape, name, labels) {
            Ok(())
        } else {
            Err(format!("no {name} {labels:?} in:\n{scrape}"))
        }
    };
    expect(
        "mata_http_requests_total",
        &[("listener", "sync"), ("route", "health"), ("status", "200")],
    )?;
    // A made-up path lands in one bounded series rather than its own.
    expect(
        "mata_http_requests_total",
        &[("listener", "sync"), ("route", "other"), ("status", "404")],
    )?;
    expect(
        "mata_http_requests_total",
        &[
            ("listener", "ankiconnect"),
            ("method", "POST"),
            ("status", "200"),
        ],
    )?;
    expect(
        "mata_ankiconnect_requests_total",
        &[("action", "version"), ("outcome", "ok")],
    )?;
    expect("mata_build_info", &[("version", env!("CARGO_PKG_VERSION"))])?;
    assert!(
        !scrape.contains("no/such/path"),
        "a request path leaked into a label"
    );

    let _ = server.child.kill();
    let _ = server.child.wait();
    let logs = server.stderr.recv().map_err(|e| e.to_string())?;
    let mut lines = 0;
    let mut joined_lines = 0;
    for line in logs.lines() {
        let value: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("not JSON: {line:?}: {e}"))?;
        for key in ["time", "level", "target"] {
            if value.get(key).is_none() {
                return Err(format!("log line without {key}: {line}"));
            }
        }
        if value.get("trace_id").and_then(|v| v.as_str()) == Some(CLIENT_TRACE) {
            joined_lines += 1;
        }
        lines += 1;
    }
    assert!(lines > 0, "debug logging wrote nothing");
    // Exactly the one request that carried it: a client's trace never leaks into others.
    assert_eq!(
        joined_lines, 1,
        "the request with a traceparent joined the client's trace:\n{logs}"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
