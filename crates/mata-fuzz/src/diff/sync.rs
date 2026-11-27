//! Sync v11 + media sync against upstream on both ends of the wire: Mata's client with
//! upstream's Python client through upstream's sync server, and the same pair through
//! `mata-server`. After the scripted edits and syncs, both clients must hold the same
//! collection and media.

use std::net::SocketAddr;
use std::path::Path;

use base64::Engine as _;
use mata_core::{Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore};
use mata_sync::client::{ClientError, ClientMediaState};
use mata_sync::{SyncClient, SyncRequest, SyncResponse, SyncTransport, TransportError};
use serde_json::{Value, json};

use crate::harness::SuiteResult;
use crate::oracle::canon::{self, Divergences, Guids, Symbols};
use crate::oracle::{OracleEnv, Pylib, http};

const USER: &str = "oracle";
const PASSWORD: &str = "oracle-password";
const CLIENT_VERSION: &str = "mata-fuzz";
const SEEDS: u64 = 4;
/// Edit/sync rounds after the initial full sync.
const ROUNDS: u64 = 3;
const STEP_MS: i64 = 2_000;
const ORIGINAL_SIZE: &str = "anki-original-size";

/// Mata's client over real HTTP (what the apps' `mata-ffi` transport does via URLSession).
struct HttpTransport {
    addr: SocketAddr,
}

impl SyncTransport for HttpTransport {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        let header = request.header.as_ref().map(|h| h.to_json());
        let mut headers = vec![("Content-Type", "application/octet-stream")];
        if let Some(h) = &header {
            headers.push(("anki-sync", h.as_str()));
        }
        let resp = http::request(
            self.addr,
            "POST",
            &format!("/{}", request.endpoint.path()),
            &headers,
            &request.body,
        )
        .map_err(TransportError::Disconnected)?;
        Ok(SyncResponse {
            status: resp.status,
            original_size: resp.header(ORIGINAL_SIZE).and_then(|v| v.parse().ok()),
            location: resp.header("location").map(str::to_string),
            body: resp.body,
        })
    }
}

struct MataDevice {
    col: Collection,
    media: InMemoryMediaStore,
    media_state: ClientMediaState,
    client: SyncClient,
    clock: DeterministicClock,
    rng: DeterministicRng,
}

impl MataDevice {
    fn sync(&mut self, t: &mut HttpTransport) -> Result<(), String> {
        self.clock.advance_ms(STEP_MS);
        match self
            .client
            .sync(t, &mut self.col, &self.clock, &mut self.rng)
        {
            Ok(_) => {}
            Err(ClientError::FullSyncRequired {
                server_empty: true, ..
            }) => self
                .client
                .full_upload(t, &mut self.col)
                .map_err(|e| format!("mata full upload: {e}"))?,
            Err(ClientError::FullSyncRequired { .. }) => self
                .client
                .full_download(t, &mut self.col)
                .map_err(|e| format!("mata full download: {e}"))?,
            Err(e) => return Err(format!("mata sync: {e}")),
        }
        self.client
            .sync_media(t, &mut self.media, &mut self.media_state)
            .map_err(|e| format!("mata media sync: {e}"))
    }

