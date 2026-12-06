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
//!
//! Mata's devices also exchange the Mata layer as the apps do (`mata-ffi` `sync`): on
//! `FullSyncRequired` first, retrying the Anki sync if that brought the schemas
//! together, and after every sync. Those requests reach `mata-server` only
//! (`oracle::tee`), which must answer a device's own with 200 and an injected mutation
//! with no 5xx; afterwards every Mata device and `mata-server` hold the same layer.
//!
//! *Schema seeds* run two Mata devices that also add, move, rename and remove fields.
//! `mata-server` replays those changes from the layer while upstream's server never
//! sees them, so from the first change on the two servers legitimately disagree
//! (`divergences.json`). There `mata-server` is primary, and what is checked is
//! convergence: every Mata device, a fresh download from `mata-server` and upstream's
//! client (after the full sync Anki needs for a schema change) end up alike.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::Path;

use base64::Engine as _;
use mata_core::format::replicate;
use mata_core::{
    CardFlag, Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MataError,
    MediaStore, Rng,
};
use mata_sync::client::{ClientError, ClientMediaState};
use mata_sync::framing::decode_body;
use mata_sync::{
    LayerOutcome, SyncClient, SyncEndpoint, SyncRequest, SyncResponse, SyncTransport,
    TransportError,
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
/// Seeds `n` with `n % SCHEMA_SEEDS == SCHEMA_SEED` are schema seeds. Odd, so they
/// are seeds whose primary is `mata-server` anyway, and never injecting seeds.
const SCHEMA_SEEDS: u64 = 4;
const SCHEMA_SEED: u64 = 1;
/// Mata devices in a schema seed: two, so schema changes race each other.
const SCHEMA_SEED_DEVICES: usize = 2;
/// In a schema seed, one Mata edit in this many is a schema change.
const SCHEMA_EDIT_ONE_IN: usize = 3;
/// The notetype schema seeds change. Upstream's client adds notes of `Basic` with
/// exactly two fields, so its fields stay put.
const SCHEMA_NOTETYPE: &str = "Cloze";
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
    /// The name the layer cursor is kept under, as the apps use their endpoint.
    server: String,
    fault: Fault,
}

