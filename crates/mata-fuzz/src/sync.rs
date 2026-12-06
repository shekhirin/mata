//! Sync v11 + Media Sync replay: real client/server sessions over the in-memory server,
//! every message checked against upstream Anki's wire shapes, then seeded request
//! mutations after which the server must still converge with every device.

use std::fmt::Write as _;

use mata_core::{
    Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore, NewNote, Rng,
};
use mata_sync::client::{ClientError, ClientMediaState, SyncClient, SyncTransport, TransportError};
use mata_sync::framing::{decode_body, encode_body};
use mata_sync::memory::InMemorySyncServer;
use mata_sync::{SyncEndpoint, SyncHeader, SyncRequest, SyncResponse};
use serde_json::Value;

use crate::core::seeded_collection;
use crate::harness::{SuiteResult, guard, mutate_bytes, mutate_json, pass, pick};

const BASE_MS: i64 = 1_700_000_000_000;
const STEP_MS: i64 = 60_000;
const SESSIONS: u64 = 4;
const MUTATIONS_PER_SESSION: u64 = 96;
const FRAME_MUTATIONS: u64 = 300;
const USER: &str = "fuzz";
const PASSWORD: &str = "fuzz-password";
const CLIENT_VERSION: &str = "mata-fuzz";

const SHAPES: &str = include_str!("../corpus/sync_shapes.json");

type Exchange = (SyncRequest, SyncResponse);

struct Recorder<'a> {
    server: &'a mut InMemorySyncServer,
    log: &'a mut Vec<Exchange>,
}

impl SyncTransport for Recorder<'_> {
    fn send(&mut self, request: SyncRequest) -> Result<SyncResponse, TransportError> {
        let response = self.server.handle(request.clone());
        self.log.push((request, response.clone()));
        Ok(response)
    }
}

fn e<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> String + '_ {
    move |err| format!("{what}: {err}")
}

struct Device {
    col: Collection,
    media: InMemoryMediaStore,
    media_state: ClientMediaState,
    client: Option<SyncClient>,
    rng: DeterministicRng,
    notetype_id: i64,
}

struct Session {
    clock: DeterministicClock,
    server: InMemorySyncServer,
    devices: [Device; 2],
    log: Vec<Exchange>,
}

impl Session {
    fn new(seed: u64) -> Result<Self, String> {
        let clock = DeterministicClock::new(BASE_MS);
        let mut server = InMemorySyncServer::new(clock.clone(), seed ^ 0x5e5e, 1);
        server.add_user(USER, PASSWORD).map_err(e("add user"))?;
        let (col_a, media_a, _) = seeded_collection(seed)?;
        let notetype_id = col_a
            .get_notetype_by_name("Basic")
            .map_err(e("notetype"))?
            .ok_or("no Basic notetype")?
            .id;
        let device = |col, media, salt: u64| Device {
            col,
            media,
            media_state: ClientMediaState::default(),
            client: None,
            rng: DeterministicRng::from_seed(seed.wrapping_mul(7) ^ salt),
            notetype_id,
        };
        let col_b = Collection::open_in_memory(&clock).map_err(e("open b"))?;
        Ok(Self {
            clock,
            server,
            devices: [
                device(col_a, media_a, 1),
                device(col_b, InMemoryMediaStore::new(), 2),
            ],
            log: Vec::new(),
        })
    }

    fn tick(&mut self) {
        self.clock.advance_ms(STEP_MS);
        self.server.clock = self.clock.clone();
    }

