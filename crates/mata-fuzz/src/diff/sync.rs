//! Sync v11 + media sync against upstream on both ends of the wire, in lockstep.
//!
//! Each seed starts upstream's sync server and `mata-server` empty and puts a tee
//! (`oracle::tee`) in front of them: Mata's client and upstream's Python client sync
//! through it, every request reaches both servers, and the client is answered by one of
//! them (the *primary*, alternating by seed). Three checks:
//!
//! - **lockstep**: both servers answer every request the same (status, and for successes
//!   the decoded body, with server-minted keys and clocks set aside);
//! - **convergence**: after the seeded edit/sync rounds both clients hold the same
//!   collection and media;
//! - **server state**: a fresh device's full download and media sync through the tee,
//!   which compares the two servers' final collections and media folders.
//!
//! Some seeds also inject seeded mutations of real requests (bad bodies, headers,
//! endpoints, retries) that only the servers see; there the clients may fail and only the
//! two servers must agree.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;

use base64::Engine as _;
use mata_core::{
    CardFlag, Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore, Rng,
};
use mata_sync::client::{ClientError, ClientMediaState};
use mata_sync::framing::decode_body;
use mata_sync::{
    SyncClient, SyncEndpoint, SyncRequest, SyncResponse, SyncTransport, TransportError,
};
use serde_json::{Value, json};

use crate::harness::{SuiteResult, pick};
use crate::oracle::canon::{self, Divergences, Guids, Symbols};
use crate::oracle::tee::{Exchange, Injection, Origin, Primary, Tee};
use crate::oracle::{OracleEnv, Pylib, http};

const SUITE: &str = "diff/sync";
const USER: &str = "oracle";
const PASSWORD: &str = "oracle-password";
const CLIENT_VERSION: &str = "mata-fuzz";
/// Seeds the release gate runs; `mata-fuzz --suite diff/sync --seeds A..B` runs others.
const GATE_SEEDS: u64 = 8;
/// Edit/sync rounds after the initial full sync are `1..=ROUNDS_MAX`.
const ROUNDS_MAX: usize = 6;
/// Edits per side per round are `0..EDITS_MAX`.
const EDITS_MAX: usize = 5;
/// One seed in `INJECTING_SEEDS` injects mutated requests, at one in `INJECT_ONE_IN`
/// client requests.
const INJECTING_SEEDS: u64 = 4;
const INJECT_ONE_IN: u64 = 4;
/// Mata's device clock steps at least this far per edit, so its edits land in distinct
/// seconds (Anki's `mod` resolution), and never falls behind the wall clock upstream
/// stamps with.
const STEP_MS: i64 = 1_000;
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

