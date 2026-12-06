//! A full upload and download of a large collection through a real server process,
//! measuring the server's peak memory: streaming full syncs must not hold the
//! collection in memory, so the peak grows by less than one copy of it.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use mata_core::{
    Collection, DeterministicClock, DeterministicRng, NewNote, TemplateSpec, export_sqlite_bytes,
};
use mata_sync::framing::{ORIGINAL_SIZE_HEADER_NAME, SYNC_HEADER_NAME};
use mata_sync::{
    SYNC_DB_BYTES_MAX, SyncClient, SyncRequest, SyncResponse, SyncTransport, TransportError,
};

type TestResult = Result<(), String>;

const BIN: &str = env!("CARGO_BIN_EXE_mata-server");
/// The size the budget is stated for: a large real-world collection.
const COLLECTION_BYTES_MIN: usize = 50 * 1024 * 1024;
/// Hex doubles each random byte, so a note's back field is twice this many characters.
const NOTE_RANDOM_BYTES: usize = 5_000;

struct Http {
    agent: ureq::Agent,
    base: String,
}

impl Http {
    fn new(addr: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();
        Self {
            agent,
            base: format!("http://{addr}/"),
        }
    }
}

impl SyncTransport for Http {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        let mut builder = self
            .agent
            .post(format!("{}{}", self.base, request.endpoint.path()));
        if let Some(header) = &request.header {
            builder = builder.header(SYNC_HEADER_NAME, header.to_json());
        }
        let mut response = builder
            .send(&request.body[..])
            .map_err(|e| TransportError::Disconnected(e.to_string()))?;
        let original_size = response
            .headers()
            .get(ORIGINAL_SIZE_HEADER_NAME)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse().ok());
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .with_config()
            .limit(SYNC_DB_BYTES_MAX as u64)
            .read_to_vec()
            .map_err(|e| TransportError::Disconnected(e.to_string()))?;
        Ok(SyncResponse {
            status,
            body,
            original_size,
            location: None,
        })
    }
}

struct Server {
    child: Child,
    addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn serve(data_dir: &Path) -> Result<Server, String> {
    let mut child = Command::new(BIN)
        .args(["--bind", "127.0.0.1:0", "--data-dir"])
        .arg(data_dir)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut lines = BufReader::new(stdout).lines();
    let addr = loop {
        let line = lines
            .next()
            .ok_or("server exited")?
            .map_err(|e| e.to_string())?;
        if let Some(addr) = line.strip_prefix("sync listening on ") {
            break addr.to_string();
        }
    };
    // Keep draining so the server never blocks on a full pipe.
    std::thread::spawn(move || for _ in lines {});
    Ok(Server { child, addr })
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

fn now_ms() -> Result<i64, String> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?;
    i64::try_from(elapsed.as_millis()).map_err(|e| e.to_string())
}

/// The process's peak resident memory in bytes, as the OS accounts it.
fn peak_bytes(pid: u32) -> Result<u64, String> {
    if cfg!(target_os = "linux") {
        let status =
            std::fs::read_to_string(format!("/proc/{pid}/status")).map_err(|e| e.to_string())?;
        let line = status
            .lines()
            .find_map(|l| l.strip_prefix("VmHWM:"))
            .ok_or("no VmHWM")?;
        return parse_size(line.trim().trim_end_matches("kB").trim(), 1 << 10);
    }
    if cfg!(target_os = "macos") {
        let out = Command::new("vmmap")
            .args(["-summary", &pid.to_string()])
            .output()
            .map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&out.stdout);
        let value = text
            .lines()
            .find_map(|l| l.strip_prefix("Physical footprint (peak):"))
            .ok_or_else(|| {
                format!(
                    "vmmap printed no peak footprint: {}",
                    String::from_utf8_lossy(&out.stderr)
                )
            })?
            .trim();
        let unit_at = value.len().checked_sub(1).ok_or("empty vmmap size")?;
        let (digits, unit) = value.split_at(unit_at);
        let scale = match unit {
            "K" => 1 << 10,
            "M" => 1 << 20,
            "G" => 1 << 30,
            _ => return Err(format!("unknown vmmap unit in {value:?}")),
        };
        return parse_size(digits, scale);
    }
    Err("peak memory is only measured on Linux and macOS".to_string())
}

fn parse_size(digits: &str, scale: u64) -> Result<u64, String> {
    let value: f64 = digits.parse().map_err(|e| format!("{digits:?}: {e}"))?;
    // Sizes are far below 2^53, where f64 holds integers exactly.
    Ok((value * scale as f64) as u64)
}