    fn run(&mut self, idx: usize, what: &str, op: Op) -> Result<(), String> {
        self.tick();
        let clock = self.clock.clone();
        let Self {
            server,
            devices,
            log,
            ..
        } = self;
        let mut net = Recorder { server, log };
        let dev = &mut devices[idx];
        let outcome = (|| -> Result<(), ClientError> {
            match op {
                Op::Login => {
                    dev.client = Some(SyncClient::login(&mut net, USER, PASSWORD, CLIENT_VERSION)?);
                    Ok(())
                }
                Op::Upload => client(dev)?.full_upload(&mut net, &mut dev.col, &clock),
                Op::Download => client(dev)?.full_download(&mut net, &mut dev.col),
                Op::Sync => match client(dev)?.sync(&mut net, &mut dev.col, &clock, &mut dev.rng) {
                    // A mutated request may legitimately have changed the server schema
                    // (e.g. a notetype's field count); the server copy is authoritative.
                    Err(ClientError::FullSyncRequired { .. }) => {
                        client(dev)?.full_download(&mut net, &mut dev.col)
                    }
                    other => other.map(|_| ()),
                },
                Op::Media => {
                    client(dev)?.sync_media(&mut net, &mut dev.media, &mut dev.media_state)
                }
            }
        })();
        outcome.map_err(|err| format!("device {idx} {what}: {err}"))
    }

