//! AnkiConnect against the real add-on: the same request script (Yomitan and Hoshi Reader
//! mining flows, scripted edge cases, seeded mutations) is sent over HTTP to `mata-server
//! --ankiconnect` and to AnkiConnect running inside real Anki desktop. Normalized
//! responses, CORS/PNA preflight headers and the resulting collections must match.
//!
//! `mata-fuzz --record` stores upstream's normalized responses in
//! `corpus/ankiconnect_upstream.json`, which the offline `ankiconnect/upstream-captures`
//! suite replays through Mata's dispatcher without any oracle.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use mata_core::DeterministicRng;
use serde_json::{Map, Value, json};

use crate::harness::{SuiteResult, mutate_json};
use crate::oracle::canon::{self, Divergences, Guids, Symbols};
use crate::oracle::{OracleEnv, http};

pub const CAPTURES_PATH: &str = "crates/mata-fuzz/corpus/ankiconnect_upstream.json";
const SCRIPTED: &str = include_str!("../../corpus/ankiconnect_script.json");
const MUTATIONS: u64 = 300;
const AC_USER: &str = "oracle";
/// Ids are epoch milliseconds (13 digits from 2001 on); smaller integers are counts,
/// ordinals and positions, which must match as they are.
const ID_MIN: i64 = 1_000_000_000_000;

/// One scripted interaction. `$label` / `$label.N` strings in params are replaced, per
/// side, with that earlier step's result (or its Nth element).
#[derive(Clone, Debug)]
pub struct Step {
    pub label: String,
    pub origin: Option<String>,
    pub kind: StepKind,
}

#[derive(Clone, Debug)]
pub enum StepKind {
    Rpc(Value),
    /// A CORS preflight; `pna` adds Chrome's Private Network Access request header.
    Options {
        pna: bool,
    },
}

pub const ORIGINS: [&str; 2] = [
    "chrome-extension://yomitan-e2e-test-origin",
    "app://hoshi-reader",
];

fn rpc(label: impl Into<String>, origin: Option<&str>, request: Value) -> Step {
    Step {
        label: label.into(),
        origin: origin.map(str::to_string),
        kind: StepKind::Rpc(request),
    }
}