fn wall_ms() -> Result<i64, String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    i64::try_from(now).map_err(|e| e.to_string())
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
    fn login(
        t: &mut HttpTransport,
        col: Collection,
        media: InMemoryMediaStore,
        seed: u64,
    ) -> Result<Self, String> {
        // Servers refuse clients whose clock is off by minutes (as AnkiWeb does), and the
        // upstream side runs on the wall clock; Mata starts there and advances explicitly.
        let clock = DeterministicClock::new(wall_ms()?);
        let client = SyncClient::login(t, USER, PASSWORD, CLIENT_VERSION)
            .map_err(|e| format!("mata login: {e}"))?;
        Ok(Self {
            col,
            media,
            media_state: ClientMediaState::default(),
            client,
            clock,
            rng: DeterministicRng::from_seed(seed ^ 0x5717),
        })
    }

    fn tick(&mut self) -> Result<(), String> {
        let behind = wall_ms()? - mata_core::Clock::now_epoch_ms(&self.clock);
        self.clock.advance_ms(behind.max(STEP_MS));
        Ok(())
    }

    fn sync(&mut self, t: &mut HttpTransport) -> Result<(), String> {
        self.tick()?;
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

    fn row_ids(&self) -> Result<BTreeSet<i64>, String> {
        Ok(self.ids(ROW_IDS_SQL)?.into_iter().collect())
    }

    fn ids(&self, sql: &str) -> Result<Vec<i64>, String> {
        let conn = self.col.anki_connection();
        let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<i64>, _>>()
            .map_err(|e| e.to_string())
    }

    /// One seeded edit; returns what it did, for failure reports.
    fn edit(&mut self, rng: &mut DeterministicRng, tag: &str) -> Result<String, String> {
        self.tick()?;
        let notes = self.ids("SELECT id FROM notes ORDER BY id")?;
        let note = (!notes.is_empty()).then(|| notes[pick(rng, notes.len())]);
        let err = |what: &'static str| move |e: mata_core::MataError| format!("mata {what}: {e}");
        Ok(match (pick(rng, 8), note) {
            (1, Some(id)) => {
                let n = self
                    .col
                    .get_note(id)
                    .map_err(err("get note"))?
                    .map_or(0, |n| n.fields.len());
                let fields: Vec<String> = (0..n)
                    .map(|i| format!("mata {tag} f{i} <i>改</i>"))
                    .collect();
                self.col
                    .update_note_fields(id, &fields, &self.clock)
                    .map_err(err("update note"))?;
                format!("update note {id}")
            }
            (2, Some(id)) => {
                self.col
                    .add_tags(&[id], &[format!("m-{tag}")], &self.clock)
                    .map_err(err("add tags"))?;
                format!("tag note {id}")
            }
            (3, Some(id)) => {
                let tags = self
                    .col
                    .get_note(id)
                    .map_err(err("get note"))?
                    .map(|n| n.tags)
                    .unwrap_or_default();
                self.col
                    .remove_tags(&[id], &tags, &self.clock)
                    .map_err(err("remove tags"))?;
                format!("untag note {id}")
            }
            (4, Some(id)) => {
                self.col
                    .delete_notes(&[id], &self.clock)
                    .map_err(err("delete note"))?;
                format!("delete note {id}")
            }
            (5, _) => {
                let deck = self
                    .col
                    .create_deck(&format!("Mata::{tag}"), &self.clock)
                    .map_err(err("create deck"))?;
                format!("create deck {}", deck.id)
            }
            (6, Some(id)) => {
                let cards = self.ids(&format!("SELECT id FROM cards WHERE nid = {id}"))?;
                if rng.next_u64() & 1 == 0 {
                    self.col
                        .suspend_cards(&cards, &self.clock)
                        .map_err(err("suspend"))?;
                    format!("suspend cards of {id}")
                } else {
                    self.col
                        .set_card_flag(&cards, CardFlag::Blue, &self.clock)
                        .map_err(err("flag"))?;
                    format!("flag cards of {id}")
                }
            }
            (7, _) => {
                let names = self.media.list_media().map_err(err("list media"))?;
                if !names.is_empty() && rng.next_u64() & 1 == 0 {
                    let name = names[pick(rng, names.len())].clone();
                    self.media
                        .delete_media(&name)
                        .map_err(err("delete media"))?;
                    format!("delete media {name}")
                } else {
                    let name = format!("mata_{tag}.txt");
                    self.media
                        .put_media(&name, format!("mata media {tag}").as_bytes())
                        .map_err(err("put media"))?;
                    format!("put media {name}")
                }
            }
            _ => {
                let basic = self
                    .col
                    .get_notetype_by_name("Basic")
                    .map_err(err("notetype"))?
                    .ok_or("no Basic")?;
                let decks = self.ids("SELECT id FROM decks ORDER BY id")?;
                let deck_id = decks.get(pick(rng, decks.len())).copied().unwrap_or(1);
                let fields = vec![format!("mata {tag} 日本"), format!("<b>{tag}</b>")];
                let tags = vec![format!("m-{tag}")];
                let (note, _) = self
                    .col
                    .add_note(
                        &mata_core::NewNote {
                            deck_id,
                            notetype_id: basic.id,
                            fields: &fields,
                            tags: &tags,
                            allow_duplicate: true,
                        },
                        &self.clock,
                        &mut self.rng,
                    )
                    .map_err(err("add note"))?;
                format!("add note {}", note.id)
            }
        })
    }
}

/// Every id a device can mint for a new row. Both clients mint them from the same
/// millisecond clock, and the harness runs both on one machine: unlike real devices
/// they can mint the same id in the same millisecond, after which each keeps its own
/// row under it (upstream and Mata alike) and the clients cannot converge.
const ROW_IDS_SQL: &str = "SELECT id FROM notes UNION SELECT id FROM cards UNION SELECT id FROM decks";

/// Ids each device created locally, to tell an id collision from a merge bug.
#[derive(Default)]
struct Minted {
    mata: BTreeSet<i64>,
    upstream: BTreeSet<i64>,
}

/// Upstream's client in `anki_oracle.py`.
struct UpstreamDevice<'a> {
    pylib: &'a mut Pylib,
}

