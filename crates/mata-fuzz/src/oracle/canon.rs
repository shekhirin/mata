//! Canonical, comparable views of Anki state from two implementations.
//!
//! Upstream stamps rows with the wall clock and draws ids and GUIDs from the OS; Mata uses
//! an injected clock and RNG. Both are legitimate, so before comparing we replace every id
//! with a symbol both sides agree on (`deck:Name`, `nt:Name`, `note#3`, `note#3/c0`) and drop
//! exactly the columns that hold a timestamp. Everything else (field text, sort fields,
//! checksums, USNs, scheduling state, protobuf config blobs) must match byte for byte.

use std::collections::BTreeMap;
use std::path::Path;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value};

/// Columns that hold a wall-clock time (seconds or milliseconds), per table.
const TIME_COLUMNS: &[(&str, &[&str])] = &[
    ("col", &["crt", "mod", "scm", "ls"]),
    ("notes", &["mod"]),
    ("cards", &["mod"]),
    ("decks", &["mtime_secs"]),
    ("deck_config", &["mtime_secs"]),
    ("notetypes", &["mtime_secs"]),
    ("templates", &["mtime_secs"]),
    ("config", &["mtime_secs"]),
];

/// Config keys whose value is itself a timestamp.
const TIME_CONFIG_KEYS: &[&str] = &["creationOffset", "localOffset", "rollover_offset_mins"];

/// Every Schema v18 table, with the columns that identify a row.
const TABLES: &[&str] = &[
    "col",
    "config",
    "deck_config",
    "decks",
    "notetypes",
    "fields",
    "templates",
    "notes",
    "cards",
    "revlog",
    "graves",
    "tags",
];

/// Whether GUIDs are compared verbatim (they must survive packages and sync) or replaced by
/// the note's symbol (each side generated its own).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Guids {
    Exact,
    Symbolic,
}

/// What an id names. Upstream draws deck, notetype, note and card ids from one clock, so the
/// same integer can be a deck and a card; symbols are looked up per kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Deck,
    Notetype,
    DeckConfig,
    Note,
    Card,
    Revlog,
}

/// Real id → symbol, per kind. Callers pre-seed ids they created (including ones later
/// deleted, so graves resolve); the dump adds decks, notetypes and deck configs by name,
/// and notes and cards it has not seen by order of id.
///
/// Upstream reuses an id freed by a deletion in the same millisecond (its next id is
/// `max(now, highest + 1)`), so one id can name a deleted note and a live one: live rows
/// take the latest symbol, graves the earliest.
#[derive(Default, Clone)]
pub struct Symbols {
    map: BTreeMap<(Kind, i64), Vec<String>>,
}

impl Symbols {
    pub fn insert(&mut self, kind: Kind, id: i64, symbol: impl Into<String>) {
        let symbol = symbol.into();
        let holders = self.map.entry((kind, id)).or_default();
        if holders.last() != Some(&symbol) {
            holders.push(symbol);
        }
    }