/// The full script, deterministic: corpora first, then seeded mutations of their requests.
pub fn script() -> Result<Vec<Step>, String> {
    let yomitan: Value = serde_json::from_str(crate::ankiconnect::YOMITAN)
        .map_err(|e| format!("yomitan corpus: {e}"))?;
    let hoshi: Value = serde_json::from_str(crate::ankiconnect::HOSHI)
        .map_err(|e| format!("hoshi corpus: {e}"))?;
    let scripted: Value =
        serde_json::from_str(SCRIPTED).map_err(|e| format!("ankiconnect_script.json: {e}"))?;
    let mut steps = Vec::new();

    let y_origin = yomitan["origin"].as_str();
    let fields: Vec<String> = yomitan["model_fields"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    steps.push(rpc(
        "create_lapis",
        None,
        crate::ankiconnect::lapis_model(&fields),
    ));
    for s in yomitan["steps"].as_array().ok_or("yomitan: steps")? {
        let label = s["id"].as_str().unwrap_or("?").to_string();
        let origin = s["origin"].as_str().or(y_origin);
        match s["action"].as_str() {
            Some(action) => steps.push(rpc(
                label,
                origin,
                json!({"action": action, "version": s["version"], "params": s["params"]}),
            )),
            None => steps.push(Step {
                label,
                origin: origin.map(str::to_string),
                kind: StepKind::Options {
                    pna: s["request_pna"].as_bool().unwrap_or(false),
                },
            }),
        }
    }

    let h_origin = Some(ORIGINS[1]);
    let parent = hoshi["parent_deck"].as_str().ok_or("hoshi: parent_deck")?;
    let child = hoshi["child_deck"].as_str().ok_or("hoshi: child_deck")?;
    for deck in [parent, child] {
        steps.push(rpc(
            format!("hoshi_deck_{deck}"),
            h_origin,
            json!({"action": "createDeck", "version": 6, "params": {"deck": deck}}),
        ));
    }
    let notes = hoshi["notes"].as_array().ok_or("hoshi: notes")?;
    for (i, note) in notes.iter().enumerate() {
        let text = |k: &str| note[k].as_str().unwrap_or_default().to_string();
        let mut f = Map::new();
        for k in [
            "Expression",
            "ExpressionReading",
            "ExpressionFurigana",
            "Sentence",
            "Glossary",
        ] {
            f.insert(k.to_string(), json!(text(k)));
        }
        steps.push(rpc(
            format!("hoshi_add_{i}"),
            h_origin,
            json!({"action": "addNote", "version": 6, "params": {"note": {
                "deckName": child, "modelName": "Lapis", "fields": f, "tags": note["tags"],
                "audio": [{"data": note["word_audio_b64"], "filename": text("word_audio_name"), "fields": ["WordAudio"]}],
                "picture": [{"data": note["picture_b64"], "filename": text("picture_name"), "fields": ["Picture"]}],
            }}}),
        ));
        steps.push(rpc(
            format!("hoshi_info_{i}"),
            h_origin,
            json!({"action": "notesInfo", "version": 6, "params": {"notes": [format!("$hoshi_add_{i}")]}}),
        ));
    }
    if let Some(first) = notes.first() {
        for (i, check) in hoshi["duplicate_scope_checks"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let mut f = Map::new();
            for k in ["Expression", "ExpressionReading", "Sentence", "Glossary"] {
                f.insert(k.to_string(), first[k].clone());
            }
            steps.push(rpc(
                format!("hoshi_dup_{i}"),
                h_origin,
                json!({"action": "canAddNotes", "version": 6, "params": {"notes": [{
                    "deckName": check["deckName"], "modelName": "Lapis", "fields": f,
                    "options": {"allowDuplicate": false, "duplicateScope": "deck",
                        "duplicateScopeOptions": {"deckName": check["deckName"], "checkChildren": check["checkChildren"]}},
                }]}}),
            ));
        }
    }
    steps.push(rpc(
        "hoshi_media",
        h_origin,
        json!({"action": "getMediaFilesNames", "version": 6, "params": {"pattern": "hoshi_*"}}),
    ));

    for s in scripted["steps"]
        .as_array()
        .ok_or("ankiconnect_script.json: steps")?
    {
        steps.push(rpc(
            s["label"].as_str().unwrap_or("?"),
            s["origin"].as_str(),
            s["request"].clone(),
        ));
    }

    let requests: Vec<Value> = steps
        .iter()
        .filter_map(|s| match &s.kind {
            StepKind::Rpc(r) => Some(r.clone()),
            StepKind::Options { .. } => None,
        })
        .collect();
    let mut rng = DeterministicRng::from_seed(0xac0d);
    for case in 0..MUTATIONS {
        let base = &requests[case as usize % requests.len()];
        steps.push(rpc(
            format!("mutation_{case}"),
            Some(ORIGINS[0]),
            mutate_json(&mut rng, base),
        ));
    }
    Ok(steps)
}

/// Per-side state: raw results by label (for `$refs`) and id → symbol per kind in order
/// of first appearance, so equal histories normalize to equal responses. Kinds matter:
/// upstream gives a note's first card the note's own millisecond about half the time, so
/// one kind-blind numbering would differ from run to run.
#[derive(Default)]
pub struct Normalizer {
    results: BTreeMap<String, Value>,
    ids: BTreeMap<(&'static str, i64), String>,
    counts: BTreeMap<&'static str, usize>,
}

/// The kind of id a top-level result holds, by action.
fn result_kind(action: &str) -> &'static str {
    match action {
        "addNote" | "addNotes" | "findNotes" | "deleteNotes" | "updateNoteFields" => "note",
        "findCards" | "guiBrowse" | "guiAddCards" => "card",
        "createDeck" | "deckNamesAndIds" => "deck",
        "createModel" | "modelNamesAndIds" => "model",
        _ => "id",
    }
}

/// The kind of id under `key`, inheriting `parent` (the enclosing kind) when the key says
/// nothing (array elements, `multi` sub-results take theirs from the action).
fn key_kind(key: &str, parent: &'static str, container: &str) -> &'static str {
    match (container, key) {
        ("flds", "id") => "field",
        ("tmpls", "id") => "template",
        (_, "noteId" | "note" | "notes") => "note",
        (_, "cardId" | "cards" | "card") => "card",
        (_, "deckId" | "did" | "odid") => "deck",
        (_, "modelId" | "mid") => "model",
        (_, "id") if parent == "model" => "model",
        _ => parent,
    }
}

impl Normalizer {
    pub fn resolve(&self, v: &Value) -> Value {
        match v {
            Value::String(s) if s.starts_with('$') => {
                let (label, index) = match s[1..].split_once('.') {
                    Some((l, i)) => (l, i.parse::<usize>().ok()),
                    None => (&s[1..], None),
                };
                match (self.results.get(label), index) {
                    (Some(r), None) => r.clone(),
                    (Some(r), Some(i)) => r.get(i).cloned().unwrap_or(Value::Null),
                    // An unknown label is left alone: mutations can produce `$` strings.
                    (None, _) => v.clone(),
                }
            }
            Value::Array(a) => Value::Array(a.iter().map(|x| self.resolve(x)).collect()),
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, x)| (k.clone(), self.resolve(x)))
                    .collect(),
            ),
            _ => v.clone(),
        }
    }

    pub fn record(&mut self, label: &str, result: &Value) {
        self.results.insert(label.to_string(), result.clone());
    }

    fn symbol(&mut self, kind: &'static str, id: i64) -> String {
        if let Some(s) = self.ids.get(&(kind, id)) {
            return s.clone();
        }
        let n = self.counts.entry(kind).or_default();
        let s = format!("{kind}#{n}");
        *n += 1;
        self.ids.insert((kind, id), s.clone());
        s
    }

    /// A response body (`{result, error}`) for `request`: ids → symbols by kind, ids in
    /// error text masked, `mod` timestamps dropped.
    pub fn normalize(&mut self, request: &Value, body: &Value) -> Value {
        let action = request["action"].as_str().unwrap_or_default();
        // A version <= 4 success is the bare result, which takes the action's id kind.
        let enveloped = body
            .as_object()
            .is_some_and(|m| m.len() == 2 && m.contains_key("result") && m.contains_key("error"));
        let Some(m) = body.as_object().filter(|_| enveloped) else {
            return self.walk(body, result_kind(action), "");
        };
        let mut out = Map::new();
        for (k, v) in m {
            let value = match k.as_str() {
                "result" if action == "multi" => {
                    let subs = request["params"]["actions"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    match v.as_array() {
                        Some(items) => Value::Array(
                            items
                                .iter()
                                .enumerate()
                                .map(|(i, item)| {
                                    let sub = subs.get(i).cloned().unwrap_or(Value::Null);
                                    if item.is_object() && item.get("result").is_some() {
                                        self.normalize(&sub, item)
                                    } else {
                                        let kind =
                                            result_kind(sub["action"].as_str().unwrap_or_default());
                                        self.walk(item, kind, "")
                                    }
                                })
                                .collect(),
                        ),
                        None => self.walk(v, "id", ""),
                    }
                }
                "result" => self.walk(v, result_kind(action), ""),
                _ => self.walk(v, "id", ""),
            };
            out.insert(k.clone(), value);
        }
        Value::Object(out)
    }

    fn walk(&mut self, v: &Value, kind: &'static str, container: &str) -> Value {
        match v {
            // Random per-field/template ids (upstream's `flds[].id`) can be negative.
            Value::Number(n) => match n.as_i64() {
                Some(i) if i.unsigned_abs() >= ID_MIN.unsigned_abs() => {
                    Value::String(self.symbol(kind, i))
                }
                _ => v.clone(),
            },
            Value::String(s) => Value::String(mask_ids(s)),
            Value::Array(a) => {
                Value::Array(a.iter().map(|x| self.walk(x, kind, container)).collect())
            }
            Value::Object(m) => Value::Object(
                m.iter()
                    .filter(|(k, _)| k.as_str() != "mod")
                    .map(|(k, x)| {
                        let key = match k.parse::<i64>() {
                            Ok(i) if i >= ID_MIN => self.symbol(kind, i),
                            _ => k.clone(),
                        };
                        let child = key_kind(k, kind, container);
                        (key, self.walk(x, child, k))
                    })
                    .collect(),
            ),
            _ => v.clone(),
        }
    }
}

