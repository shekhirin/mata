//! Backups end to end: two real servers, one standing in for AnkiWeb, a device syncing
//! with the other over HTTP, and decisions taken through `/mata/v1/backup-*`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use mata_core::{
    Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore, NewNote,
    TemplateSpec,
};
use mata_sync::backup::{BackupStatus, BackupStatusOutcome, Resolution, StatusPhase};
use mata_sync::client::ClientMediaState;
use mata_sync::framing::{ORIGINAL_SIZE_HEADER_NAME, SYNC_HEADER_NAME};
use mata_sync::{
    SYNC_DB_BYTES_MAX, SyncClient, SyncRequest, SyncResponse, SyncTransport, TransportError,
};

const BIN: &str = env!("CARGO_BIN_EXE_mata-server");
/// How long a backup may take to show up: several 1-second intervals on a slow CI box.
const SETTLE: Duration = Duration::from_secs(60);

struct Http {
    agent: ureq::Agent,
    base: String,
}

impl Http {
    fn new(addr: &str) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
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

fn serve(data_dir: &Path, extra: &[&str]) -> Server {
    let mut child = Command::new(BIN)
        .args(["--bind", "127.0.0.1:0", "--data-dir"])
        .arg(data_dir)
        .args(extra)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn: {e}"));
    let stdout = child.stdout.take().unwrap_or_else(|| panic!("no stdout"));
    let mut lines = BufReader::new(stdout).lines();
    let addr = loop {
        let line = lines
            .next()
            .unwrap_or_else(|| panic!("server exited"))
            .unwrap_or_else(|e| panic!("{e}"));
        if let Some(addr) = line.strip_prefix("sync listening on ") {
            break addr.to_string();
        }
    };
    // Keep draining so the server never blocks on a full pipe.
    std::thread::spawn(move || for _ in lines {});
    Server { child, addr }
}

fn admin(args: &[&str], data_dir: &Path, stdin: &str) {
    let out = try_admin(args, data_dir, stdin);
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn try_admin(args: &[&str], data_dir: &Path, stdin: &str) -> std::process::Output {
    let mut child = Command::new(BIN)
        .args(args)
        .arg("--data-dir")
        .arg(data_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn: {e}"));
    child
        .stdin
        .take()
        .map(|mut s| s.write_all(stdin.as_bytes()));
    child.wait_with_output().unwrap_or_else(|e| panic!("{e}"))
}

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("mata-server-backup-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("{e}"));
    dir
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn status(client: &SyncClient, server: &Server) -> BackupStatus {
    match client.backup_status(&mut Http::new(&server.addr)) {
        Ok(BackupStatusOutcome::Status(status)) => *status,
        other => panic!("backup status: {other:?}"),
    }
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + SETTLE;
    while !done() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Notes in the collection the stand-in AnkiWeb holds.
fn held_notes(backup: &Server) -> i64 {
    let mut http = Http::new(&backup.addr);
    let client =
        SyncClient::login(&mut http, "me", "webpw", "test").unwrap_or_else(|e| panic!("{e}"));
    let clock = DeterministicClock::new(now_ms());
    let mut col = Collection::open_in_memory(&clock).unwrap_or_else(|e| panic!("{e}"));
    client
        .full_download(&mut http, &mut col)
        .unwrap_or_else(|e| panic!("{e}"));
    col.anki_connection()
        .query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0))
        .unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn backups_mirror_hold_shrinks_for_approval_and_follow_decisions() {
    let web_dir = temp_dir("web");
    let mata_dir = temp_dir("mata");
    admin(&["user", "add", "me"], &web_dir, "webpw\n");
    admin(&["user", "add", "alice"], &mata_dir, "pw\n");
    let web = serve(&web_dir, &[]);
    admin(
        &[
            "backup",
            "set",
            "alice",
            "--endpoint",
            &format!("http://{}", web.addr),
        ],
        &mata_dir,
        "me\nwebpw\n",
    );
    let mata = serve(&mata_dir, &["--backup-interval", "1"]);

    let mut clock = DeterministicClock::new(now_ms());
    let mut rng = DeterministicRng::from_seed(1);
    let mut col = Collection::open_in_memory(&clock).unwrap_or_else(|e| panic!("{e}"));
    let notetype = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".into(),
                qfmt: "{{Front}}".into(),
                afmt: "{{Back}}".into(),
            }],
            &clock,
        )
        .unwrap_or_else(|e| panic!("{e}"))
        .id;
    let mut notes = Vec::new();
    for i in 0..10 {
        clock.advance_ms(1);
        let fields = vec![format!("word {i}"), "back".to_string()];
        let new = NewNote {
            deck_id: 1,
            notetype_id: notetype,
            fields: &fields,
            tags: &[],
            allow_duplicate: false,
        };
        notes.push(
            col.add_note(&new, &clock, &mut rng)
                .unwrap_or_else(|e| panic!("{e}"))
                .0
                .id,
        );
    }
    let device = SyncClient::login(&mut Http::new(&mata.addr), "alice", "pw", "test")
        .unwrap_or_else(|e| panic!("{e}"));
    device
        .full_upload(&mut Http::new(&mata.addr), &mut col, &clock)
        .unwrap_or_else(|e| panic!("{e}"));
    let mut media = InMemoryMediaStore::new();
    media
        .put_media("word.mp3", b"audio")
        .unwrap_or_else(|e| panic!("{e}"));
    device
        .sync_media(
            &mut Http::new(&mata.addr),
            &mut media,
            &mut ClientMediaState::default(),
        )
        .unwrap_or_else(|e| panic!("{e}"));

    wait_for("the first backup", || {
        status(&device, &mata).backup.is_some_and(|c| c.notes == 10)
    });
    wait_for("the media backup", || {
        web_dir.join("users/me/collection.media/word.mp3").is_file()
    });
    assert_eq!(held_notes(&web), 10);
    assert_eq!(status(&device, &mata).backup_user.as_deref(), Some("me"));

    // A wipe waits for a decision, and the backup keeps its notes meanwhile.
    col.delete_notes(&notes, &clock)
        .unwrap_or_else(|e| panic!("{e}"));
    device
        .full_upload(&mut Http::new(&mata.addr), &mut col, &clock)
        .unwrap_or_else(|e| panic!("{e}"));
    let mut blocked = None;
    wait_for("the wipe to be held", || {
        if let StatusPhase::Blocked { snapshot } = status(&device, &mata).phase {
            blocked = Some(snapshot);
        }
        blocked.is_some()
    });
    let blocked = blocked.unwrap_or_else(|| panic!("no blocked snapshot"));
    assert_eq!(blocked.snapshot.notes, 0);
    assert_eq!(held_notes(&web), 10);

    // Deciding on a snapshot that is not the one waiting is turned away.
    let stale = device.resolve_backup(
        &mut Http::new(&mata.addr),
        &"0".repeat(64),
        Resolution::Upload,
    );
    assert!(
        matches!(
            stale,
            Err(mata_sync::client::ClientError::Http { status: 409, .. })
        ),
        "{stale:?}"
    );

    let kept = device
        .resolve_backup(
            &mut Http::new(&mata.addr),
            &blocked.snapshot_id,
            Resolution::Keep,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        kept.phase,
        StatusPhase::Idle {
            declined: Some(blocked.snapshot_id.clone())
        }
    );
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(held_notes(&web), 10, "a kept snapshot was uploaded");
    assert!(
        matches!(status(&device, &mata).phase, StatusPhase::Idle { .. }),
        "a kept snapshot came back"
    );

    // A new change is asked about afresh; approving it uploads exactly it.
    clock.advance_ms(1);
    let fields = vec!["fresh".to_string(), "back".to_string()];
    let new = NewNote {
        deck_id: 1,
        notetype_id: notetype,
        fields: &fields,
        tags: &[],
        allow_duplicate: false,
    };
    col.add_note(&new, &clock, &mut rng)
        .unwrap_or_else(|e| panic!("{e}"));
    device
        .full_upload(&mut Http::new(&mata.addr), &mut col, &clock)
        .unwrap_or_else(|e| panic!("{e}"));
    let mut fresh = None;
    wait_for("the new snapshot to be held", || {
        if let StatusPhase::Blocked { snapshot } = status(&device, &mata).phase {
            fresh = Some(snapshot);
        }
        fresh.is_some()
    });
    let fresh = fresh.unwrap_or_else(|| panic!("no blocked snapshot"));
    assert_eq!(fresh.snapshot.notes, 1);
    device
        .resolve_backup(
            &mut Http::new(&mata.addr),
            &fresh.snapshot_id,
            Resolution::Upload,
        )
        .unwrap_or_else(|e| panic!("{e}"));
    wait_for("the approved upload", || {
        status(&device, &mata).backup.is_some_and(|c| c.notes == 1)
    });
    assert_eq!(held_notes(&web), 1);
    assert!(
        web_dir.join("users/me/collection.media/word.mp3").is_file(),
        "media was deleted from the backup"
    );

    // Three collections were snapshotted today; rotation keeps a day's newest, with
    // its Mata layer beside it.
    let mut snapshots: Vec<String> = std::fs::read_dir(mata_dir.join("users/alice/backups"))
        .unwrap_or_else(|e| panic!("{e}"))
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .collect();
    snapshots.sort();
    let short = &fresh.snapshot_id[..12];
    assert_eq!(snapshots.len(), 2, "{snapshots:?}");
    assert!(
        snapshots[0].ends_with(&format!("-{short}.anki2.zst")),
        "{snapshots:?}"
    );
    assert!(
        snapshots[1].ends_with(&format!("-{short}.mata.zst")),
        "{snapshots:?}"
    );

    // A restore never rewrites a collection a running server has open.
    let refused = try_admin(&["backup", "restore", "alice", short], &mata_dir, "");
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("stop it first"),
        "{refused:?}"
    );
    drop(mata);