    pub fn get(&self, kind: Kind, id: i64) -> Option<&str> {
        self.map
            .get(&(kind, id))
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    fn earliest(&self, kind: Kind, id: i64) -> Value {
        match self.map.get(&(kind, id)).and_then(|v| v.first()) {
            Some(s) => Value::String(s.clone()),
            None => self.sym(kind, id),
        }
    }

    fn count(&self, kind: Kind) -> usize {
        self.map.keys().filter(|(k, _)| *k == kind).count()
    }

    pub fn sym(&self, kind: Kind, id: i64) -> Value {
        match self.get(kind, id) {
            Some(s) => Value::String(s.to_string()),
            // Ids that resolve to nothing on either side still have to agree: keep small
            // ones (0, 1, ordinals) and mark large ones so a dangling reference shows up.
            None if id.abs() < 1_000_000 => Value::from(id),
            None => Value::String(format!("dangling-{kind:?} {id}")),
        }
    }

    /// Replaces JSON integers that are known ids of the first matching kind in `kinds`
    /// (config values such as `curDeck`, `activeDecks`, `curModel`).
    pub fn json(&self, value: &Value, kinds: &[Kind]) -> Value {
        let lookup = |id: i64| kinds.iter().find_map(|k| self.get(*k, id));
        match value {
            Value::Number(n) => match n.as_i64().and_then(lookup) {
                Some(s) => Value::String(s.to_string()),
                None => value.clone(),
            },
            Value::Array(items) => {
                Value::Array(items.iter().map(|v| self.json(v, kinds)).collect())
            }
            Value::Object(m) => Value::Object(
                m.iter()
                    .map(|(k, v)| {
                        let key = k
                            .parse::<i64>()
                            .ok()
                            .and_then(lookup)
                            .map_or_else(|| k.clone(), str::to_string);
                        (key, self.json(v, kinds))
                    })
                    .collect(),
            ),
            _ => value.clone(),
        }
    }

    /// Config keys embedding an id: `_deck_<id>_lastNotetype`, `_nt_<id>_lastDeck`.
    fn config_key(&self, key: &str) -> String {
        for (prefix, kind) in [("_deck_", Kind::Deck), ("_nt_", Kind::Notetype)] {
            if let Some(rest) = key.strip_prefix(prefix)
                && let Some((id, tail)) = rest.split_once('_')
                && let Ok(id) = id.parse::<i64>()
            {
                let sym = self.sym(kind, id);
                let sym = sym.as_str().map_or_else(|| id.to_string(), str::to_string);
                return format!("{prefix}{sym}_{tail}");
            }
        }
        key.to_string()
    }
}

/// Which ids a config value holds, by key.
fn config_kinds(key: &str) -> &'static [Kind] {
    if key == "curModel" || key.ends_with("lastNotetype") {
        &[Kind::Notetype]
    } else {
        &[Kind::Deck, Kind::Notetype]
    }
}

pub fn open(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    mata_core::register_anki_collations(&conn).map_err(|e| format!("collations: {e}"))?;
    Ok(conn)
}

fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => Value::from(i),
        ValueRef::Real(f) => Value::from(f),
        ValueRef::Text(t) => Value::String(String::from_utf8_lossy(t).into_owned()),
        ValueRef::Blob(b) => Value::String(format!(
            "blob:{}",
            b.iter().map(|x| format!("{x:02x}")).collect::<String>()
        )),
    }
}

fn rows(conn: &Connection, table: &str) -> Result<Vec<Map<String, Value>>, String> {
    let mut stmt = conn
        .prepare(&format!("SELECT * FROM {table}"))
        .map_err(|e| format!("dump {table}: {e}"))?;
    let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let drop: &[&str] = TIME_COLUMNS
        .iter()
        .find(|(t, _)| *t == table)
        .map_or(&[], |(_, c)| c);
    let mut out = Vec::new();
    let mut q = stmt.query([]).map_err(|e| format!("dump {table}: {e}"))?;
    while let Some(row) = q.next().map_err(|e| format!("dump {table}: {e}"))? {
        let mut m = Map::new();
        for (i, name) in names.iter().enumerate() {
            if drop.contains(&name.as_str()) {
                continue;
            }
            let v = row
                .get_ref(i)
                .map_err(|e| format!("dump {table}.{name}: {e}"))?;
            m.insert(name.clone(), cell(v));
        }
        out.push(m);
    }
    Ok(out)
}

fn int(row: &Map<String, Value>, col: &str) -> i64 {
    row.get(col).and_then(Value::as_i64).unwrap_or_default()
}