/// Ids inside error text (`note 1795… not found`) say nothing about which entity they
/// are, so they are masked rather than numbered.
fn mask_ids(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut digits = String::new();
    let flush = |digits: &mut String, out: &mut String| {
        if digits.len() == 13 {
            out.push_str("<id>");
        } else {
            out.push_str(digits);
        }
        digits.clear();
    };
    for c in s.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
        } else {
            flush(&mut digits, &mut out);
            out.push(c);
        }
    }
    flush(&mut digits, &mut out);
    out
}

/// What one side answered, normalized: `{status, body}` for RPCs, `{status, headers}` for
/// preflights.
pub fn send(addr: SocketAddr, step: &Step, side: &mut Normalizer) -> Result<Value, String> {
    let mut headers: Vec<(&str, &str)> = Vec::new();
    if let Some(o) = &step.origin {
        headers.push(("Origin", o));
    }
    match &step.kind {
        StepKind::Options { pna } => {
            headers.push(("Access-Control-Request-Method", "POST"));
            headers.push(("Access-Control-Request-Headers", "content-type"));
            if *pna {
                headers.push(("Access-Control-Request-Private-Network", "true"));
            }
            let resp = http::request(addr, "OPTIONS", "/", &headers, b"")?;
            let mut h = Map::new();
            for name in [
                "access-control-allow-origin",
                "access-control-allow-private-network",
            ] {
                h.insert(name.to_string(), json!(resp.header(name)));
            }
            Ok(json!({"status": resp.status, "headers": h}))
        }
        StepKind::Rpc(request) => {
            let request = side.resolve(request);
            let body = serde_json::to_vec(&request).map_err(|e| format!("encode: {e}"))?;
            headers.push(("Content-Type", "application/json"));
            let resp = http::request(addr, "POST", "/", &headers, &body)?;
            let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| {
                Value::String(String::from_utf8_lossy(&resp.body).into_owned())
            });
            side.record(&step.label, &parsed["result"]);
            Ok(json!({"status": resp.status, "body": side.normalize(&request, &parsed)}))
        }
    }
}