    fn edit(&mut self, seed: u64, round: u64) -> Result<(), String> {
        self.clock.advance_ms(STEP_MS);
        let basic = self
            .col
            .get_notetype_by_name("Basic")
            .map_err(|e| e.to_string())?
            .ok_or("no Basic")?;
        let fields = vec![
            format!("mata {seed}.{round} 日本"),
            format!("<b>{round}</b>"),
        ];
        let tags = vec![format!("mata{round}")];
        let (note, _) = self
            .col
            .add_note(
                &mata_core::NewNote {
                    deck_id: 1,
                    notetype_id: basic.id,
                    fields: &fields,
                    tags: &tags,
                    allow_duplicate: true,
                },
                &self.clock,
                &mut self.rng,
            )
            .map_err(|e| format!("mata add note: {e}"))?;
        // Touch an existing note too, so the sync carries an update, not only inserts.
        let first: i64 = self
            .col
            .anki_connection()
            .query_row("SELECT min(id) FROM notes", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if first != note.id {
            self.col
                .add_tags(&[first], &[format!("touched{round}")], &self.clock)
                .map_err(|e| format!("mata add tags: {e}"))?;
        }
        self.media
            .put_media(
                &format!("mata_{seed}_{round}.txt"),
                format!("mata media {round}").as_bytes(),
            )
            .map_err(|e| format!("mata media: {e}"))?;
        Ok(())
    }
}

fn upstream_sync(up: &mut Pylib, addr: SocketAddr) -> Result<String, String> {
    let out = up.ok(json!({
        "op": "sync", "endpoint": format!("http://{addr}/"),
        "user": USER, "password": PASSWORD, "media": true,
    }))?;
    Ok(out.as_str().unwrap_or_default().to_string())
}

fn upstream_edit(up: &mut Pylib, seed: u64, round: u64) -> Result<(), String> {
    let data = base64::engine::general_purpose::STANDARD.encode(format!("upstream media {round}"));
    let reply = up.ok(json!({"op": "apply", "ops": [
        {"op": "add_note", "notetype": "Basic", "deck": "Default",
         "fields": [format!("upstream {seed}.{round} 語"), "<i>x</i>"], "tags": [format!("up{round}")]},
        {"op": "put_media", "name": format!("up_{seed}_{round}.txt"), "data": data},
    ]}))?;
    for r in reply.as_array().into_iter().flatten() {
        if r["ok"].as_bool() != Some(true) {
            return Err(format!("upstream edit: {r}"));
        }
    }
    Ok(())
}

/// Tables whose rows a receiving client stamps with *its own* sync's server usn rather
/// than the row's (rslib `apply_changes(remote, latest_usn)`: notetypes, decks, tags,
/// config; deck configs and templates travel inside them), plus `col`, whose usn and
/// last-sync time record that client's latest sync. Two upstream clients syncing the same
/// edits through upstream's own server end up with different values there (checked by
/// hand: a tag has usn 2 on its author, 3 on the peer), so only notes, cards, revlog and
/// graves usns, which keep the server's stamp, are compared across clients.
const CLIENT_LOCAL_USN_TABLES: &[&str] = &[
    "col",
    "notetypes",
    "templates",
    "decks",
    "deck_config",
    "tags",
    "config",
];

fn without_client_local_usns(mut dump: Value) -> Value {
    for table in CLIENT_LOCAL_USN_TABLES {
        for row in dump[*table].as_array_mut().into_iter().flatten() {
            if let Some(m) = row.as_object_mut() {
                m.remove("usn");
            }
        }
    }
    dump
}

fn upstream_state(up: &mut Pylib, work: &Path) -> Result<(Value, Value), String> {
    let path = work.join("upstream-client.anki2");
    let _ = std::fs::remove_file(&path);
    up.ok(json!({"op": "export_db", "path": path}))?;
    let dump = canon::dump(&canon::open(&path)?, &mut Symbols::default(), Guids::Exact)?;
    Ok((without_client_local_usns(dump), up.ok(json!({"op": "media"}))?))
}

fn mata_state(dev: &MataDevice) -> Result<(Value, Value), String> {
    let dump = without_client_local_usns(canon::dump(
        dev.col.anki_connection(),
        &mut Symbols::default(),
        Guids::Exact,
    )?);
    let mut media = serde_json::Map::new();
    for name in dev.media.list_media().map_err(|e| e.to_string())? {
        let data = dev
            .media
            .get_media(&name)
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        media.insert(
            name,
            Value::String(base64::engine::general_purpose::STANDARD.encode(data)),
        );
    }
    Ok((dump, Value::Object(media)))
}

/// One scenario against the sync server at `addr`: Mata uploads a seeded collection,
/// upstream downloads it, both edit and sync for `ROUNDS`, then both must agree.
fn scenario(
    label: &str,
    seed: u64,
    addr: SocketAddr,
    up: &mut Pylib,
    work: &Path,
    failures: &mut Vec<String>,
) -> Result<(), String> {
    let mut t = HttpTransport { addr };
    let (col, media, _) = crate::core::seeded_collection(seed)?;
    // Servers refuse clients whose clock is off by minutes (as AnkiWeb does), and the
    // upstream side runs on the wall clock; Mata starts there and advances explicitly.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    let clock = DeterministicClock::new(i64::try_from(now_ms).map_err(|e| e.to_string())?);
    let client = SyncClient::login(&mut t, USER, PASSWORD, CLIENT_VERSION)
        .map_err(|e| format!("{label}: mata login: {e}"))?;
    let mut dev = MataDevice {
        col,
        media,
        media_state: ClientMediaState::default(),
        client,
        clock,
        rng: DeterministicRng::from_seed(seed ^ 0x5717),
    };
    dev.sync(&mut t).map_err(|e| format!("{label}: {e}"))?;
    up.open()?;
    upstream_sync(up, addr).map_err(|e| format!("{label}: {e}"))?;
    for round in 0..ROUNDS {
        dev.edit(seed, round)?;
        upstream_edit(up, seed, round)?;
        dev.sync(&mut t)
            .map_err(|e| format!("{label} round {round}: {e}"))?;
        upstream_sync(up, addr).map_err(|e| format!("{label} round {round}: {e}"))?;
    }
    // A last pass each: Mata pulls upstream's final round, then upstream settles on the
    // server's final state too.
    dev.sync(&mut t)
        .map_err(|e| format!("{label} final: {e}"))?;
    upstream_sync(up, addr).map_err(|e| format!("{label} final: {e}"))?;
    let (mdump, mmedia) = mata_state(&dev)?;
    let (udump, umedia) = upstream_state(up, work)?;
    for d in canon::diff(&mdump, &udump) {
        failures.push(format!("{label} seed {seed}: {d}"));
    }
    for d in canon::diff(&mmedia, &umedia) {
        failures.push(format!("{label} seed {seed}: media {d}"));
    }
    Ok(())
}

pub fn sync() -> SuiteResult {
    let suite = "diff/sync";
    let env = OracleEnv::locate()?;
    let divergences = Divergences::load(suite)?;
    let mut failures = Vec::new();
    let mut cases = 0u64;
    for seed in 0..SEEDS {
        // Fresh servers per seed: each scenario starts from an empty account.
        let work = env.scratch(&format!("diff-sync-{seed}"))?;
        let mut up = env.pylib(&work)?;
        let upstream_server = env.sync_server(&work, USER, PASSWORD)?;
        scenario(
            "upstream server",
            seed,
            upstream_server.addr,
            &mut up,
            &work,
            &mut failures,
        )?;
        drop(upstream_server);

        let mata = env.mata_server(&work, &[])?;
        mata.add_user(USER, PASSWORD)?;
        let running = mata.start()?;
        scenario(
            "mata-server",
            seed,
            running.sync,
            &mut up,
            &work,
            &mut failures,
        )?;
        cases += 2;
    }
    let failures = divergences.filter(failures);
    super::verdict(
        suite,
        cases,
        "Mata and upstream clients converge through both servers".to_string(),
        failures,
        &divergences,
    )
}

/// A Mata device that drifted after syncing (a row changed without a USN bump, as a lost
/// write would leave it) must show up against upstream's client.
pub fn canary_sync(env: &OracleEnv) -> Result<(), String> {
    let work = env.scratch("diff-canary-sync")?;
    let mut up = env.pylib(&work)?;
    let server = env.sync_server(&work, USER, PASSWORD)?;
    let mut t = HttpTransport { addr: server.addr };
    let (col, media, _) = crate::core::seeded_collection(0)?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    let mut dev = MataDevice {
        col,
        media,
        media_state: ClientMediaState::default(),
        client: SyncClient::login(&mut t, USER, PASSWORD, CLIENT_VERSION)
            .map_err(|e| format!("login: {e}"))?,
        clock: DeterministicClock::new(i64::try_from(now_ms).map_err(|e| e.to_string())?),
        rng: DeterministicRng::from_seed(0x5717),
    };
    dev.sync(&mut t)?;
    up.open()?;
    upstream_sync(&mut up, server.addr)?;
    let before = canon::diff(&mata_state(&dev)?.0, &upstream_state(&mut up, &work)?.0).len();
    dev.col
        .anki_connection()
        .execute(
            "UPDATE notes SET tags = ' drifted ' WHERE id = (SELECT min(id) FROM notes)",
            [],
        )
        .map_err(|e| format!("canary update: {e}"))?;
    let after = canon::diff(&mata_state(&dev)?.0, &upstream_state(&mut up, &work)?.0);
    if after.len() <= before || !after.iter().any(|d| d.contains("drifted")) {
        return Err("a Mata device that drifted after sync went unnoticed".to_string());
    }
    Ok(())
}