fn text(row: &Map<String, Value>, col: &str) -> String {
    row.get(col)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn map_col(row: &mut Map<String, Value>, col: &str, kind: Kind, symbols: &Symbols) {
    if let Some(id) = row.get(col).and_then(Value::as_i64) {
        row.insert(col.to_string(), symbols.sym(kind, id));
    }
}

/// The whole collection, canonicalized. `symbols` is extended with what the dump discovers.
pub fn dump(conn: &Connection, symbols: &mut Symbols, guids: Guids) -> Result<Value, String> {
    let mut tables: BTreeMap<&str, Vec<Map<String, Value>>> = BTreeMap::new();
    for table in TABLES {
        tables.insert(table, rows(conn, table)?);
    }
    for (table, prefix, kind) in [
        ("decks", "deck", Kind::Deck),
        ("notetypes", "nt", Kind::Notetype),
        ("deck_config", "dconf", Kind::DeckConfig),
    ] {
        for row in &tables[table] {
            symbols.insert(
                kind,
                int(row, "id"),
                format!("{prefix}:{}", text(row, "name")),
            );
        }
    }
    let mut notes: Vec<i64> = tables["notes"].iter().map(|r| int(r, "id")).collect();
    notes.sort_unstable();
    let mut next = symbols.count(Kind::Note);
    for id in notes {
        if symbols.get(Kind::Note, id).is_none() {
            symbols.insert(Kind::Note, id, format!("note#{next}"));
            next += 1;
        }
    }
    for row in &tables["cards"] {
        let id = int(row, "id");
        if symbols.get(Kind::Card, id).is_none() {
            let note = symbols.sym(Kind::Note, int(row, "nid"));
            let note = note.as_str().unwrap_or("dangling");
            symbols.insert(Kind::Card, id, format!("{note}/c{}", int(row, "ord")));
        }
    }
    let mut revlog: Vec<(i64, i64)> = tables["revlog"]
        .iter()
        .map(|r| (int(r, "id"), int(r, "cid")))
        .collect();
    revlog.sort_unstable();
    let mut per_card: BTreeMap<i64, usize> = BTreeMap::new();
    for (id, cid) in revlog {
        if symbols.get(Kind::Revlog, id).is_none() {
            let n = per_card.entry(cid).or_default();
            let card = symbols.sym(Kind::Card, cid);
            let card = card.as_str().unwrap_or("dangling").to_string();
            symbols.insert(Kind::Revlog, id, format!("{card}/r{n}"));
            *n += 1;
        }
    }

    let mut out = Map::new();
    for (table, mut table_rows) in tables {
        for row in &mut table_rows {
            match table {
                "decks" => map_col(row, "id", Kind::Deck, symbols),
                "notetypes" => map_col(row, "id", Kind::Notetype, symbols),
                "deck_config" => map_col(row, "id", Kind::DeckConfig, symbols),
                "fields" | "templates" => {
                    map_col(row, "ntid", Kind::Notetype, symbols);
                    // NoteFieldConfig.id = 9, CardTemplate.Config.id = 8: random per
                    // field/template, so only their presence is comparable.
                    let id_field = if table == "fields" { 9 } else { 8 };
                    if let Some(raw) = row.get("config").and_then(Value::as_str)
                        && let Some(hex) = raw.strip_prefix("blob:")
                    {
                        row.insert(
                            "config".to_string(),
                            Value::String(without_varint_field(&unhex(hex), id_field)),
                        );
                    }
                }
                "notes" => {
                    map_col(row, "id", Kind::Note, symbols);
                    map_col(row, "mid", Kind::Notetype, symbols);
                    if guids == Guids::Symbolic {
                        row.remove("guid");
                    }
                }
                "cards" => {
                    map_col(row, "id", Kind::Card, symbols);
                    map_col(row, "nid", Kind::Note, symbols);
                    map_col(row, "did", Kind::Deck, symbols);
                    map_col(row, "odid", Kind::Deck, symbols);
                }
                "revlog" => {
                    map_col(row, "id", Kind::Revlog, symbols);
                    map_col(row, "cid", Kind::Card, symbols);
                }
                "graves" => {
                    // Upstream grave types: 0 card, 1 note, 2 deck.
                    let kind = match int(row, "type") {
                        0 => Kind::Card,
                        1 => Kind::Note,
                        _ => Kind::Deck,
                    };
                    if let Some(id) = row.get("oid").and_then(Value::as_i64) {
                        row.insert("oid".to_string(), symbols.earliest(kind, id));
                    }
                }
                "config" => {
                    let key = text(row, "KEY");
                    if TIME_CONFIG_KEYS.contains(&key.as_str()) {
                        row.remove("val");
                    } else if let Some(raw) = row.get("val").and_then(Value::as_str) {
                        // `val` is JSON stored as a blob; compare it parsed, ids mapped.
                        let bytes = raw.strip_prefix("blob:").map(unhex).unwrap_or_default();
                        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
                            row.insert("val".to_string(), symbols.json(&v, config_kinds(&key)));
                        }
                    }
                    row.insert("KEY".to_string(), Value::String(symbols.config_key(&key)));
                }
                _ => {}
            }
        }
        let key = |r: &Map<String, Value>| {
            ["id", "KEY", "tag", "ntid", "ord", "oid", "type"]
                .iter()
                .map(|c| r.get(*c).map(Value::to_string).unwrap_or_default())
                .collect::<Vec<_>>()
        };
        table_rows.sort_by_key(key);
        out.insert(
            table.to_string(),
            Value::Array(table_rows.into_iter().map(Value::Object).collect()),
        );
    }
    Ok(Value::Object(out))
}