/// A fault a canary injects into Mata's devices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    /// Devices skip every layer exchange but the one a schema change needs.
    SkipLayerAfterSync,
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
            server: format!("http://{}/", t.addr),
            fault: Fault::None,
        })
    }

    fn tick(&mut self) -> Result<(), String> {
        let behind = wall_ms()? - mata_core::Clock::now_epoch_ms(&self.clock);
        self.clock.advance_ms(behind.max(STEP_MS));
        Ok(())
    }

    fn sync(&mut self, t: &mut HttpTransport) -> Result<(), String> {
        self.tick()?;
        let mut outcome = self
            .client
            .sync(t, &mut self.col, &self.clock, &mut self.rng);
        // As the apps: a schema change is first offered to a Mata server as layer ops,
        // and the Anki sync retried once that brought both schemas together; not when
        // just one side is empty, a first upload or download.
        if let Err(ClientError::FullSyncRequired {
            server_empty,
            local_empty,
        }) = outcome
            && server_empty == local_empty
            && self.layer(t)?
        {
            outcome = self
                .client
                .sync(t, &mut self.col, &self.clock, &mut self.rng);
        }
        match outcome {
            Ok(_) => {}
            Err(ClientError::FullSyncRequired {
                server_empty: true, ..
            }) => self
                .client
                .full_upload(t, &mut self.col, &self.clock)
                .map_err(|e| format!("mata full upload: {e}"))?,
            Err(ClientError::FullSyncRequired { .. }) => self
                .client
                .full_download(t, &mut self.col)
                .map_err(|e| format!("mata full download: {e}"))?,
            Err(e) => return Err(format!("mata sync: {e}")),
        }
        // After the Anki sync, so history recorded while merging it reaches the server;
        // a failed exchange does not stop the media sync, as in the apps.
        let layer = self.layer_after_sync(t);
        let media = self
            .client
            .sync_media(t, &mut self.media, &mut self.media_state)
            .map_err(|e| format!("mata media sync: {e}"));
        layer.and(media)
    }

    /// The exchange that follows a sync, which pushes the layer rows the device made.
    fn layer_after_sync(&mut self, t: &mut HttpTransport) -> Result<(), String> {
        match self.fault {
            Fault::None => self.layer(t).map(|_| ()),
            Fault::SkipLayerAfterSync => Ok(()),
        }
    }

    /// One layer exchange; whether both sides now have the same schema.
    fn layer(&mut self, t: &mut HttpTransport) -> Result<bool, String> {
        match self
            .client
            .sync_layer(t, &self.col, &self.server, &self.clock)
        {
            Ok(LayerOutcome::Exchanged { schema_in_sync, .. }) => Ok(schema_in_sync),
            // As in the apps, against upstream's server (the sync canary); through the
            // tee, lockstep flags a mata-server that answers so.
            Ok(LayerOutcome::Unsupported) => Ok(false),
            Err(e) => Err(format!("mata layer exchange: {e}")),
        }
    }

    /// One seeded change to the fields of [`SCHEMA_NOTETYPE`]; whether it was made.
    fn schema_edit(
        &mut self,
        rng: &mut DeterministicRng,
        tag: &str,
    ) -> Result<(String, bool), String> {
        self.tick()?;
        let nt = self
            .col
            .get_notetype_by_name(SCHEMA_NOTETYPE)
            .map_err(|e| format!("mata notetype: {e}"))?
            .ok_or("no schema notetype")?;
        let ids: Vec<i64> = nt.field_ids.iter().flatten().copied().collect();
        let field = (!ids.is_empty()).then(|| ids[pick(rng, ids.len())]);
        // Field names may not hold template syntax; a tag's dots are fine, kept simple.
        let name = format!("M{}", tag.replace('.', "x"));
        let len = nt.fields.len();
        let (what, result) = match (pick(rng, 4), field) {
            (1, Some(id)) => (
                format!("rename field {id}"),
                self.col.rename_field(nt.id, id, &name, &self.clock),
            ),
            (2, Some(id)) => {
                let ord = u32::try_from(pick(rng, len)).map_err(|e| e.to_string())?;
                (
                    format!("move field {id} to {ord}"),
                    self.col
                        .move_field(nt.id, id, ord, &self.clock, &mut self.rng),
                )
            }
            (3, Some(id)) => (
                format!("remove field {id}"),
                self.col.remove_field(nt.id, id, &self.clock, &mut self.rng),
            ),
            _ => {
                let ord = u32::try_from(pick(rng, len + 1)).map_err(|e| e.to_string())?;
                (
                    format!("add field {name} at {ord}"),
                    self.col
                        .add_field(nt.id, &name, ord, &self.clock, &mut self.rng),
                )
            }
        };
        match result {
            Ok(_) => Ok((what, true)),
            // A field its templates use, or a notetype's last: refused before anything
            // changed, which is what a user would see too.
            Err(MataError::InvalidInput(why)) => Ok((format!("{what} refused: {why}"), false)),
            Err(e) => Err(format!("mata {what}: {e}")),
        }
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
const ROW_IDS_SQL: &str =
    "SELECT id FROM notes UNION SELECT id FROM cards UNION SELECT id FROM decks";

/// Upstream's client in `anki_oracle.py`.
struct UpstreamDevice<'a> {
    pylib: &'a mut Pylib,
}

