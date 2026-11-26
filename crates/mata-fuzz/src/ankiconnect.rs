//! AnkiConnect replay: the Yomitan and Hoshi Reader request corpora (shared with the
//! E2E suite) and Mata's expected-response vectors, replayed through the deterministic
//! dispatcher, plus seeded request mutations.

use mata_ankiconnect::{
    AnkiConnectConfig, AnkiConnectContext, AnkiConnectDispatcher, AnkiConnectResponse,
    MockMediaSourceFetcher,
};
use mata_core::{Collection, DeterministicClock, DeterministicRng, InMemoryMediaStore, MediaStore};
use serde_json::{Value, json};

use crate::harness::{SuiteResult, guard, mutate_bytes, mutate_json, pass};

const BASE_MS: i64 = 1_700_000_000_000;
const JSON_MUTATIONS: u64 = 600;
const BYTE_MUTATIONS: u64 = 300;

const YOMITAN: &str = include_str!("../../../e2e/fixtures/ankiconnect/yomitan_corpus.json");
const HOSHI: &str = include_str!("../../../e2e/fixtures/ankiconnect/hoshi_reader_corpus.json");
const EXPECTED: &str = include_str!("../corpus/ankiconnect_expected.json");

/// A dispatcher over a fresh collection, provisioned the way `mata-server` provisions a
/// new AnkiConnect user (stock notetypes). URL media sources are unreachable by design.
pub struct World {
    col: Collection,
    media: InMemoryMediaStore,
    clock: DeterministicClock,
    rng: DeterministicRng,
    fetcher: MockMediaSourceFetcher,
    config: AnkiConnectConfig,
}

impl World {
    pub fn new(seed: u64) -> Result<Self, String> {
        let clock = DeterministicClock::new(BASE_MS);
        let mut col = Collection::open_in_memory(&clock).map_err(|e| format!("open: {e}"))?;
        col.add_stock_notetypes(&clock)
            .map_err(|e| format!("stock notetypes: {e}"))?;
        Ok(Self {
            col,
            media: InMemoryMediaStore::new(),
            clock,
            rng: DeterministicRng::from_seed(seed),
            fetcher: MockMediaSourceFetcher::new(),
            config: AnkiConnectConfig::default(),
        })
    }

    /// Dispatches raw request bytes exactly as the HTTP server does.
    pub fn call_bytes(&mut self, raw: &[u8], origin: Option<&str>) -> AnkiConnectResponse {
        self.clock.advance_ms(1_000);
        let mut ctx = AnkiConnectContext {
            col: &mut self.col,
            media: &mut self.media,
            clock: &self.clock,
            rng: &mut self.rng,
            fetcher: &self.fetcher,
            gui_hooks: None,
            sync_trigger: None,
            config: &self.config,
        };
        AnkiConnectDispatcher::dispatch_bytes(&mut ctx, raw, origin)
    }

    pub fn call(
        &mut self,
        request: &Value,
        origin: Option<&str>,
    ) -> Result<AnkiConnectResponse, String> {
        let raw = serde_json::to_vec(request).map_err(|e| format!("encode request: {e}"))?;
        guard("dispatch", || self.call_bytes(&raw, origin))
    }

    fn ok(&mut self, what: &str, request: Value) -> Result<Value, String> {
        let resp = self.call(&request, None)?;
        match resp.error {
            None => Ok(resp.result),
            Some(err) => Err(format!("{what}: {err}")),
        }
    }
}

fn lapis_model(fields: &[String]) -> Value {
    json!({
        "action": "createModel",
        "version": 6,
        "params": {
            "modelName": "Lapis",
            "inOrderFields": fields,
            "cardTemplates": [{"Name": "Mining", "Front": "{{Expression}}", "Back": "{{FrontSide}}<hr>{{Glossary}}"}],
        }
    })
}

/// A response must be the AnkiConnect envelope: exactly `result` and `error`, with a
/// null result whenever there is an error.
fn check_envelope(what: &str, resp: &AnkiConnectResponse) -> Result<(), String> {
    let value = serde_json::to_value(resp).map_err(|e| format!("{what}: encode response: {e}"))?;
    let keys: Vec<&String> = value
        .as_object()
        .map(|m| m.keys().collect())
        .unwrap_or_default();
    if keys != ["error", "result"] {
        return Err(format!(
            "{what}: response keys {keys:?}, expected [error, result]"
        ));
    }
    if resp.error.is_some() && !resp.result.is_null() {
        return Err(format!("{what}: error response carries a non-null result"));
    }
    Ok(())
}