impl UpstreamDevice<'_> {
    fn row_ids(&mut self) -> Result<BTreeSet<i64>, String> {
        let ids = self.pylib.ok(json!({"op": "row_ids", "sql": ROW_IDS_SQL}))?;
        Ok(ids.as_array().into_iter().flatten().filter_map(Value::as_i64).collect())
    }

    fn sync(&mut self, addr: SocketAddr) -> Result<(), String> {
        let req = json!({
            "op": "sync", "endpoint": format!("http://{addr}/"),
            "user": USER, "password": PASSWORD, "media": true,
        });
        match self.pylib.call(&req)? {
            Ok(_) => Ok(()),
            Err(r) => Err(format!("upstream sync: {}: {}", r.kind, r.error)),
        }
    }

    fn edit(&mut self, rng: &mut DeterministicRng, tag: &str) -> Result<String, String> {
        let notes = self.pylib.ok(json!({"op": "notes_info"}))?;
        let notes = notes.as_array().cloned().unwrap_or_default();
        let note = (!notes.is_empty()).then(|| notes[pick(rng, notes.len())].clone());
        let id = |n: &Value| n[0].as_i64().unwrap_or_default();
        let (op, what) = match (pick(rng, 8), note) {
            (1, Some(n)) => {
                let count = n[1].as_u64().unwrap_or_default();
                let fields: Vec<String> = (0..count)
                    .map(|i| format!("upstream {tag} f{i} <u>変</u>"))
                    .collect();
                (
                    json!({"op": "update_note", "note": id(&n), "fields": fields}),
                    format!("update note {}", id(&n)),
                )
            }
            (2, Some(n)) => (
                json!({"op": "add_tags", "notes": [id(&n)], "tags": [format!("u-{tag}")]}),
                format!("tag note {}", id(&n)),
            ),
            (3, Some(n)) => (
                json!({"op": "remove_tags", "notes": [id(&n)], "tags": [format!("u-{tag}")]}),
                format!("untag note {}", id(&n)),
            ),
            (4, Some(n)) => (
                json!({"op": "delete_notes", "notes": [id(&n)]}),
                format!("delete note {}", id(&n)),
            ),
            (5, _) => (
                json!({"op": "add_deck", "name": format!("Upstream::{tag}")}),
                "add deck".to_string(),
            ),
            (6, Some(n)) => {
                let cards: Vec<Value> = n[2]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| json!([id(&n), c[1]]))
                    .collect();
                let op = if rng.next_u64() & 1 == 0 {
                    json!({"op": "card_state", "cards": cards, "change": "suspend"})
                } else {
                    json!({"op": "card_state", "cards": cards, "change": "flag", "flag": 3})
                };
                (op, format!("card state of {}", id(&n)))
            }
            (7, _) => {
                let media = self.pylib.ok(json!({"op": "media"}))?;
                let names: Vec<String> = media
                    .as_object()
                    .into_iter()
                    .flat_map(|m| m.keys().cloned())
                    .collect();
                if !names.is_empty() && rng.next_u64() & 1 == 0 {
                    let name = names[pick(rng, names.len())].clone();
                    (
                        json!({"op": "trash_media", "name": name}),
                        format!("trash media {name}"),
                    )
                } else {
                    let name = format!("up_{tag}.txt");
                    let data = base64::engine::general_purpose::STANDARD
                        .encode(format!("upstream media {tag}"));
                    (
                        json!({"op": "put_media", "name": name, "data": data}),
                        format!("put media {name}"),
                    )
                }
            }
            _ => (
                json!({"op": "add_note", "notetype": "Basic", "deck": "Default",
                       "fields": [format!("upstream {tag} 語"), "<i>x</i>"], "tags": [format!("u-{tag}")]}),
                "add note".to_string(),
            ),
        };
        let reply = self.pylib.ok(json!({"op": "apply", "ops": [op]}))?;
        for r in reply.as_array().into_iter().flatten() {
            if r["ok"].as_bool() != Some(true) {
                return Err(format!("upstream {what}: {r}"));
            }
        }
        Ok(what)
    }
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

/// Graves are client-local bookkeeping too: upstream's client keeps the ones it applied
/// or sent (re-stamped, never pruned until a full upload); Mata's client drops them once
/// they reach the server. Neither is ever sent again, so only the deletions themselves
/// (the rows being gone) are compared across clients.
fn without_client_local_usns(mut dump: Value) -> Value {
    if let Some(m) = dump.as_object_mut() {
        m.remove("graves");
    }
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
    Ok((
        without_client_local_usns(dump),
        up.ok(json!({"op": "media"}))?,
    ))
}

fn media_json(media: &dyn MediaStore) -> Result<Value, String> {
    let mut out = serde_json::Map::new();
    for name in media.list_media().map_err(|e| e.to_string())? {
        let data = media
            .get_media(&name)
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        out.insert(
            name,
            Value::String(base64::engine::general_purpose::STANDARD.encode(data)),
        );
    }
    Ok(Value::Object(out))
}

fn mata_state(dev: &MataDevice) -> Result<(Value, Value), String> {
    let dump = without_client_local_usns(canon::dump(
        dev.col.anki_connection(),
        &mut Symbols::default(),
        Guids::Exact,
    )?);
    Ok((dump, media_json(&dev.media)?))
}

/// Compares what the two servers answered to one request.
struct Lockstep {
    /// `mata-server`'s collection stamps → upstream's: each server stamps the
    /// collection with its own clock when a sync finishes or a full download is
    /// served, and `meta` reports it back.
    server_stamps: BTreeMap<i64, i64>,
    scratch: std::path::PathBuf,
    /// Once injected requests make the servers disagree, every later answer differs as a
    /// consequence; only the first disagreement is the finding.
    first_only: bool,
    diverged: bool,
    /// One line per exchange, written next to the seed's scratch files for replay.
    trace: Vec<String>,
}