    // Damage both halves offline, then restore: both come back from the one snapshot.
    let anki_db = mata_dir.join("users/alice/collection.anki2");
    let state_db = mata_dir.join("users/alice/mata_state.db");
    let before_scm = {
        let server_col =
            Collection::open_files(&anki_db, &state_db, &clock).unwrap_or_else(|e| panic!("{e}"));
        let conn = server_col.anki_connection();
        conn.execute("DELETE FROM notes", [])
            .unwrap_or_else(|e| panic!("{e}"));
        conn.execute(
            "INSERT OR REPLACE INTO mata.layer_servers (server, lusn, table_index, row) VALUES ('damage', 1, 0, 0)",
            [],
        )
        .unwrap_or_else(|e| panic!("{e}"));
        conn.query_row("SELECT scm FROM col", [], |r| r.get::<_, i64>(0))
            .unwrap_or_else(|e| panic!("{e}"))
    };
    admin(&["backup", "restore", "alice", short], &mata_dir, "");
    let restored =
        Collection::open_files(&anki_db, &state_db, &clock).unwrap_or_else(|e| panic!("{e}"));
    let conn = restored.anki_connection();
    let count = |sql: &str| {
        conn.query_row(sql, [], |r| r.get::<_, i64>(0))
            .unwrap_or_else(|e| panic!("{e}"))
    };
    assert_eq!(count("SELECT COUNT(*) FROM notes"), 1);
    assert_eq!(
        count("SELECT COUNT(*) FROM mata.layer_servers WHERE server = 'damage'"),
        0
    );
    assert!(
        count("SELECT scm FROM col") > before_scm,
        "devices were not sent to a full sync"
    );
    restored.sanity_check().unwrap_or_else(|e| panic!("{e}"));
    // The damaged collection was kept first, both halves.
    let kept: Vec<String> = std::fs::read_dir(mata_dir.join("users/alice/backup"))
        .unwrap_or_else(|e| panic!("{e}"))
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("before-restore-"))
        .collect();
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert!(
        !mata_dir.join("users/alice/restore.anki2").exists(),
        "the staged restore was left behind"
    );
    drop(restored);
    drop(web);
    let _ = std::fs::remove_dir_all(&web_dir);
    let _ = std::fs::remove_dir_all(&mata_dir);
}