/// Hex of a protobuf message with top-level varint field `number` removed, plus `+id` when
/// it was present. Malformed input is returned whole, so it still compares exactly.
fn without_varint_field(bytes: &[u8], number: u64) -> String {
    fn varint(b: &[u8], at: &mut usize) -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *b.get(*at)?;
            *at += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    }
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let mut kept = Vec::new();
    let mut found = false;
    let mut at = 0;
    while at < bytes.len() {
        let start = at;
        let Some(tag) = varint(bytes, &mut at) else {
            return format!("blob:{}", hex(bytes));
        };
        let ok = match tag & 7 {
            0 => varint(bytes, &mut at).is_some(),
            1 => {
                at += 8;
                at <= bytes.len()
            }
            2 => match varint(bytes, &mut at).and_then(|n| usize::try_from(n).ok()) {
                Some(n) => {
                    at += n;
                    at <= bytes.len()
                }
                None => false,
            },
            5 => {
                at += 4;
                at <= bytes.len()
            }
            _ => false,
        };
        if !ok {
            return format!("blob:{}", hex(bytes));
        }
        if tag >> 3 == number && tag & 7 == 0 {
            found = true;
        } else {
            kept.extend_from_slice(&bytes[start..at]);
        }
    }
    format!("blob:{}{}", hex(&kept), if found { "+id" } else { "" })
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

/// Paths where `mata` and `upstream` differ (`notes[2].sfld: mata .. upstream ..`).
pub fn diff(mata: &Value, upstream: &Value) -> Vec<String> {
    let mut out = Vec::new();
    walk("", mata, upstream, &mut out);
    out
}

fn walk(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let keys: std::collections::BTreeSet<&String> = x.keys().chain(y.keys()).collect();
            for k in keys {
                let p = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                match (x.get(k), y.get(k)) {
                    (Some(va), Some(vb)) => walk(&p, va, vb, out),
                    (va, vb) => out.push(format!("{p}: mata {} upstream {}", show(va), show(vb))),
                }
            }
        }
        (Value::Array(x), Value::Array(y)) if keyed(x) && keyed(y) => {
            // Rows: align by identity so one extra row reports once, not as a shifted tail.
            let index = |rows: &Vec<Value>| -> BTreeMap<String, Value> {
                rows.iter().map(|r| (row_key(r), r.clone())).collect()
            };
            let (ix, iy) = (index(x), index(y));
            let keys: std::collections::BTreeSet<&String> = ix.keys().chain(iy.keys()).collect();
            for k in keys {
                let p = format!("{path}[{k}]");
                match (ix.get(k), iy.get(k)) {
                    (Some(va), Some(vb)) => walk(&p, va, vb, out),
                    (va, vb) => out.push(format!("{p}: mata {} upstream {}", show(va), show(vb))),
                }
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            for i in 0..x.len().max(y.len()) {
                let p = format!("{path}[{i}]");
                match (x.get(i), y.get(i)) {
                    (Some(va), Some(vb)) => walk(&p, va, vb, out),
                    (va, vb) => out.push(format!("{p}: mata {} upstream {}", show(va), show(vb))),
                }
            }
        }
        _ if a == b => {}
        _ => out.push(format!("{path}: mata {a} upstream {b}")),
    }
}