impl Lockstep {
    fn new(scratch: std::path::PathBuf, first_only: bool) -> Self {
        Self {
            server_stamps: BTreeMap::new(),
            scratch,
            first_only,
            diverged: false,
            trace: Vec::new(),
        }
    }

    fn compare(&mut self, ex: &Exchange, out: &mut Vec<String>) {
        let status = |r: &Result<http::Response, String>| {
            r.as_ref()
                .map_or_else(|e| format!("error {e}"), |r| r.status.to_string())
        };
        if self.first_only && self.diverged {
            self.trace.push(format!(
                "#{} {:?} {} mata {} upstream {} (after divergence: not compared)",
                ex.seq,
                ex.origin,
                ex.sent.path,
                status(&ex.mata),
                status(&ex.upstream)
            ));
            return;
        }
        let before = out.len();
        self.compare_inner(ex, out);
        self.diverged |= out.len() > before;
        let device = match ex.sent.header.as_deref() {
            Some(h) if h.contains(CLIENT_VERSION) => "mata-client",
            Some(_) => "upstream-client",
            None => "no-header",
        };
        let request = decode_body(&ex.sent.body, mata_sync::SYNC_DB_BYTES_MAX)
            .map(|b| snippet(&b))
            .unwrap_or_else(|e| format!("<undecodable: {e}>"));
        self.trace.push(format!(
            "#{} {:?} {device} {} mata {} upstream {}{} :: {request}",
            ex.seq,
            ex.origin,
            ex.sent.path,
            status(&ex.mata),
            status(&ex.upstream),
            if out.len() > before { " DIFFERS" } else { "" }
        ));
    }

    fn compare_inner(&mut self, ex: &Exchange, out: &mut Vec<String>) {
        let origin = match ex.origin {
            Origin::Client => "client",
            Origin::Injected => "injected",
        };
        let label = format!("lockstep #{} {origin} {}", ex.seq, ex.sent.path);
        let (up, mata) = match (&ex.upstream, &ex.mata) {
            (Ok(up), Ok(mata)) => (up, mata),
            (Err(_), Err(_)) => return,
            // A server that rejects a request from its head alone (a malformed
            // header) answers 400 and closes without draining the body, and the
            // kernel turns the unread bytes into a reset that discards the answer.
            // Both servers do it on some paths, so a reset matches a 400.
            (Err(e), Ok(r)) | (Ok(r), Err(e)) if r.status == 400 && is_reset(e) => return,
            (up, mata) => {
                out.push(format!(
                    "{label}: connection: mata {} upstream {}",
                    mata.as_ref()
                        .map_or_else(|e| e.clone(), |r| r.status.to_string()),
                    up.as_ref()
                        .map_or_else(|e| e.clone(), |r| r.status.to_string()),
                ));
                return;
            }
        };
        if up.status != mata.status {
            out.push(format!(
                "{label}: status: mata {} upstream {} (mata {:?} upstream {:?})",
                mata.status,
                up.status,
                snippet(&mata.body),
                snippet(&up.body)
            ));
            return;
        }
        if up.status != 200 {
            // Error bodies are each implementation's own message text.
            return;
        }
        let decode = |r: &http::Response| decode_body(&r.body, mata_sync::SYNC_DB_BYTES_MAX);
        let (up_body, mata_body) = match (decode(up), decode(mata)) {
            (Ok(u), Ok(m)) => (u, m),
            (u, m) => {
                out.push(format!(
                    "{label}: body: mata {:?} upstream {:?}",
                    m.err(),
                    u.err()
                ));
                return;
            }
        };
        let endpoint = SyncEndpoint::from_path(&ex.sent.path);
        let diffs = match endpoint {
            Some(SyncEndpoint::Download) => self.collections(ex.seq, &mata_body, &up_body),
            Some(SyncEndpoint::MediaDownloadFiles) => media_zips(&mata_body, &up_body),
            Some(SyncEndpoint::Finish) => match (json_int(&mata_body), json_int(&up_body)) {
                (Some(m), Some(u)) => {
                    self.server_stamps.insert(m, u);
                    Ok(Vec::new())
                }
                _ => Ok(vec![format!(
                    "finish: mata {:?} upstream {:?}",
                    snippet(&mata_body),
                    snippet(&up_body)
                )]),
            },
            _ => self.json(endpoint, &mata_body, &up_body),
        };
        match diffs {
            Ok(diffs) => out.extend(diffs.into_iter().map(|d| format!("{label}: {d}"))),
            Err(e) => out.push(format!("{label}: {e}")),
        }
    }