/// Upstream's collection file inside the disposable Anki base folder.
fn upstream_collection(work: &std::path::Path) -> std::path::PathBuf {
    work.join("base/User 1/collection.anki2")
}

fn mata_collection(work: &std::path::Path) -> std::path::PathBuf {
    work.join(format!("mata-server/users/{AC_USER}/collection.anki2"))
}

pub fn ankiconnect() -> SuiteResult {
    let suite = "diff/ankiconnect";
    let env = OracleEnv::locate()?;
    let work = env.scratch("diff-ankiconnect")?;
    let divergences = Divergences::load(suite)?;
    let upstream = env.anki_desktop(&work, &ORIGINS)?;
    let mata = env.mata_server(
        &work,
        &[
            "--ankiconnect",
            "--ankiconnect-bind",
            "127.0.0.1:0",
            "--ankiconnect-user",
            AC_USER,
        ],
    )?;
    let mata = mata.start()?;
    let mata_ac = mata
        .ankiconnect
        .ok_or("mata-server started without AnkiConnect")?;

    let steps = script()?;
    let (mut m, mut u) = (Normalizer::default(), Normalizer::default());
    let mut failures = Vec::new();
    for step in &steps {
        let got = send(mata_ac, step, &mut m)?;
        let want = send(upstream.addr, step, &mut u)?;
        for d in canon::diff(&got, &want) {
            failures.push(format!("{} {:?}: {d}", step.label, request_of(step)));
        }
    }
    // The collections the two servers wrote must agree as well. Both commit every
    // operation, so stopping them loses nothing; upstream holds an exclusive lock while up.
    drop(upstream);
    drop(mata);
    let copies = work.join("final");
    let mdump = canon::dump(
        &canon::open_copy(&mata_collection(&work), &copies.join("mata"))?,
        &mut Symbols::default(),
        Guids::Symbolic,
    )?;
    let udump = canon::dump(
        &canon::open_copy(&upstream_collection(&work), &copies.join("upstream"))?,
        &mut Symbols::default(),
        Guids::Symbolic,
    )?;
    for d in canon::diff(&mdump, &udump) {
        failures.push(format!("final collection: {d}"));
    }
    let failures = divergences.filter(failures);
    super::verdict(
        suite,
        steps.len() as u64,
        "responses, preflights and collections identical".to_string(),
        failures,
        &divergences,
    )
}

fn request_of(step: &Step) -> String {
    let s = match &step.kind {
        StepKind::Rpc(r) => r.to_string(),
        StepKind::Options { pna } => format!("OPTIONS pna={pna}"),
    };
    // Media payloads make request echoes unreadable; the label identifies the step.
    s.chars().take(200).collect()
}

/// `mata-fuzz --record`: runs the script against real AnkiConnect alone and stores its
/// normalized answers for the offline `ankiconnect/upstream-captures` suite.
pub fn record() -> Result<String, String> {
    let env = OracleEnv::locate()?;
    let work = env.scratch("record-ankiconnect")?;
    let upstream = env.anki_desktop(&work, &ORIGINS)?;
    let mut u = Normalizer::default();
    let mut steps = Vec::new();
    for step in script()? {
        let response = send(upstream.addr, &step, &mut u)?;
        steps.push(json!({"label": step.label, "response": response}));
    }
    let pins = capture_pins()?;
    let doc = json!({
        "about": "Real AnkiConnect's normalized answers to diff/ankiconnect's script (ids as `id#N` in order of first appearance, `mod` dropped). Regenerate with `mata-fuzz --record` after changing the script or the pins.",
        "pins": pins,
        "steps": steps,
    });
    let path = std::path::Path::new(crate::oracle::REPO_ROOT).join(CAPTURES_PATH);
    let text = serde_json::to_string_pretty(&doc).map_err(|e| format!("encode: {e}"))? + "\n";
    std::fs::write(&path, text).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(format!(
        "recorded {} AnkiConnect steps into {CAPTURES_PATH}",
        doc["steps"].as_array().map_or(0, Vec::len)
    ))
}