const ROW_KEYS: &[&str] = &["id", "KEY", "tag", "oid"];

fn keyed(rows: &[Value]) -> bool {
    !rows.is_empty()
        && rows.iter().all(|r| {
            r.as_object().is_some_and(|m| {
                ROW_KEYS.iter().any(|k| m.contains_key(*k)) || m.contains_key("ntid")
            })
        })
}

fn row_key(row: &Value) -> String {
    let m = row.as_object();
    let get = |k: &str| m.and_then(|m| m.get(k)).map(Value::to_string);
    if let (Some(nt), Some(ord)) = (get("ntid"), get("ord")) {
        return format!("{nt}/{ord}");
    }
    if let (Some(oid), Some(t)) = (get("oid"), get("type")) {
        return format!("{oid}/{t}");
    }
    ROW_KEYS.iter().find_map(|k| get(k)).unwrap_or_default()
}

fn show(v: Option<&Value>) -> String {
    v.map_or_else(|| "<absent>".to_string(), |v| truncate(&v.to_string()))
}

/// Long cells (config blobs) are cut in reports; the comparison itself is exact.
fn truncate(s: &str) -> String {
    const SHOWN: usize = 160;
    if s.chars().count() <= SHOWN {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(SHOWN).collect::<String>())
    }
}

/// Known differences from upstream: a `pattern` over whole failure lines (`*` matches any
/// run of characters) for the listed `suites`, with a `why`. Loaded from
/// `corpus/divergences.json`; every entry must still match something in each suite it
/// lists, so a fixed difference cannot linger. An entry marked `"gate": false` is
/// exempt: it covers a difference only some random fuzz seeds reach (whether a mutated
/// body still parses depends on bytes that vary between runs), so the release gate's
/// fixed seeds cannot be relied on to hit it. Such an entry needs a deterministic test
/// of the behaviour elsewhere, named in its `why`.
pub struct Divergences {
    entries: Vec<(String, String, String)>,
    off_gate: std::collections::BTreeSet<usize>,
    used: std::cell::RefCell<std::collections::BTreeSet<usize>>,
}

const DIVERGENCES: &str = include_str!("../../corpus/divergences.json");

impl Divergences {
    pub fn load(suite: &str) -> Result<Self, String> {
        let doc: Value =
            serde_json::from_str(DIVERGENCES).map_err(|e| format!("divergences.json: {e}"))?;
        let mut entries = Vec::new();
        let mut off_gate = std::collections::BTreeSet::new();
        for entry in doc["divergences"]
            .as_array()
            .ok_or("divergences.json: no list")?
        {
            let (Some(suites), Some(p), Some(why)) = (
                entry["suites"].as_array(),
                entry["pattern"].as_str(),
                entry["why"].as_str(),
            ) else {
                return Err(format!("divergences.json: incomplete entry {entry}"));
            };
            if suites.iter().any(|s| s.as_str() == Some(suite)) {
                if entry["gate"] == Value::Bool(false) {
                    off_gate.insert(entries.len());
                }
                entries.push((suite.to_string(), p.to_string(), why.to_string()));
            }
        }
        Ok(Self {
            entries,
            off_gate,
            used: Default::default(),
        })
    }

    /// Drops differences covered by an entry; returns what remains.
    pub fn filter(&self, diffs: Vec<String>) -> Vec<String> {
        diffs
            .into_iter()
            .filter(
                |d| match self.entries.iter().position(|(_, p, _)| glob(p, d)) {
                    Some(i) => {
                        self.used.borrow_mut().insert(i);
                        false
                    }
                    None => true,
                },
            )
            .collect()
    }