/// A collection of at least [COLLECTION_BYTES_MIN] bytes: one note added through the
/// API, then copied by SQL with random back fields so compression cannot shrink it away.
fn large_collection(clock: &DeterministicClock) -> Result<Collection, String> {
    let mut rng = DeterministicRng::from_seed(1);
    let mut col = Collection::open_in_memory(clock).map_err(|e| e.to_string())?;
    let template = TemplateSpec {
        name: "Card 1".into(),
        qfmt: "{{Front}}".into(),
        afmt: "{{Back}}".into(),
    };
    let notetype = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[template],
            clock,
        )
        .map_err(|e| e.to_string())?
        .id;
    let fields = vec!["seed".to_string(), "back".to_string()];
    let new = NewNote {
        deck_id: 1,
        notetype_id: notetype,
        fields: &fields,
        tags: &[],
        allow_duplicate: false,
    };
    col.add_note(&new, clock, &mut rng)
        .map_err(|e| e.to_string())?;
    let notes = i64::try_from(COLLECTION_BYTES_MIN.div_ceil(NOTE_RANDOM_BYTES * 2))
        .map_err(|e| e.to_string())?;
    let random_bytes = i64::try_from(NOTE_RANDOM_BYTES).map_err(|e| e.to_string())?;
    let conn = col.anki_connection();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
         INSERT INTO notes (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data)
         SELECT b.id + i, b.guid || i, b.mid, b.mod, b.usn, b.tags,
                'w' || i || char(31) || hex(randomblob(?2)), 'w' || i, b.csum, b.flags, b.data
         FROM notes b, n",
        (notes, random_bytes),
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO cards (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
         SELECT c.id + n.id - c.nid, n.id, c.did, c.ord, c.mod, c.usn, c.type, c.queue, c.due, c.ivl, c.factor,
                c.reps, c.lapses, c.left, c.odue, c.odid, c.flags, c.data
         FROM cards c, notes n WHERE n.id <> c.nid",
        [],
    )
    .map_err(|e| e.to_string())?;
    Ok(col)
}

#[test]
fn full_sync_of_a_large_collection_stays_within_a_bounded_server_peak() -> TestResult {
    let dir = temp_dir("full-sync-memory")?;
    add_user(&dir, "alice", "pw")?;
    let server = serve(&dir)?;
    let clock = DeterministicClock::new(now_ms()?);
    let mut col = large_collection(&clock)?;
    let collection_bytes =
        u64::try_from(export_sqlite_bytes(&col).map_err(|e| e.to_string())?.len())
            .map_err(|e| e.to_string())?;
    assert!(
        collection_bytes >= COLLECTION_BYTES_MIN as u64,
        "only {collection_bytes} bytes"
    );
    let notes: i64 = col
        .anki_connection()
        .query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;

    let device = SyncClient::login(&mut Http::new(&server.addr), "alice", "pw", "test")
        .map_err(|e| e.to_string())?;
    // A meta opens the user's collection, so the baseline includes it.
    device
        .meta(&mut Http::new(&server.addr))
        .map_err(|e| e.to_string())?;
    let baseline = peak_bytes(server.child.id())?;
    device
        .full_upload(&mut Http::new(&server.addr), &mut col, &clock)
        .map_err(|e| e.to_string())?;
    drop(col);
    let after_upload = peak_bytes(server.child.id())?;
    let mut fresh = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    device
        .full_download(&mut Http::new(&server.addr), &mut fresh)
        .map_err(|e| e.to_string())?;
    let after_download = peak_bytes(server.child.id())?;

    let downloaded: i64 = fresh
        .anki_connection()
        .query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0))
        .map_err(|e| e.to_string())?;
    assert_eq!(downloaded, notes);
    let mib = |b: u64| b as f64 / f64::from(1 << 20);
    println!(
        "collection {:.1} MiB; server peak: baseline {:.1} MiB, after upload {:.1} MiB, after download {:.1} MiB",
        mib(collection_bytes),
        mib(baseline),
        mib(after_upload),
        mib(after_download)
    );
    let growth = after_download.saturating_sub(baseline);
    assert!(
        growth < collection_bytes,
        "server peak grew by {:.1} MiB for a {:.1} MiB collection: a full sync held a whole copy",
        mib(growth),
        mib(collection_bytes)
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