impl UpstreamDevice<'_> {
    fn row_ids(&mut self) -> Result<BTreeSet<i64>, String> {
        let ids = self
            .pylib
            .ok(json!({"op": "row_ids", "sql": ROW_IDS_SQL}))?;
        Ok(ids
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect())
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

/// Drops from upstream's folder listing the files its media DB holds no file for and Mata
/// does not have; returns their names. Anki's media sync removes a batch of server
/// deletions with `remove_files`, which returns at the first file already gone from the
/// folder (one the user deleted too) and leaves the rest on disk while recording them all
/// deleted (rslib `media/files.rs`, issue #69). Upstream then holds them deleted as Mata
/// does, until a later folder rescan uploads them again.
fn without_upstream_orphans(
    umedia: &mut Value,
    mmedia: &Value,
    tracked: &BTreeSet<String>,
) -> Vec<String> {
    let Some(files) = umedia.as_object_mut() else {
        return Vec::new();
    };
    let orphans: Vec<String> = files
        .keys()
        .filter(|name| !tracked.contains(*name) && mmedia.get(name.as_str()).is_none())
        .cloned()
        .collect();
    for name in &orphans {
        files.remove(name);
    }
    orphans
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
    /// A Mata device changed fields, which Anki does only with a full sync and Mata
    /// without (renames as notetype edits, the rest as layer ops upstream's server never
    /// sees); later differences are labelled as following one (`divergences.json`).
    schema_moved: bool,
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
            schema_moved: false,
            trace: Vec::new(),
        }
    }

    fn compare(&mut self, ex: &Exchange, out: &mut Vec<String>) {
        let status = |r: Option<&Result<http::Response, String>>| match r {
            None => "not sent".to_string(),
            Some(r) => r
                .as_ref()
                .map_or_else(|e| format!("error {e}"), |r| r.status.to_string()),
        };
        if self.first_only && self.diverged {
            self.trace.push(format!(
                "#{} {:?} {} mata {} upstream {} (after divergence: not compared)",
                ex.seq,
                ex.origin,
                ex.sent.path,
                status(Some(&ex.mata)),
                status(ex.upstream.as_ref())
            ));
            return;
        }
        let before = out.len();
        match &ex.upstream {
            Some(upstream) => self.compare_inner(ex, upstream, out),
            None => self.check_mata_only(ex, out),
        }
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
            status(Some(&ex.mata)),
            status(ex.upstream.as_ref()),
            if out.len() > before { " DIFFERS" } else { "" }
        ));
    }

    /// A request only `mata-server` saw: a device's own must succeed, and no
    /// mutation of one may make the server fail (5xx) or drop the connection.
    fn check_mata_only(&mut self, ex: &Exchange, out: &mut Vec<String>) {
        let label = format!(
            "lockstep #{} {} mata-only {}",
            ex.seq,
            origin(ex.origin),
            ex.sent.path
        );
        match (&ex.mata, ex.origin) {
            (Ok(r), Origin::Client) if r.status == 200 => {}
            (Ok(r), Origin::Injected) if r.status < 500 => {}
            // As in `compare_inner`: a refusal from the head alone can surface as a reset.
            (Err(e), Origin::Injected) if is_reset(e) => {}
            (Ok(r), _) => out.push(format!(
                "{label}: status {} ({:?})",
                r.status,
                snippet(&r.body)
            )),
            (Err(e), _) => out.push(format!("{label}: connection: {e}")),
        }
    }

    fn compare_inner(
        &mut self,
        ex: &Exchange,
        upstream: &Result<http::Response, String>,
        out: &mut Vec<String>,
    ) {
        let after = if self.schema_moved {
            "after mata schema op "
        } else {
            ""
        };
        let label = format!(
            "lockstep #{} {} {after}{}",
            ex.seq,
            origin(ex.origin),
            ex.sent.path
        );
        let (up, mata) = match (upstream, &ex.mata) {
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
                if m["usn"] == 0
                    && u["usn"] == 0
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

fn origin(origin: Origin) -> &'static str {
    match origin {
        Origin::Client => "client",
        Origin::Injected => "injected",
    }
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

/// One seed: servers, tee, devices, seeded rounds, then the checks.
pub fn run_seed(env: &OracleEnv, seed: u64, fault: Fault) -> Result<SeedReport, String> {
    let work = env.scratch(&format!("diff-sync-{seed}"))?;
    let upstream_server = env.sync_server(&work, USER, PASSWORD)?;
    let mata = env.mata_server(&work, &[])?;
    mata.add_user(USER, PASSWORD)?;
    let mata_server = mata.start()?;
    let schema = seed % SCHEMA_SEEDS == SCHEMA_SEED;
    // A schema seed's Mata devices must be answered by the server that has their
    // schema; upstream's would send them back to a full sync every time.
    let primary = if seed & 1 == 0 && !schema {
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
    let mut devs = vec![MataDevice::login(&mut t, col, media, seed)?];
    let mut pylib = env.pylib(&work)?;
    pylib.open()?;
    let mut up = UpstreamDevice { pylib: &mut pylib };
    client(
        "mata initial sync",
        devs[0].sync(&mut t),
        &mut failures,
        &mut log,
    );
    client(
        "upstream initial sync",
        up.sync(tee.addr),
        &mut failures,
        &mut log,
    );
    if schema {
        for i in 1..SCHEMA_SEED_DEVICES {
            let clock = devs[0].clock.clone();
            let col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
            let mut dev =
                MataDevice::login(&mut t, col, InMemoryMediaStore::new(), seed ^ i as u64)?;
            // A new device facing a non-empty server downloads it, then syncs as usual.
            client(
                &format!("mata device {i} initial sync"),
                dev.sync(&mut t),
                &mut failures,
                &mut log,
            );
            devs.push(dev);
        }
    }
    for dev in &mut devs {
        dev.fault = fault;
    }
    settle(&mut lockstep, &mut failures);

    let rounds = 1 + pick(&mut rng, ROUNDS_MAX);
    // Ids each device minted, Mata's devices first and upstream's client last.
    let mut minted: Vec<BTreeSet<i64>> = vec![BTreeSet::new(); devs.len() + 1];
    for round in 0..rounds {
        for (d, dev) in devs.iter_mut().enumerate() {
            let before = dev.row_ids()?;
            // Every schema seed changes the schema at least once, so the run covers it.
            // Edits come before the syncs that carry them, so the flag is up before
            // lockstep compares any exchange that follows one.
            if schema && round == 0 && d == 0 {
                let (did, made) = dev.schema_edit(&mut rng, &format!("{seed}.0.first"))?;
                lockstep.schema_moved |= made;
                log.push(format!("round 0: mata 0 {did}"));
            }
            for i in 0..pick(&mut rng, EDITS_MAX) {
                let tag = format!("{seed}.{round}.{d}.{i}");
                let did = if schema && pick(&mut rng, SCHEMA_EDIT_ONE_IN) == 0 {
                    let (did, made) = dev.schema_edit(&mut rng, &tag)?;
                    lockstep.schema_moved |= made;
                    did
                } else {
                    dev.edit(&mut rng, &tag)?
                };
                log.push(format!("round {round}: mata {d} {did}"));
            }
            minted[d].extend(dev.row_ids()?.difference(&before));
        }
        let before = up.row_ids()?;
        for i in 0..pick(&mut rng, EDITS_MAX) {
            let did = up.edit(&mut rng, &format!("{seed}.{round}.{i}"))?;
            log.push(format!("round {round}: upstream {did}"));
        }
        minted[devs.len()].extend(up.row_ids()?.difference(&before));
        // Who syncs first decides conflicts; sometimes one side sits a round out.
        let mata_sync = |devs: &mut Vec<MataDevice>,
                         t: &mut HttpTransport,
                         failures: &mut Vec<String>,
                         log: &mut Vec<String>| {
            client(
                &format!("round {round} mata sync"),
                devs[0].sync(t),
                failures,
                log,
            );
        };
        match pick(&mut rng, 4) {
            0 => {
                mata_sync(&mut devs, &mut t, &mut failures, &mut log);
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
                mata_sync(&mut devs, &mut t, &mut failures, &mut log);
            }
            2 => mata_sync(&mut devs, &mut t, &mut failures, &mut log),
            _ => client(
                &format!("round {round} upstream sync"),
                up.sync(tee.addr),
                &mut failures,
                &mut log,
            ),
        }
        // Drawn only with more devices, so seeds with one replay as they always have.
        for (d, dev) in devs.iter_mut().enumerate().skip(1) {
            if pick(&mut rng, 2) == 0 {
                client(
                    &format!("round {round} mata {d} sync"),
                    dev.sync(&mut t),
                    &mut failures,
                    &mut log,
                );
            }
        }
        settle(&mut lockstep, &mut failures);
    }
    // Mata pushes, upstream pulls everything and pushes its own, Mata pulls that; then
    // each Mata device picks up the layer rows the ones after it pushed.
    for (d, dev) in devs.iter_mut().enumerate() {
        client(
            &format!("final mata {d} sync"),
            dev.sync(&mut t),
            &mut failures,
            &mut log,
        );
    }
    client(
        "final upstream sync",
        up.sync(tee.addr),
        &mut failures,
        &mut log,
    );
    // After a field change upstream's client takes a full download; reopened, it adds
    // its default config keys, which only its next sync sends.
    if schema {
        client(
            "final upstream sync after full sync",
            up.sync(tee.addr),
            &mut failures,
            &mut log,
        );
    }
    for (d, dev) in devs.iter_mut().enumerate() {
        client(
            &format!("final mata {d} sync"),
            dev.sync(&mut t),
            &mut failures,
            &mut log,
        );
    }
    for (d, dev) in devs.iter_mut().enumerate() {
        client(
            &format!("final mata {d} layer exchange"),
            dev.layer_after_sync(&mut t),
            &mut failures,
            &mut log,
        );
    }
    settle(&mut lockstep, &mut failures);

    let mut collided = BTreeSet::new();
    for (i, a) in minted.iter().enumerate() {
        for b in &minted[i + 1..] {
            collided.extend(a.intersection(b).copied());
        }
    }
    if !collided.is_empty() {
        log.push(format!(
            "devices minted the same ids {collided:?}: convergence not checked"
        ));
    }
    let converging = !injecting && collided.is_empty();
    if converging {
        let (mdump, mmedia) = mata_state(&devs[0])?;
        let (udump, mut umedia) = upstream_state(up.pylib, &work)?;
        let tracked = up.pylib.ok(json!({"op": "media_tracked"}))?;
        let tracked: BTreeSet<String> =
            serde_json::from_value(tracked).map_err(|e| format!("media_tracked: {e}"))?;
        log.extend(
            without_upstream_orphans(&mut umedia, &mmedia, &tracked)
                .into_iter()
                .map(|name| {
                    format!("upstream left deleted media {name} on disk (Anki's remove_files)")
                }),
        );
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
        for (d, dev) in devs.iter().enumerate().skip(1) {
            let (dump, media) = mata_state(dev)?;
            failures.extend(
                canon::diff(&mdump, &dump)
                    .into_iter()
                    .chain(canon::diff(&mmedia, &media))
                    .map(|diff| format!("converge mata 0 vs mata {d}: {diff}")),
            );
        }
    }

    // A new device downloads everything through the tee: lockstep then compares the two
    // servers' whole collections and media folders, and its layer exchange what
    // `mata-server` holds of the layer.
    let mut fresh = MataDevice::login(
        &mut t,
        Collection::open_in_memory(&devs[0].clock).map_err(|e| e.to_string())?,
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
    client(
        "fresh layer exchange",
        fresh.layer(&mut t).map(|_| ()),
        &mut failures,
        &mut log,
    );
    // A new device infers field types from what its download holds, which can differ
    // from what the others inferred earlier; those inferences tie on `mod` and the
    // larger row wins everywhere, but the others learn of it only from one more
    // exchange.
    for (d, dev) in devs.iter_mut().enumerate() {
        client(
            &format!("mata {d} layer exchange after the fresh device's"),
            dev.layer_after_sync(&mut t),
            &mut failures,
            &mut log,
        );
    }
    settle(&mut lockstep, &mut failures);
    if converging {
        // Lockstep stops covering mata-server's collection once a schema op moved it.
        let (server, server_media) = mata_state(&fresh)?;
        let server_layer = layer_rows(&fresh.col)?;
        for (d, dev) in devs.iter().enumerate() {
            let (dump, media) = mata_state(dev)?;
            failures.extend(
                canon::diff(&server, &dump)
                    .into_iter()
                    .chain(canon::diff(&server_media, &media))
                    .map(|diff| format!("converge mata-server vs mata {d}: {diff}")),
            );
            failures.extend(
                canon::diff(&server_layer, &layer_rows(&dev.col)?)
                    .into_iter()
                    .map(|diff| format!("converge layer mata-server vs mata {d}: {diff}")),
            );
        }
    }

    let primary = match primary {
        Primary::Upstream => "upstream",
        Primary::Mata => "mata",
    };
    let kind = if injecting {
        ", injecting"
    } else if schema {
        ", schema"
    } else {
        ""
    };
    let failures = failures
        .into_iter()
        .map(|f| format!("seed {seed} (primary {primary}{kind}): {f}"))
        .collect();
    let _ = std::fs::write(work.join("script.log"), log.join("\n") + "\n");
    if let Ok(bytes) = mata_core::export_sqlite_bytes(&devs[0].col) {
        let _ = std::fs::write(work.join("mata-client.anki2"), bytes);
    }
    let _ = std::fs::write(work.join("exchanges.log"), lockstep.trace.join("\n") + "\n");
    Ok(SeedReport {
        failures,
        exchanges,
    })
}

/// Every synced Mata layer table's rows, by natural key; `lusn` and rowids are each
/// side's own bookkeeping.
fn layer_rows(col: &Collection) -> Result<Value, String> {
    let conn = col.anki_connection();
    let mut out = serde_json::Map::new();
    for table in replicate::synced_tables() {
        let sql = format!(
            "SELECT {} FROM mata.{} ORDER BY {}",
            table.columns.join(", "),
            table.table,
            table.key.join(", ")
        );
        let mut stmt = conn.prepare(&sql).map_err(|e| format!("{sql}: {e}"))?;
        let rows = stmt
            .query_map([], |r| {
                (0..table.columns.len())
                    .map(|i| {
                        Ok(match r.get_ref(i)? {
                            rusqlite::types::ValueRef::Null => Value::Null,
                            rusqlite::types::ValueRef::Integer(v) => Value::from(v),
                            rusqlite::types::ValueRef::Real(v) => Value::from(v),
                            rusqlite::types::ValueRef::Text(v) => {
                                Value::from(String::from_utf8_lossy(v).into_owned())
                            }
                            rusqlite::types::ValueRef::Blob(v) => {
                                Value::from(base64::engine::general_purpose::STANDARD.encode(v))
                            }
                        })
                    })
                    .collect::<Result<Vec<Value>, rusqlite::Error>>()
            })
            .map_err(|e| format!("{sql}: {e}"))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("{sql}: {e}"))?;
        out.insert(
            table.table.to_string(),
            Value::from(rows.into_iter().map(Value::from).collect::<Vec<_>>()),
        );
    }
    Ok(Value::Object(out))
}

pub fn sync() -> SuiteResult {
    let env = OracleEnv::locate()?;
    let divergences = Divergences::load(SUITE)?;
    let mut failures = Vec::new();
    let mut exchanges = 0;
    for seed in 0..GATE_SEEDS {
        let report = run_seed(&env, seed, Fault::None)?;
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
    let report = run_seed(&env, seed, Fault::None)?;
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

/// Mata devices that skip the layer exchange after their syncs leave each other's layer
/// rows behind: the schema seeds' convergence check must notice.
pub fn canary_layer(env: &OracleEnv) -> Result<(), String> {
    for n in 0..CANARY_SCHEMA_SEEDS {
        let seed = n * SCHEMA_SEEDS + SCHEMA_SEED;
        let report = run_seed(env, seed, Fault::SkipLayerAfterSync)?;
        if report.failures.iter().any(|f| f.contains("converge layer")) {
            return Ok(());
        }
    }
    Err("Mata devices that skipped their layer exchanges went unnoticed".to_string())
}

/// Schema seeds the layer canary tries; each is a full oracle run.
const CANARY_SCHEMA_SEEDS: u64 = 4;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oracle::tee::Sent;

    fn exchange(path: &str, origin: Origin, status: u16) -> Exchange {
        Exchange {
            seq: 1,
            origin,
            sent: Sent {
                path: path.to_string(),
                header: None,
                body: Vec::new(),
            },
            upstream: None,
            mata: Ok(http::Response {
                status,
                headers: Vec::new(),
                body: Vec::new(),
            }),
        }
    }

    fn failures(ex: &Exchange) -> Vec<String> {
        let mut lockstep = Lockstep::new(std::env::temp_dir(), false);
        let mut out = Vec::new();
        lockstep.check_mata_only(ex, &mut out);
        out
    }

    #[test]
    fn mata_only_requests_are_checked_on_their_own() {
        let path = SyncEndpoint::Layer.path();
        assert!(failures(&exchange(path, Origin::Client, 200)).is_empty());
        assert!(failures(&exchange(path, Origin::Injected, 400)).is_empty());
        assert_eq!(
            failures(&exchange(path, Origin::Client, 400)).len(),
            1,
            "a device's own request refused"
        );
        assert_eq!(
            failures(&exchange(path, Origin::Injected, 500)).len(),
            1,
            "a mutation broke the server"
        );
    }

    /// Issue #69: upstream's folder still holds `fuzz_1.png`, deleted by Mata and by
    /// upstream's own media DB; only a file upstream tracks and Mata lacks is a finding.
    #[test]
    fn only_untracked_upstream_media_mata_lacks_is_set_aside() -> Result<(), String> {
        let mmedia = json!({"kept.txt": "a2VwdA==", "both.png": "Ym90aA=="});
        let mut umedia = json!({
            "kept.txt": "a2VwdA==",
            "both.png": "Ym90aA==",
            "fuzz_1.png": "wolQTkcgNjE5ODI=",
            "tracked.mp3": "dHJhY2tlZA==",
        });
        let tracked: BTreeSet<String> = ["kept.txt", "tracked.mp3"].map(String::from).into();
        let orphans = without_upstream_orphans(&mut umedia, &mmedia, &tracked);
        if orphans != ["fuzz_1.png"] {
            return Err(format!("set aside {orphans:?}"));
        }
        let left = canon::diff(&mmedia, &umedia);
        if left.len() != 1 || !left[0].starts_with("tracked.mp3") {
            return Err(format!("left {left:?}"));
        }
        Ok(())
    }
}