fn contains_all(result: &Value, wanted: &Value) -> bool {
    let (Some(have), Some(want)) = (result.as_array(), wanted.as_array()) else {
        return false;
    };
    want.iter().all(|w| have.contains(w))
}

fn object_subset(result: &Value, wanted: &Value) -> bool {
    let (Some(have), Some(want)) = (result.as_object(), wanted.as_object()) else {
        return false;
    };
    want.iter().all(|(k, v)| have.get(k) == Some(v))
}

/// Replays the Yomitan corpus with the expectations it carries.
pub fn yomitan() -> SuiteResult {
    let corpus: Value =
        serde_json::from_str(YOMITAN).map_err(|e| format!("yomitan corpus: {e}"))?;
    let origin = corpus["origin"].as_str();
    let fields: Vec<String> = corpus["model_fields"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let mut world = World::new(1)?;
    world.ok("create Lapis", lapis_model(&fields))?;
    let steps = corpus["steps"].as_array().ok_or("yomitan corpus: steps")?;
    let (mut replayed, mut http_only) = (0u64, 0u64);
    for step in steps {
        let id = step["id"].as_str().unwrap_or("?");
        let Some(action) = step["action"].as_str() else {
            // CORS/PNA preflights exercise the HTTP layer, not the dispatcher.
            http_only += 1;
            continue;
        };
        let request =
            json!({"action": action, "version": step["version"], "params": step["params"]});
        let resp = world.call(&request, origin)?;
        check_envelope(id, &resp)?;
        let fail = |why: &str| Err(format!("yomitan step `{id}`: {why}; got {resp:?}"));
        let ok = resp.error.is_none();
        if step["expect_ok"].as_bool() != Some(ok) {
            return fail("unexpected success/error");
        }
        let r = &resp.result;
        if let Some(want) = step.get("expect_result_equals")
            && r != want
        {
            return fail("result differs");
        }
        if let Some(want) = step.get("expect_contains")
            && !contains_all(r, want)
        {
            return fail("result misses expected entries");
        }
        if let Some(want) = step.get("expect_result_fields")
            && !object_subset(r, want)
        {
            return fail("result fields differ");
        }
        if step["expect_result_type"].as_str() == Some("int") && !r.is_i64() {
            return fail("result is not an integer");
        }
        if let Some(n) = step["expect_multi_len"].as_u64() {
            let items = r.as_array().map(Vec::len).unwrap_or(0) as u64;
            let all_ok = r
                .as_array()
                .is_some_and(|a| a.iter().all(|i| i["error"].is_null()));
            if items != n || !all_ok {
                return fail("multi sub-results");
            }
        }
        if let Some(n) = step["expect_min_len"].as_u64()
            && (r.as_array().map(Vec::len).unwrap_or(0) as u64) < n
        {
            return fail("too few results");
        }
        if let Some(sub) = step["expect_error_substr"].as_str()
            && !resp
                .error
                .as_deref()
                .unwrap_or("")
                .to_lowercase()
                .contains(sub)
        {
            return fail("error text");
        }
        replayed += 1;
    }
    pass(
        replayed,
        format!("dispatcher steps, {http_only} HTTP-only skipped"),
    )
}

/// Replays the Hoshi Reader EPUB mining corpus: nested decks, notes with audio and
/// picture attachments, media round trips and `checkChildren` duplicate scoping.
pub fn hoshi() -> SuiteResult {
    let corpus: Value = serde_json::from_str(HOSHI).map_err(|e| format!("hoshi corpus: {e}"))?;
    let origin = corpus["origin"].as_str();
    let child = corpus["child_deck"].as_str().ok_or("hoshi: child_deck")?;
    let notes = corpus["notes"].as_array().ok_or("hoshi: notes")?;
    let fields: Vec<String> = [
        "Expression",
        "ExpressionReading",
        "ExpressionFurigana",
        "Sentence",
        "Glossary",
        "WordAudio",
        "Picture",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let mut world = World::new(2)?;
    world.ok("create Lapis", lapis_model(&fields))?;
    world.ok(
        "create deck",
        json!({"action": "createDeck", "version": 6, "params": {"deck": child}}),
    )?;
    let mut cases = 0u64;
    for note in notes {
        let text = |k: &str| note[k].as_str().unwrap_or_default().to_string();
        let mut note_fields = serde_json::Map::new();
        for k in [
            "Expression",
            "ExpressionReading",
            "ExpressionFurigana",
            "Sentence",
            "Glossary",
        ] {
            note_fields.insert(k.to_string(), json!(text(k)));
        }
        let audio_name = text("word_audio_name");
        let picture_name = text("picture_name");
        let request = json!({"action": "addNote", "version": 6, "params": {"note": {
            "deckName": child, "modelName": "Lapis", "fields": note_fields, "tags": note["tags"],
            "audio": [{"data": note["word_audio_b64"], "filename": audio_name, "fields": ["WordAudio"]}],
            "picture": [{"data": note["picture_b64"], "filename": picture_name, "fields": ["Picture"]}],
        }}});
        let resp = world.call(&request, origin)?;
        check_envelope("hoshi addNote", &resp)?;
        let note_id = resp
            .result
            .as_i64()
            .ok_or_else(|| format!("hoshi addNote {}: {:?}", text("Expression"), resp.error))?;
        let info = world.ok(
            "notesInfo",
            json!({"action": "notesInfo", "version": 6, "params": {"notes": [note_id]}}),
        )?;
        let got = &info[0]["fields"];
        if got["Expression"]["value"] != json!(text("Expression"))
            || !got["WordAudio"]["value"]
                .as_str()
                .unwrap_or_default()
                .contains(&format!("[sound:{audio_name}]"))
            || !got["Picture"]["value"]
                .as_str()
                .unwrap_or_default()
                .contains(&picture_name)
        {
            return Err(format!("hoshi notesInfo for {}: {got}", text("Expression")));
        }
        let stored = world.ok(
            "retrieveMediaFile",
            json!({"action": "retrieveMediaFile", "version": 6, "params": {"filename": audio_name}}),
        )?;
        if stored != note["word_audio_b64"] {
            return Err(format!("hoshi media {audio_name} did not round-trip"));
        }
        cases += 1;
    }
    let first = notes.first().ok_or("hoshi: no notes")?;
    for check in corpus["duplicate_scope_checks"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let request = json!({"action": "canAddNotesWithErrorDetail", "version": 6, "params": {"notes": [{
            "deckName": check["deckName"], "modelName": "Lapis",
            "fields": {"Expression": first["Expression"], "Glossary": "dup"},
            "options": {"allowDuplicate": false, "duplicateScope": "deck",
                "duplicateScopeOptions": {"deckName": check["deckName"], "checkChildren": check["checkChildren"]}},
        }]}});
        let result = world.ok("canAddNotesWithErrorDetail", request)?;
        if result[0]["canAdd"] != check["expect_can_add"] {
            return Err(format!(
                "hoshi duplicate scope `{}`: got {result}",
                check["desc"]
            ));
        }
        cases += 1;
    }
    let names = world.ok(
        "getMediaFilesNames",
        json!({"action": "getMediaFilesNames", "version": 6, "params": {"pattern": "hoshi_*"}}),
    )?;
    let expected_media = notes.len() * 2;
    if names.as_array().map(Vec::len) != Some(expected_media) {
        return Err(format!("hoshi media listing: {names}"));
    }
    if world.media.list_media().map(|m| m.len()).unwrap_or(0) != expected_media {
        return Err("hoshi media store count".to_string());
    }
    pass(cases + 1, "notes, duplicate scopes, media listing")
}

/// Mata's expected responses for a scripted session (`corpus/ankiconnect_expected.json`).
pub fn expected_responses() -> SuiteResult {
    let corpus: Value =
        serde_json::from_str(EXPECTED).map_err(|e| format!("expected corpus: {e}"))?;
    let mut world = World::new(3)?;
    let steps = corpus["steps"].as_array().ok_or("expected corpus: steps")?;
    for (idx, step) in steps.iter().enumerate() {
        let name = step["name"].as_str().unwrap_or("?");
        let resp = world.call(&step["request"], step["origin"].as_str())?;
        check_envelope(name, &resp)?;
        let fail = |why: &str| Err(format!("step {idx} `{name}`: {why}; got {resp:?}"));
        if let Some(want) = step.get("result")
            && (resp.error.is_some() || &resp.result != want)
        {
            return fail("result");
        }
        if let Some(want) = step.get("result_sorted") {
            let mut have = resp.result.as_array().cloned().unwrap_or_default();
            have.sort_by_key(|v| v.to_string());
            let mut want = want.as_array().cloned().unwrap_or_default();
            want.sort_by_key(|v| v.to_string());
            if resp.error.is_some() || have != want {
                return fail("sorted result");
            }
        }
        if let Some(n) = step["result_len"].as_u64()
            && (resp.error.is_some() || resp.result.as_array().map(Vec::len) != Some(n as usize))
        {
            return fail("result length");
        }
        if let Some(sub) = step["error_contains"].as_str()
            && !resp.error.as_deref().is_some_and(|e| e.contains(sub))
        {
            return fail("error text");
        }
    }
    pass(steps.len() as u64, "scripted requests")
}

fn corpus_requests() -> Result<Vec<Value>, String> {
    let yomitan: Value = serde_json::from_str(YOMITAN).map_err(|e| format!("yomitan: {e}"))?;
    let expected: Value = serde_json::from_str(EXPECTED).map_err(|e| format!("expected: {e}"))?;
    let mut out: Vec<Value> = yomitan["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["action"].is_string())
        .map(|s| json!({"action": s["action"], "version": s["version"], "params": s["params"]}))
        .collect();
    out.extend(
        expected["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| s["request"].clone()),
    );
    Ok(out)
}

/// Seeded JSON- and byte-level mutations of every corpus request: the dispatcher must
/// always answer with a well-formed envelope and never panic.
pub fn mutations() -> SuiteResult {
    let seeds = corpus_requests()?;
    let mut world = World::new(4)?;
    let fields: Vec<String> = ["Expression", "Glossary"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    world.ok("create Lapis", lapis_model(&fields))?;
    let mut rng = DeterministicRng::from_seed(0xac0f);
    let (mut ok, mut err) = (0u64, 0u64);
    for case in 0..JSON_MUTATIONS {
        let base = &seeds[case as usize % seeds.len()];
        let mutated = mutate_json(&mut rng, base);
        let what = format!("json mutation {case}");
        let resp = world.call(&mutated, Some("chrome-extension://fuzz"))?;
        check_envelope(&what, &resp)?;
        if resp.error.is_some() {
            err += 1
        } else {
            ok += 1
        }
    }
    for case in 0..BYTE_MUTATIONS {
        let base = serde_json::to_vec(&seeds[case as usize % seeds.len()])
            .map_err(|e| format!("encode: {e}"))?;
        let mutated = mutate_bytes(&mut rng, &base);
        let what = format!("byte mutation {case}");
        let resp = guard(&what, || world.call_bytes(&mutated, None))?;
        check_envelope(&what, &resp)?;
        if resp.error.is_some() {
            err += 1
        } else {
            ok += 1
        }
    }
    // The collection must still be sound after the barrage.
    mata_core::verify_schema_v18(world.col.anki_connection())
        .map_err(|e| format!("schema after mutations: {e}"))?;
    pass(
        JSON_MUTATIONS + BYTE_MUTATIONS,
        format!("{ok} accepted, {err} rejected"),
    )
}

/// `--check-ankiconnect FILE`: replays one request (or a JSON array of requests) from
/// disk; malformed input must be rejected through the envelope, never by panicking.
pub fn check_file(bytes: &[u8]) -> Result<String, String> {
    let mut world = World::new(5)?;
    let requests: Vec<Vec<u8>> = match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Array(items)) => items
            .iter()
            .map(|v| serde_json::to_vec(v).unwrap_or_default())
            .collect(),
        _ => vec![bytes.to_vec()],
    };
    let mut errors = 0;
    for (idx, raw) in requests.iter().enumerate() {
        let what = format!("request {idx}");
        let resp = guard(&what, || world.call_bytes(raw, None))?;
        check_envelope(&what, &resp)?;
        if resp.error.is_some() {
            errors += 1;
        }
    }
    Ok(format!(
        "{} request(s), {errors} rejected with an error envelope",
        requests.len()
    ))
}