    pub fn count(&self) -> usize {
        self.entries.len()
    }

    /// Entries that matched nothing over a whole suite run.
    pub fn unused(&self) -> Vec<String> {
        let used = self.used.borrow();
        self.entries
            .iter()
            .enumerate()
            .filter(|(i, _)| !used.contains(i) && !self.off_gate.contains(i))
            .map(|(_, (s, p, _))| format!("{s}: {p}"))
            .collect()
    }
}

fn glob(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    let Some((first, rest)) = parts.split_first() else {
        return text.is_empty();
    };
    let Some(mut remaining) = text.strip_prefix(first) else {
        return false;
    };
    for (i, part) in rest.iter().enumerate() {
        let last = i + 1 == rest.len();
        if last {
            return part.is_empty() || remaining.ends_with(part);
        }
        match remaining.find(part) {
            Some(at) => remaining = &remaining[at + part.len()..],
            None => return false,
        }
    }
    remaining.is_empty()
}

/// Top-level length-delimited protobuf field `number` as UTF-8 (template `qfmt` = 1, `afmt` = 2).
fn proto_string(bytes: &[u8], number: u64) -> Option<String> {
    let mut at = 0;
    let varint = |at: &mut usize| -> Option<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *bytes.get(*at)?;
            *at += 1;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(v);
            }
        }
        None
    };
    while at < bytes.len() {
        let tag = varint(&mut at)?;
        match tag & 7 {
            0 => {
                varint(&mut at)?;
            }
            1 => at += 8,
            5 => at += 4,
            2 => {
                let n = usize::try_from(varint(&mut at)?).ok()?;
                let body = bytes.get(at..at + n)?;
                if tag >> 3 == number {
                    return String::from_utf8(body.to_vec()).ok();
                }
                at += n;
            }
            _ => return None,
        }
    }
    None
}