    fn json(
        &self,
        endpoint: Option<SyncEndpoint>,
        mata: &[u8],
        up: &[u8],
    ) -> Result<Vec<String>, String> {
        let (Ok(mut m), Ok(mut u)) = (
            serde_json::from_slice::<Value>(mata),
            serde_json::from_slice::<Value>(up),
        ) else {
            return Ok(if mata == up {
                Vec::new()
            } else {
                vec![format!(
                    "bytes: mata {:?} upstream {:?}",
                    snippet(mata),
                    snippet(up)
                )]
            });
        };
        match endpoint {
            Some(SyncEndpoint::HostKey) => {
                strip(&mut m, "/key");
                strip(&mut u, "/key");
            }
            Some(SyncEndpoint::MediaBegin) => {
                strip(&mut m, "/data/sk");
                strip(&mut u, "/data/sk");
            }
            Some(SyncEndpoint::Meta) => {
                // `ts` is each server's clock, which the client only checks for skew.
                strip(&mut m, "/ts");
                strip(&mut u, "/ts");
                if let Some(mm) = m.get("mod").and_then(Value::as_i64)
                    && let Some(mapped) = self.server_stamps.get(&mm)
                {
                    m["mod"] = Value::from(*mapped);
                }
                // A never-synced account's stamps are whatever each server's empty
                // collection was created with; a client facing one uploads regardless.
                if m["usn"] == Value::from(0)
                    && u["usn"] == Value::from(0)
                    && m["empty"] == Value::Bool(true)
                    && u["empty"] == Value::Bool(true)
                {
                    for v in [&mut m, &mut u] {
                        strip(v, "/scm");
                        strip(v, "/mod");
                    }
                }
            }
            Some(SyncEndpoint::Chunk) => {
                // Both servers send the same rows; upstream in SQLite's scan order of
                // its generated query, Mata in id order. Clients apply a chunk as a set.
                for v in [&mut m, &mut u] {
                    for table in ["notes", "cards", "revlog"] {
                        if let Some(rows) = v.get_mut(table).and_then(Value::as_array_mut) {
                            rows.sort_by_key(|r| r.get(0).and_then(Value::as_i64));
                        }
                    }
                }
            }
            Some(SyncEndpoint::Start | SyncEndpoint::ApplyGraves) => {
                for v in [&mut m, &mut u] {
                    for kind in ["cards", "notes", "decks"] {
                        if let Some(ids) = v.get_mut(kind).and_then(Value::as_array_mut) {
                            ids.sort_by_key(Value::as_i64);
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(canon::diff(&m, &u))
    }

    fn collections(&mut self, seq: u64, mata: &[u8], up: &[u8]) -> Result<Vec<String>, String> {
        let dump = |name: &str, bytes: &[u8]| -> Result<(Value, i64), String> {
            let path = self.scratch.join(format!("download-{seq}-{name}.anki2"));
            std::fs::write(&path, bytes).map_err(|e| format!("write {}: {e}", path.display()))?;
            let conn = canon::open(&path)?;
            let stamp = conn
                .query_row("SELECT mod FROM col", [], |r| r.get(0))
                .map_err(|e| format!("{}: col.mod: {e}", path.display()))?;
            Ok((
                canon::dump(&conn, &mut Symbols::default(), Guids::Exact)?,
                stamp,
            ))
        };
        let (mata, mata_stamp) = dump("mata", mata)?;
        let (up, up_stamp) = dump("upstream", up)?;
        self.server_stamps.insert(mata_stamp, up_stamp);
        Ok(canon::diff(&mata, &up)
            .into_iter()
            .map(|d| format!("collection {d}"))
            .collect())
    }
}

/// Splits off the rows two clients disagree on only because both edited them in
/// the same second. Upstream keeps the local pending copy unless the incoming one
/// is strictly newer (`existing.mtime < entry.mtime`, on server and client alike),
/// so on a tie each side keeps its own: two upstream clients diverge the same way.
/// Such a row differs in content but not in `mod`; a row that failed to travel
/// keeps an older `mod` and is still reported.
fn split_same_second_conflicts(diffs: Vec<String>) -> (Vec<String>, Vec<String>) {
    let row = |d: &str| -> Option<String> {
        let (row, _) = d.split_once("].")?;
        (row.starts_with("notes[") || row.starts_with("cards[")).then(|| format!("{row}]"))
    };
    let mod_differs: std::collections::BTreeSet<String> = diffs
        .iter()
        .filter(|d| {
            d.split_once("].")
                .is_some_and(|(_, field)| field.starts_with("mod:"))
        })
        .filter_map(|d| row(d))
        .collect();
    diffs
        .into_iter()
        .partition(|d| row(d).is_none_or(|r| mod_differs.contains(&r)))
}

fn is_reset(err: &str) -> bool {
    err.contains("Connection reset by peer") || err.contains("Broken pipe")
}

fn strip(v: &mut Value, pointer: &str) {
    let (parent, key) = pointer.rsplit_once('/').unwrap_or(("", pointer));
    if let Some(Value::Object(m)) = v.pointer_mut(parent) {
        m.remove(key);
    }
}

fn json_int(body: &[u8]) -> Option<i64> {
    serde_json::from_slice::<Value>(body).ok()?.as_i64()
}

fn media_zips(mata: &[u8], up: &[u8]) -> Result<Vec<String>, String> {
    let files = |bytes: &[u8]| -> Result<Value, String> {
        let files = mata_sync::media::unzip_downloaded_files(bytes).map_err(|e| e.to_string())?;
        Ok(Value::Object(
            files
                .into_iter()
                .map(|(name, data)| {
                    (
                        name,
                        Value::String(base64::engine::general_purpose::STANDARD.encode(data)),
                    )
                })
                .collect(),
        ))
    };
    Ok(canon::diff(&files(mata)?, &files(up)?)
        .into_iter()
        .map(|d| format!("media zip {d}"))
        .collect())
}

/// A short printable view of a body for reports.
fn snippet(body: &[u8]) -> String {
    const SHOWN: usize = 120;
    let text = String::from_utf8_lossy(body);
    text.chars().take(SHOWN).collect()
}

/// What one seed found: differences (before divergence filtering) and, for injecting
/// seeds, client failures the injected requests caused.
pub struct SeedReport {
    pub failures: Vec<String>,
    pub exchanges: u64,
}

/// One seed: servers, tee, devices, seeded rounds, then the three checks.
pub fn run_seed(env: &OracleEnv, seed: u64) -> Result<SeedReport, String> {
    let work = env.scratch(&format!("diff-sync-{seed}"))?;
    let upstream_server = env.sync_server(&work, USER, PASSWORD)?;
    let mata = env.mata_server(&work, &[])?;
    mata.add_user(USER, PASSWORD)?;
    let mata_server = mata.start()?;
    let primary = if seed & 1 == 0 {
        Primary::Upstream
    } else {
        Primary::Mata
    };
    let injecting = seed % INJECTING_SEEDS == INJECTING_SEEDS - 1;
    let injection = injecting.then_some(Injection {
        seed,
        one_in: INJECT_ONE_IN,
    });
    let tee = Tee::start(upstream_server.addr, mata_server.sync, primary, injection)?;
    let mut lockstep = Lockstep::new(work.clone(), injecting);
    let mut failures = Vec::new();
    let mut exchanges = 0u64;
    let mut settle = |lockstep: &mut Lockstep, failures: &mut Vec<String>| {
        for ex in tee.drain() {
            exchanges += 1;
            lockstep.compare(&ex, failures);
        }
    };

    let mut rng = DeterministicRng::from_seed(seed);
    let mut t = HttpTransport { addr: tee.addr };
    let mut log = Vec::new();
    // Client failures are bugs unless injected requests broke the session under them.
    let client =
        |what: &str, r: Result<(), String>, failures: &mut Vec<String>, log: &mut Vec<String>| {
            if let Err(e) = r {
                if injecting {
                    log.push(format!("{what}: {e}"));
                } else {
                    failures.push(format!("client {what}: {e}"));
                }
            }
        };

    // The seeded collection's own clock is a base plus `seed` seconds; a 62-bit fuzz seed
    // would overflow it, and its content varies only through the seed's text.
    let (col, media, _) = crate::core::seeded_collection(seed & 0xffff)?;
    let mut dev = MataDevice::login(&mut t, col, media, seed)?;
    let mut pylib = env.pylib(&work)?;
    pylib.open()?;
    let mut up = UpstreamDevice { pylib: &mut pylib };
    client(
        "mata initial sync",
        dev.sync(&mut t),
        &mut failures,
        &mut log,
    );
    client(
        "upstream initial sync",
        up.sync(tee.addr),
        &mut failures,
        &mut log,
    );
    settle(&mut lockstep, &mut failures);

    let rounds = 1 + pick(&mut rng, ROUNDS_MAX);
    let mut minted = Minted::default();
    for round in 0..rounds {
        let before = dev.row_ids()?;
        for i in 0..pick(&mut rng, EDITS_MAX) {
            let did = dev.edit(&mut rng, &format!("{seed}.{round}.{i}"))?;
            log.push(format!("round {round}: mata {did}"));
        }
        minted.mata.extend(dev.row_ids()?.difference(&before));
        let before = up.row_ids()?;
        for i in 0..pick(&mut rng, EDITS_MAX) {
            let did = up.edit(&mut rng, &format!("{seed}.{round}.{i}"))?;
            log.push(format!("round {round}: upstream {did}"));
        }
        minted.upstream.extend(up.row_ids()?.difference(&before));
        // Who syncs first decides conflicts; sometimes one side sits a round out.
        match pick(&mut rng, 4) {
            0 => {
                client(
                    &format!("round {round} mata sync"),
                    dev.sync(&mut t),
                    &mut failures,
                    &mut log,
                );
                client(
                    &format!("round {round} upstream sync"),
                    up.sync(tee.addr),
                    &mut failures,
                    &mut log,
                );
            }
            1 => {
                client(
                    &format!("round {round} upstream sync"),
                    up.sync(tee.addr),
                    &mut failures,
                    &mut log,
                );
                client(
                    &format!("round {round} mata sync"),
                    dev.sync(&mut t),
                    &mut failures,
                    &mut log,
                );
            }
            2 => client(
                &format!("round {round} mata sync"),
                dev.sync(&mut t),
                &mut failures,
                &mut log,
            ),
            _ => client(
                &format!("round {round} upstream sync"),
                up.sync(tee.addr),
                &mut failures,
                &mut log,
            ),
        }
        settle(&mut lockstep, &mut failures);
    }
    // Mata pushes, upstream pulls everything and pushes its own, Mata pulls that.
    client("final mata sync", dev.sync(&mut t), &mut failures, &mut log);
    client(
        "final upstream sync",
        up.sync(tee.addr),
        &mut failures,
        &mut log,
    );
    client("final mata sync", dev.sync(&mut t), &mut failures, &mut log);
    settle(&mut lockstep, &mut failures);

    let collided: Vec<&i64> = minted.mata.intersection(&minted.upstream).collect();
    if !collided.is_empty() {
        log.push(format!(
            "both devices minted ids {collided:?}: convergence not checked"
        ));
    }
    if !injecting && collided.is_empty() {
        let (mdump, mmedia) = mata_state(&dev)?;
        let (udump, umedia) = upstream_state(up.pylib, &work)?;
        let (diffs, ties) = split_same_second_conflicts(canon::diff(&mdump, &udump));
        log.extend(
            ties.into_iter()
                .map(|d| format!("same-second conflict: {d}")),
        );
        failures.extend(diffs.into_iter().map(|d| format!("converge {d}")));
        failures.extend(
            canon::diff(&mmedia, &umedia)
                .into_iter()
                .map(|d| format!("converge media {d}")),
        );
    }

    // A new device downloads everything through the tee: lockstep then compares the two
    // servers' whole collections and media folders.
    let mut fresh = MataDevice::login(
        &mut t,
        Collection::open_in_memory(&dev.clock).map_err(|e| e.to_string())?,
        InMemoryMediaStore::new(),
        seed ^ 1,
    )?;
    fresh.tick()?;
    client(
        "fresh full download",
        fresh
            .client
            .full_download(&mut t, &mut fresh.col)
            .map_err(|e| e.to_string()),
        &mut failures,
        &mut log,
    );
    client(
        "fresh media sync",
        fresh
            .client
            .sync_media(&mut t, &mut fresh.media, &mut fresh.media_state)
            .map_err(|e| e.to_string()),
        &mut failures,
        &mut log,
    );
    drop(t);
    settle(&mut lockstep, &mut failures);

    let primary = match primary {
        Primary::Upstream => "upstream",
        Primary::Mata => "mata",
    };
    let failures = failures
        .into_iter()
        .map(|f| {
            format!(
                "seed {seed} (primary {primary}{}): {f}",
                if injecting { ", injecting" } else { "" }
            )
        })
        .collect();
    let _ = std::fs::write(work.join("script.log"), log.join("\n") + "\n");
    if let Ok(bytes) = mata_core::export_sqlite_bytes(&dev.col) {
        let _ = std::fs::write(work.join("mata-client.anki2"), bytes);
    }
    let _ = std::fs::write(work.join("exchanges.log"), lockstep.trace.join("\n") + "\n");
    Ok(SeedReport {
        failures,
        exchanges,
    })
}

pub fn sync() -> SuiteResult {
    let env = OracleEnv::locate()?;
    let divergences = Divergences::load(SUITE)?;
    let mut failures = Vec::new();
    let mut exchanges = 0;
    for seed in 0..GATE_SEEDS {
        let report = run_seed(&env, seed)?;
        exchanges += report.exchanges;
        failures.extend(report.failures);
    }
    let failures = divergences.filter(failures);
    super::verdict(
        SUITE,
        GATE_SEEDS,
        format!("{exchanges} requests answered alike by both servers; clients converge"),
        failures,
        &divergences,
    )
}

/// A failure without what varies between seeds hitting the same bug (the seed's
/// role labels, the exchange's position, ids and the raw bodies), so
/// `scripts/fuzz-issues` files them together.
fn signature(failure: &str) -> String {
    let rest = failure.split_once("): ").map_or(failure, |(_, rest)| rest);
    let rest = rest.split_once(" (mata ").map_or(rest, |(head, _)| head);
    let rest = rest.split_once(": mata ").map_or(rest, |(head, _)| head);
    let mut out = String::with_capacity(rest.len());
    let mut digits = 0usize;
    for c in rest.chars() {
        if c.is_ascii_digit() {
            digits += 1;
            continue;
        }
        if digits > 0 {
            out.push('N');
            digits = 0;
        }
        out.push(c);
    }
    if digits > 0 {
        out.push('N');
    }
    out
}

/// `--seeds` mode: one seed's remaining differences after known divergences. Unused
/// divergence entries are not an error here: one seed need not hit every entry.
pub fn fuzz_seed(seed: u64) -> Result<(), String> {
    let env = OracleEnv::locate()?;
    let divergences = Divergences::load(SUITE)?;
    let report = run_seed(&env, seed)?;
    let failures = divergences.filter(report.failures);
    if failures.is_empty() {
        return Ok(());
    }
    let log = crate::oracle::write_log(&format!("{SUITE}-{seed}"), &failures);
    Err(format!(
        "{} differences from upstream (first: {}; all in {log})",
        failures.len(),
        signature(&failures[0])
    ))
}

/// A Mata device that drifted after syncing (a row changed without a USN bump, as a lost
/// write would leave it) must show up against upstream's client.
pub fn canary_sync(env: &OracleEnv) -> Result<(), String> {
    let work = env.scratch("diff-canary-sync")?;
    let mut pylib = env.pylib(&work)?;
    let server = env.sync_server(&work, USER, PASSWORD)?;
    let mut t = HttpTransport { addr: server.addr };
    let (col, media, _) = crate::core::seeded_collection(0)?;
    let mut dev = MataDevice::login(&mut t, col, media, 0)?;
    dev.sync(&mut t)?;
    pylib.open()?;
    UpstreamDevice { pylib: &mut pylib }.sync(server.addr)?;
    let before = canon::diff(&mata_state(&dev)?.0, &upstream_state(&mut pylib, &work)?.0).len();
    dev.col
        .anki_connection()
        .execute(
            "UPDATE notes SET tags = ' drifted ' WHERE id = (SELECT min(id) FROM notes)",
            [],
        )
        .map_err(|e| format!("canary update: {e}"))?;
    let after = canon::diff(&mata_state(&dev)?.0, &upstream_state(&mut pylib, &work)?.0);
    if after.len() <= before || !after.iter().any(|d| d.contains("drifted")) {
        return Err("a Mata device that drifted after sync went unnoticed".to_string());
    }
    Ok(())
}

/// A `mata-server` whose stored collection drifts from upstream's (a row rewritten behind
/// the sync protocol's back) must show up in lockstep.
pub fn canary_lockstep(env: &OracleEnv) -> Result<(), String> {
    let work = env.scratch("diff-canary-lockstep")?;
    let upstream_server = env.sync_server(&work, USER, PASSWORD)?;
    let mata = env.mata_server(&work, &[])?;
    mata.add_user(USER, PASSWORD)?;
    let running = mata.start()?;
    let tee = Tee::start(upstream_server.addr, running.sync, Primary::Upstream, None)?;
    let mut lockstep = Lockstep::new(work.clone(), false);
    let mut t = HttpTransport { addr: tee.addr };
    let (col, media, _) = crate::core::seeded_collection(0)?;
    let mut dev = MataDevice::login(&mut t, col, media, 0)?;
    dev.sync(&mut t)?;
    let mut clean = Vec::new();
    for ex in tee.drain() {
        lockstep.compare(&ex, &mut clean);
    }
    if !clean.is_empty() {
        return Err(format!(
            "lockstep canary: differences before the fault: {}",
            clean.join("; ")
        ));
    }
    let stored = work
        .join("mata-server/users")
        .join(USER)
        .join("collection.anki2");
    rusqlite::Connection::open(&stored)
        .and_then(|c| {
            c.execute(
                "UPDATE notes SET flds = 'canary drift' WHERE id = (SELECT min(id) FROM notes)",
                [],
            )
        })
        .map_err(|e| format!("lockstep canary: rewrite {}: {e}", stored.display()))?;
    let mut fresh = MataDevice::login(
        &mut t,
        Collection::open_in_memory(&dev.clock).map_err(|e| e.to_string())?,
        InMemoryMediaStore::new(),
        1,
    )?;
    fresh
        .client
        .full_download(&mut t, &mut fresh.col)
        .map_err(|e| format!("lockstep canary download: {e}"))?;
    let mut caught = Vec::new();
    for ex in tee.drain() {
        lockstep.compare(&ex, &mut caught);
    }
    if !caught.iter().any(|d| d.contains("canary drift")) {
        return Err(
            "a mata-server collection that drifted from upstream's went unnoticed".to_string(),
        );
    }
    Ok(())
}