const CAPTURES: &str = include_str!("../../corpus/ankiconnect_upstream.json");

/// The pins AnkiConnect's answers depend on: upstream Anki and the add-on. Other entries
/// (the anki-rwkv reference vectors) are dropped so bumping them does not force a re-record.
fn capture_pins() -> Result<Value, String> {
    let pins: Value =
        serde_json::from_str(crate::oracle::PINS).map_err(|e| format!("pins: {e}"))?;
    Ok(json!({"anki": pins["anki"], "ankiconnect": pins["ankiconnect"]}))
}

/// Offline: Mata's dispatcher (as `mata-server` provisions it) against captured upstream
/// answers. Preflights need the HTTP layer and run only in `diff/ankiconnect`.
pub fn upstream_captures() -> SuiteResult {
    let suite = "ankiconnect/upstream-captures";
    let doc: Value = serde_json::from_str(CAPTURES).map_err(|e| format!("captures: {e}"))?;
    let pins = capture_pins()?;
    if doc["pins"] != pins {
        return Err(
            "ankiconnect_upstream.json was captured with other pins; run mata-fuzz --record"
                .to_string(),
        );
    }
    let captured = doc["steps"].as_array().ok_or("captures: steps")?;
    let steps = script()?;
    if captured.len() != steps.len()
        || captured
            .iter()
            .zip(&steps)
            .any(|(c, s)| c["label"].as_str() != Some(s.label.as_str()))
    {
        return Err(
            "ankiconnect_upstream.json does not match the current script; run mata-fuzz --record"
                .to_string(),
        );
    }
    let divergences = Divergences::load(suite)?;
    let mut world = crate::ankiconnect::World::new(0)?;
    let mut m = Normalizer::default();
    let mut failures = Vec::new();
    let (mut replayed, mut http_only) = (0u64, 0u64);
    for (step, cap) in steps.iter().zip(captured) {
        let StepKind::Rpc(request) = &step.kind else {
            http_only += 1;
            continue;
        };
        let request = m.resolve(request);
        let resp = world.call(&request, step.origin.as_deref())?;
        let body = serde_json::to_value(&resp).map_err(|e| format!("encode response: {e}"))?;
        m.record(&step.label, &body["result"]);
        let got = m.normalize(&request, &body);
        for d in canon::diff(&got, &cap["response"]["body"]) {
            failures.push(format!("{} {:?}: body.{d}", step.label, request_of(step)));
        }
        replayed += 1;
    }
    let failures = divergences.filter(failures);
    super::verdict(
        suite,
        replayed,
        format!(
            "dispatcher matches real AnkiConnect; {http_only} HTTP-only preflights in diff/ankiconnect"
        ),
        failures,
        &divergences,
    )
}

/// Normalization must not hide a wrong answer: if Mata's `findNotes` names a different
/// note than the one it just added while upstream names the right one, the normalized
/// responses differ (and identical histories with different raw ids do not).
pub fn canary_normalizer() -> Result<(), String> {
    let add = json!({"action": "addNote"});
    let find = json!({"action": "findNotes"});
    let run = |added: i64, found: i64, other: i64| {
        let mut n = Normalizer::default();
        let a = n.normalize(&add, &json!({"result": other, "error": null}));
        let b = n.normalize(&add, &json!({"result": added, "error": null}));
        let c = n.normalize(&find, &json!({"result": [found], "error": null}));
        (a, b, c)
    };
    let upstream = run(1_795_000_000_002, 1_795_000_000_002, 1_795_000_000_001);
    let same_shape = run(1_700_000_000_020, 1_700_000_000_020, 1_700_000_000_010);
    let wrong = run(1_700_000_000_020, 1_700_000_000_010, 1_700_000_000_010);
    if upstream != same_shape {
        return Err(
            "identical histories with different raw ids normalized differently".to_string(),
        );
    }
    if upstream == wrong {
        return Err("findNotes naming the wrong note normalized like the right one".to_string());
    }
    Ok(())
}