/// What a package must carry, independent of ids and of how an importer names or merges
/// notetypes: notes by GUID with their notetype's shape, cards with deck name and
/// scheduling state, and each card's review history.
///
/// Review-day due dates count days since the collection's creation, and importers shift
/// them between collections created on different days; compared is the due date as days
/// from today (`now_secs`), which a correct import preserves.
pub fn content(conn: &Connection, now_secs: i64) -> Result<Value, String> {
    let today = i64::from(
        mata_core::sched_days_elapsed(conn, now_secs).map_err(|e| format!("days elapsed: {e}"))?,
    );
    let q = |sql: &str| -> Result<Vec<Map<String, Value>>, String> {
        let mut stmt = conn.prepare(sql).map_err(|e| format!("{sql}: {e}"))?;
        let names: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
        let mut out = Vec::new();
        let mut rows = stmt.query([]).map_err(|e| format!("{sql}: {e}"))?;
        while let Some(row) = rows.next().map_err(|e| format!("{sql}: {e}"))? {
            let mut m = Map::new();
            for (i, n) in names.iter().enumerate() {
                m.insert(
                    n.clone(),
                    cell(row.get_ref(i).map_err(|e| format!("{sql}: {e}"))?),
                );
            }
            out.push(m);
        }
        Ok(out)
    };
    let mut fields: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    for r in q("SELECT ntid, name FROM fields ORDER BY ntid, ord")? {
        fields
            .entry(int(&r, "ntid"))
            .or_default()
            .push(r["name"].clone());
    }
    let mut templates: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    for r in q("SELECT ntid, name, config FROM templates ORDER BY ntid, ord")? {
        let blob = unhex(text(&r, "config").strip_prefix("blob:").unwrap_or_default());
        templates
            .entry(int(&r, "ntid"))
            .or_default()
            .push(serde_json::json!({
                "name": r["name"],
                "qfmt": proto_string(&blob, 1),
                "afmt": proto_string(&blob, 2),
            }));
    }
    let decks: BTreeMap<i64, Value> = q("SELECT id, name FROM decks")?
        .into_iter()
        .map(|r| (int(&r, "id"), r["name"].clone()))
        .collect();
    let mut revlog: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    for mut r in q("SELECT cid, ease, ivl, lastIvl, factor, time, type FROM revlog ORDER BY id")? {
        let cid = int(&r, "cid");
        r.remove("cid");
        revlog.entry(cid).or_default().push(Value::Object(r));
    }
    let mut cards: BTreeMap<i64, Vec<Value>> = BTreeMap::new();
    for mut r in q(
        "SELECT id, nid, did, ord, type, queue, due, ivl, factor, reps, lapses, left, odue, flags FROM cards ORDER BY nid, ord",
    )? {
        let (id, nid) = (int(&r, "id"), int(&r, "nid"));
        let did = int(&r, "did");
        r.insert(
            "did".to_string(),
            decks.get(&did).cloned().unwrap_or(Value::from(did)),
        );
        let (queue, ctype) = (int(&r, "queue"), int(&r, "type"));
        if matches!(queue, 2 | 3) || ctype == 2 {
            let rel = int(&r, "due") - today;
            r.insert("due".to_string(), Value::String(format!("today{rel:+}")));
        }
        if ctype == 2 && int(&r, "odue") != 0 {
            let rel = int(&r, "odue") - today;
            r.insert("odue".to_string(), Value::String(format!("today{rel:+}")));
        }
        r.insert(
            "revlog".to_string(),
            Value::Array(revlog.remove(&id).unwrap_or_default()),
        );
        r.remove("id");
        r.remove("nid");
        cards.entry(nid).or_default().push(Value::Object(r));
    }
    let mut notes = Map::new();
    for r in q("SELECT id, guid, mid, flds, tags, sfld, csum, flags, data FROM notes")? {
        let (id, mid) = (int(&r, "id"), int(&r, "mid"));
        notes.insert(
            text(&r, "guid"),
            serde_json::json!({
                "fields": fields.get(&mid),
                "templates": templates.get(&mid),
                "flds": r["flds"], "tags": r["tags"], "sfld": r["sfld"], "csum": r["csum"],
                "flags": r["flags"], "data": r["data"],
                "cards": cards.remove(&id).unwrap_or_default(),
            }),
        );
    }
    Ok(Value::Object(notes))
}

/// Opens a copy of a collection another process held (with its WAL), so SQLite can
/// recover committed transactions even though the owner was killed or holds a lock.
pub fn open_copy(path: &Path, into: &Path) -> Result<Connection, String> {
    std::fs::create_dir_all(into).map_err(|e| format!("create {}: {e}", into.display()))?;
    let name = path
        .file_name()
        .ok_or_else(|| format!("{} has no file name", path.display()))?;
    let dst = into.join(name);
    for suffix in ["", "-wal"] {
        let src = path.with_file_name(format!("{}{suffix}", name.to_string_lossy()));
        if src.exists() {
            let to = dst.with_file_name(format!("{}{suffix}", name.to_string_lossy()));
            std::fs::copy(&src, &to).map_err(|e| format!("copy {}: {e}", src.display()))?;
        }
    }
    let conn = Connection::open(&dst).map_err(|e| format!("open {}: {e}", dst.display()))?;
    mata_core::register_anki_collations(&conn).map_err(|e| format!("collations: {e}"))?;
    Ok(conn)
}

impl Divergences {
    /// One entry that can never match: for the canary proving stale entries are reported.
    pub fn stale_canary() -> Self {
        Self {
            entries: vec![(
                "diff/canaries".to_string(),
                "never-matches".to_string(),
                "canary".to_string(),
            )],
            off_gate: Default::default(),
            used: Default::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::glob;

    #[test]
    fn glob_matches() {
        assert!(glob("notes[*].sfld", "notes[\"note#1\"].sfld"));
        assert!(glob("config[*]", "config[\"x\"]"));
        assert!(!glob("notes[*].sfld", "notes[1].csum"));
        assert!(glob("a", "a"));
        assert!(!glob("a", "ab"));
    }
}