    fn edit(&mut self, idx: usize, word: &str) -> Result<(), String> {
        self.tick();
        let clock = self.clock.clone();
        let dev = &mut self.devices[idx];
        let fields = vec![word.to_string(), format!("device {idx}")];
        let tags = vec![format!("d{idx}")];
        dev.col
            .add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: dev.notetype_id,
                    fields: &fields,
                    tags: &tags,
                    allow_duplicate: true,
                },
                &clock,
                &mut dev.rng,
            )
            .map_err(e("add note"))?;
        let ids: Vec<i64> = {
            let conn = dev.col.anki_connection();
            let mut stmt = conn
                .prepare("SELECT id FROM notes ORDER BY id")
                .map_err(e("ids"))?;
            let rows = stmt.query_map([], |r| r.get(0)).map_err(e("ids"))?;
            rows.collect::<Result<_, _>>().map_err(e("ids"))?
        };
        if let Some(&first) = ids.first() {
            dev.col
                .update_note_fields(
                    first,
                    &[format!("{word}-edit"), "edited".to_string()],
                    &clock,
                )
                .map_err(e("edit"))?;
        }
        if ids.len() > 3 {
            let victim = ids[pick(&mut dev.rng, ids.len())];
            dev.col
                .delete_notes(&[victim], &clock)
                .map_err(e("delete"))?;
        }
        let media_name = format!("d{idx}_{word}.mp3");
        dev.media
            .put_media(&media_name, word.as_bytes())
            .map_err(e("media"))?;
        Ok(())
    }

    /// Full upload from A, full download to B, edits on both, incremental syncs and
    /// media syncs until both devices and the server agree.
    fn script(&mut self) -> Result<(), String> {
        for idx in 0..2 {
            self.run(idx, "login", Op::Login)?;
        }
        self.run(0, "full upload", Op::Upload)?;
        self.run(1, "full download", Op::Download)?;
        self.edit(0, "alpha")?;
        self.edit(1, "beta")?;
        self.converge()
    }

    fn converge(&mut self) -> Result<(), String> {
        for _ in 0..2 {
            for idx in 0..2 {
                self.run(idx, "sync", Op::Sync)?;
                self.run(idx, "media sync", Op::Media)?;
            }
        }
        let server_user = self
            .server
            .users
            .get(USER)
            .ok_or("server has no user collection")?;
        let want = fingerprint(&server_user.col)?;
        let want_media = media_fingerprint(&server_user.media)?;
        for (idx, dev) in self.devices.iter().enumerate() {
            if fingerprint(&dev.col)? != want {
                return Err(format!("device {idx} diverged from the server"));
            }
            if media_fingerprint(&dev.media)? != want_media {
                return Err(format!("device {idx} media diverged from the server"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Op {
    Login,
    Upload,
    Download,
    Sync,
    Media,
}

fn client(dev: &Device) -> Result<SyncClient, ClientError> {
    dev.client
        .as_ref()
        .map(|c| SyncClient::from_host_key(c.host_key(), CLIENT_VERSION))
        .ok_or(ClientError::MediaSanityFailed)
}

fn fingerprint(col: &Collection) -> Result<String, String> {
    let conn = col.anki_connection();
    let mut out = String::new();
    for sql in [
        "SELECT id || ':' || guid || ':' || mid || ':' || flds || ':' || tags FROM notes ORDER BY id",
        "SELECT id || ':' || nid || ':' || did || ':' || ord || ':' || queue || ':' || due || ':' || ivl FROM cards ORDER BY id",
        "SELECT id || ':' || cid || ':' || ease FROM revlog ORDER BY id",
        "SELECT id || ':' || name FROM decks ORDER BY id",
        "SELECT id || ':' || name FROM notetypes ORDER BY id",
    ] {
        let mut stmt = conn.prepare(sql).map_err(e("fingerprint"))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(e("fingerprint"))?;
        for row in rows {
            let _ = write!(out, "{};", row.map_err(e("fingerprint"))?);
        }
        out.push('|');
    }
    Ok(out)
}

fn media_fingerprint(store: &dyn MediaStore) -> Result<String, String> {
    let mut out = String::new();
    for name in store.list_media().map_err(e("media"))? {
        let data = store
            .get_media(&name)
            .map_err(e("media"))?
            .unwrap_or_default();
        let _ = write!(out, "{name}={};", String::from_utf8_lossy(&data));
    }
    Ok(out)
}

struct Shapes {
    doc: Value,
}

impl Shapes {
    fn load() -> Result<Self, String> {
        Ok(Self {
            doc: serde_json::from_str(SHAPES).map_err(e("sync_shapes.json"))?,
        })
    }

    fn tuple_len(&self, name: &str) -> Option<usize> {
        self.doc["tuples"][name]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
    }

    fn check_tuples(&self, what: &str, key: &str, value: &Value) -> Result<(), String> {
        let Some(len) = self.tuple_len(key) else {
            return Ok(());
        };
        for item in value.as_array().into_iter().flatten() {
            if item.as_array().map(Vec::len) != Some(len) {
                return Err(format!(
                    "{what}: `{key}` entry is not a {len}-tuple: {item}"
                ));
            }
        }
        Ok(())
    }

    /// Object keys against the spec, recursing into nested objects, then the positional
    /// tuples upstream serializes with `Serialize_tuple`.
    fn check(&self, what: &str, spec: &Value, value: &Value) -> Result<(), String> {
        let obj = value
            .as_object()
            .ok_or_else(|| format!("{what}: expected a JSON object, got {value}"))?;
        let names = |k: &str| -> Vec<&str> {
            spec[k]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        };
        let required = names("required");
        let optional = names("optional");
        for key in &required {
            if !obj.contains_key(*key) {
                return Err(format!("{what}: missing `{key}` (upstream requires it)"));
            }
        }
        for key in obj.keys() {
            if !required.contains(&key.as_str()) && !optional.contains(&key.as_str()) {
                return Err(format!(
                    "{what}: unexpected key `{key}` (not in upstream's message)"
                ));
            }
        }
        if let Some(nested) = spec["objects"].as_object() {
            for (key, sub) in nested {
                if let Some(child) = obj.get(key) {
                    self.check(&format!("{what}.{key}"), sub, child)?;
                }
            }
        }
        // Chunks (which carry `done`) hold positional rows; graves hold bare id lists.
        for key in ["notes", "cards", "revlog"] {
            if let Some(v) = obj.get(key).filter(|_| obj.contains_key("done")) {
                self.check_tuples(what, key, v)?;
            }
        }
        // Only `UnchunkedChanges` (which carries `models`) sends decks as a pair;
        // graves carry `decks` as a plain id list.
        if let Some(decks) = obj.get("decks")
            && obj.contains_key("models")
            && decks.is_array()
            && decks.as_array().map(Vec::len) != self.tuple_len("decks_and_config")
        {
            return Err(format!("{what}: `decks` is not a [decks, config] pair"));
        }
        if let Some(client) = obj.get("client") {
            self.check_sanity_counts(what, client)?;
        }
        Ok(())
    }

    fn check_sanity_counts(&self, what: &str, counts: &Value) -> Result<(), String> {
        let items = counts.as_array();
        let due = items.and_then(|a| a.first()).and_then(Value::as_array);
        if items.map(Vec::len) != self.tuple_len("sanity_counts")
            || due.map(Vec::len) != self.tuple_len("due_counts")
        {
            return Err(format!(
                "{what}: sanity counts are not upstream's tuple: {counts}"
            ));
        }
        Ok(())
    }

    fn check_exchange(&self, (request, response): &Exchange) -> Result<bool, String> {
        let path = request.endpoint.path();
        let what = format!("{path} request");
        let mut checked = false;
        if let Some(spec) = self.doc["requests"].get(path) {
            let body =
                decode_body(&request.body, request.endpoint.body_bytes_max()).map_err(e(&what))?;
            let value: Value = serde_json::from_slice(&body).map_err(e(&what))?;
            self.check(&what, spec, &value)?;
            checked = true;
        }
        if response.status != 200 {
            return Err(format!(
                "{path}: scripted session got HTTP {}",
                response.status
            ));
        }
        let what = format!("{path} response");
        let payload = response
            .payload(
                request
                    .endpoint
                    .body_bytes_max()
                    .max(mata_sync::SYNC_DB_BYTES_MAX),
            )
            .map_err(e(&what))?;
        if let Some(spec) = self.doc["responses"].get(path) {
            let value: Value = serde_json::from_slice(&payload).map_err(e(&what))?;
            self.check(&what, spec, &value)?;
            if request.endpoint == SyncEndpoint::MediaChanges {
                self.check_tuples(&what, "media_change", &value["data"])?;
            }
            if let Some(c) = value.get("c").filter(|c| !c.is_null()) {
                self.check_sanity_counts(&what, c)?;
            }
            checked = true;
        }
        if request.endpoint == SyncEndpoint::Finish {
            let value: Value = serde_json::from_slice(&payload).map_err(e(&what))?;
            if !value.is_i64() {
                return Err(format!(
                    "{what}: finish must return the new mtime, got {value}"
                ));
            }
            checked = true;
        }
        Ok(checked)
    }
}

/// Every message of scripted sessions must match upstream's shapes, and devices must
/// converge with the server.
pub fn session_shapes() -> SuiteResult {
    let shapes = Shapes::load()?;
    let mut checked = 0u64;
    for seed in 0..SESSIONS {
        let mut session = Session::new(seed)?;
        guard("session", || session.script())?.map_err(|err| format!("seed {seed}: {err}"))?;
        for exchange in &session.log {
            if shapes
                .check_exchange(exchange)
                .map_err(|err| format!("seed {seed}: {err}"))?
            {
                checked += 1;
            }
        }
    }
    pass(
        checked,
        "messages matched upstream shapes; all sessions converged",
    )
}

fn mutate_request(rng: &mut DeterministicRng, original: &SyncRequest) -> SyncRequest {
    let mut req = original.clone();
    match pick(rng, 8) {
        0 => req.header = None,
        1 => {
            if let Some(h) = &mut req.header {
                h.host_key = format!("{}x", h.host_key);
            }
        }
        2 => {
            if let Some(h) = &mut req.header {
                h.session_key = format!("stale-{}", rng.next_u64());
            }
        }
        3 | 4 => req.body = mutate_bytes(rng, &req.body),
        _ => {
            let decoded = decode_body(&req.body, req.endpoint.body_bytes_max())
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
            if let Some(value) = decoded {
                let mutated = mutate_json(rng, &value);
                if let Ok(body) = serde_json::to_vec(&mutated)
                    .map_err(|_| ())
                    .and_then(|b| encode_body(&b).map_err(|_| ()))
                {
                    req.body = body;
                }
            } else {
                req.body = mutate_bytes(rng, &req.body);
            }
        }
    }
    req
}

/// Replays mutated copies of recorded session requests (bodies, JSON, headers, stale
/// session keys) straight at the server, then requires both devices to converge with
/// it again on a clean network: no malformed request may panic or wedge sync.
pub fn request_mutations() -> SuiteResult {
    let mut cases = 0u64;
    let mut statuses = std::collections::BTreeMap::<u16, u64>::new();
    for seed in 0..SESSIONS {
        let mut session = Session::new(seed)?;
        guard("session", || session.script())?.map_err(|err| format!("seed {seed}: {err}"))?;
        let recorded: Vec<SyncRequest> = session
            .log
            .iter()
            .map(|(req, _)| req.clone())
            .filter(|req| !matches!(req.endpoint, SyncEndpoint::Upload | SyncEndpoint::Download))
            .collect();
        let mut rng = DeterministicRng::from_seed(seed ^ 0x5f22);
        for m in 0..MUTATIONS_PER_SESSION {
            let original = &recorded[pick(&mut rng, recorded.len())];
            let mutated = mutate_request(&mut rng, original);
            let what = format!("seed {seed} mutation {m} ({})", mutated.endpoint.path());
            let response = guard(&what, || session.server.handle(mutated))?;
            *statuses.entry(response.status).or_default() += 1;
            cases += 1;
        }
        session.edit(0, "gamma")?;
        guard("converge", || session.converge())?
            .map_err(|err| format!("seed {seed}: after mutations: {err}"))?;
    }
    let summary = statuses
        .iter()
        .map(|(s, n)| format!("{s}x{n}"))
        .collect::<Vec<_>>()
        .join(" ");
    pass(cases, format!("statuses {summary}; devices re-converged"))
}

/// zstd framing and `anki-sync` header parsing under truncation and corruption.
pub fn frame_mutations() -> SuiteResult {
    let mut rng = DeterministicRng::from_seed(0xf4a3);
    let samples: [&[u8]; 3] = [
        br#"{"v":11,"cv":"mata-fuzz"}"#,
        br#"{"minUsn":0,"lnewer":true,"graves":null}"#,
        br#"{"chunk":{"done":true,"notes":[[1,"g",1,1,1,"","a\u001fb","","",0,""]]}}"#,
    ];
    for case in 0..FRAME_MUTATIONS {
        let sample = samples[case as usize % samples.len()];
        let frame = encode_body(sample).map_err(e("encode"))?;
        let what = format!("frame mutation {case}");
        if decode_body(&frame, 1 << 20).map_err(e(&what))? != sample {
            return Err(format!("{what}: clean frame did not round-trip"));
        }
        let mutated = mutate_bytes(&mut rng, &frame);
        guard(&what, || decode_body(&mutated, 1 << 20))?.ok();
        let header = String::from_utf8_lossy(&mutate_bytes(
            &mut rng,
            br#"{"v":11,"k":"key","c":"cv","s":"sk"}"#,
        ))
        .into_owned();
        guard(&what, || SyncHeader::parse(&header))?.ok();
    }
    pass(FRAME_MUTATIONS, "zstd frames and anki-sync headers")
}

/// `--check-sync FILE`: decodes the file as a sync body and sends it to every endpoint
/// of a logged-in in-memory server.
pub fn check_file(bytes: &[u8]) -> Result<String, String> {
    let clock = DeterministicClock::new(BASE_MS);
    let mut server = InMemorySyncServer::new(clock, 7, 1);
    server.add_user(USER, PASSWORD).map_err(e("add user"))?;
    let client =
        SyncClient::login(&mut server, USER, PASSWORD, CLIENT_VERSION).map_err(e("login"))?;
    let decoded = guard("decode", || {
        decode_body(bytes, mata_sync::SYNC_DB_BYTES_MAX)
    })?;
    let mut rejected = 0;
    for endpoint in SyncEndpoint::ALL {
        let request = SyncRequest {
            endpoint,
            header: Some(SyncHeader::new(client.host_key(), CLIENT_VERSION, "check")),
            body: bytes.to_vec(),
        };
        let response = guard(endpoint.path(), || server.handle(request))?;
        if response.status != 200 {
            rejected += 1;
        }
    }
    Ok(format!(
        "body {}; {rejected}/{} endpoints rejected it",
        if decoded.is_ok() {
            "decodes"
        } else {
            "is not a valid zstd frame"
        },
        SyncEndpoint::ALL.len()
    ))
}
