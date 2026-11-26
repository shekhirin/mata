//! Anki's legacy "schema 11" JSON for notetypes, decks and deck configs.
//!
//! Schema v18 stores these objects as protobuf rows, but upstream still speaks
//! schema 11 JSON on the wire (`/sync/applyChanges`) and in legacy `.apkg`/`.colpkg`
//! files (`col.models`, `col.decks`, `col.dconf`). The key names, value encodings
//! and defaults here follow upstream's interface exactly; keys this module does not
//! model round-trip through each protobuf's `other` field as a JSON object, which is
//! where upstream keeps them too.
//!
//! Decoding follows upstream's tolerance: keys upstream requires must be present,
//! while keys upstream reads with `default_on_invalid` fall back to their default
//! when they carry the wrong JSON type, because older clients do send such values.

use std::collections::BTreeMap;

use serde_json::{Map, Number, Value, json};

use crate::error::{MataError, MataResult};
use crate::schema_proto::{
    CARD_REQUIREMENT_ALL, CARD_REQUIREMENT_ANY, CARD_REQUIREMENT_NONE, CardRequirement, DayLimit,
    DeckCommon, DeckConfigProto, DeckKind, FieldConfig, FilteredDeck, FilteredSearchTerm,
    NOTETYPE_KIND_CLOZE, NOTETYPE_KIND_NORMAL, NormalDeck, NotetypeConfig, TemplateConfig,
    deck_kind, decode_deck_common, decode_deck_config, decode_deck_kind, decode_field_config,
    decode_notetype_config, decode_template_config, encode_deck_common, encode_deck_config,
    encode_deck_kind, encode_field_config, encode_notetype_config, encode_template_config,
};
use crate::sync_support::{
    SyncDeckConfigRow, SyncDeckRow, SyncFieldRow, SyncNotetypeRow, SyncTemplateRow,
};

/// Separator between deck name components in Schema v18 `decks.name`.
pub const DECK_NAME_SEPARATOR: char = '\x1f';
/// Separator between deck name components as users and schema 11 JSON see them.
pub const HUMAN_DECK_NAME_SEPARATOR: &str = "::";

/// Converts a `::`-separated deck name to the `\x1f`-separated form Schema v18
/// stores, normalizing each component as upstream does (`decks/name.rs`).
///
/// Stripping ASCII control characters matters for correctness, not just tidiness:
/// a stray `\x1f` inside a component would otherwise become a hierarchy separator
/// and the name would not round-trip.
pub fn native_deck_name(human: &str) -> String {
    human
        .split(HUMAN_DECK_NAME_SEPARATOR)
        .map(normalized_deck_name_component)
        .collect::<Vec<_>>()
        .join(&DECK_NAME_SEPARATOR.to_string())
}

/// Re-normalizes an already `\x1f`-separated name, component by component.
/// Upstream applies this whenever a deck is added or updated, so names arriving
/// over sync or from packages converge on the same stored form.
pub fn normalize_native_deck_name(native: &str) -> String {
    native
        .split(DECK_NAME_SEPARATOR)
        .map(normalized_deck_name_component)
        .collect::<Vec<_>>()
        .join(&DECK_NAME_SEPARATOR.to_string())
}

fn normalized_deck_name_component(component: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let cleaned: String = component
        .nfc()
        .filter(|c| !c.is_ascii_control())
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == ':');
    if trimmed.is_empty() {
        "blank".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn human_deck_name(native: &str) -> String {
    native.replace(DECK_NAME_SEPARATOR, HUMAN_DECK_NAME_SEPARATOR)
}

/// A Schema v18 notetype with its field and template rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotetypeRows {
    pub notetype: SyncNotetypeRow,
    pub fields: Vec<SyncFieldRow>,
    pub templates: Vec<SyncTemplateRow>,
}

// ---------------------------------------------------------------------------
// JSON value helpers
// ---------------------------------------------------------------------------

fn invalid(what: &str) -> MataError {
    MataError::InvalidInput(format!("invalid schema 11 JSON: {what}"))
}

fn object<'a>(value: &'a Value, what: &str) -> MataResult<&'a Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| invalid(&format!("{what} must be an object")))
}

fn required<'a>(obj: &'a Map<String, Value>, key: &str, what: &str) -> MataResult<&'a Value> {
    obj.get(key)
        .ok_or_else(|| invalid(&format!("{what} is missing `{key}`")))
}

/// Upstream reads ids and timestamps with `deserialize_number_from_string`.
fn number_or_string_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn required_i64(obj: &Map<String, Value>, key: &str, what: &str) -> MataResult<i64> {
    number_or_string_i64(required(obj, key, what)?)
        .ok_or_else(|| invalid(&format!("{what}.{key} must be an integer")))
}

fn strict_i64(obj: &Map<String, Value>, key: &str, what: &str) -> MataResult<i64> {
    required(obj, key, what)?
        .as_i64()
        .ok_or_else(|| invalid(&format!("{what}.{key} must be an integer")))
}

fn required_string(obj: &Map<String, Value>, key: &str, what: &str) -> MataResult<String> {
    required(obj, key, what)?
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| invalid(&format!("{what}.{key} must be a string")))
}

fn required_bool(obj: &Map<String, Value>, key: &str, what: &str) -> MataResult<bool> {
    required(obj, key, what)?
        .as_bool()
        .ok_or_else(|| invalid(&format!("{what}.{key} must be a boolean")))
}

fn required_f32(obj: &Map<String, Value>, key: &str, what: &str) -> MataResult<f32> {
    required(obj, key, what)?
        .as_f64()
        .map(|f| f as f32)
        .ok_or_else(|| invalid(&format!("{what}.{key} must be a number")))
}

/// Upstream's `deserialize_bool_from_anything`: legacy clients wrote 0/1 and strings.
fn loose_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" | "" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn required_loose_bool(obj: &Map<String, Value>, key: &str, what: &str) -> MataResult<bool> {
    loose_bool(required(obj, key, what)?)
        .ok_or_else(|| invalid(&format!("{what}.{key} must be a boolean")))
}

fn opt_str(obj: &Map<String, Value>, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn opt_bool(obj: &Map<String, Value>, key: &str) -> bool {
    obj.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn opt_u32(obj: &Map<String, Value>, key: &str) -> Option<u32> {
    obj.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

fn opt_i64(obj: &Map<String, Value>, key: &str) -> Option<i64> {
    obj.get(key).and_then(Value::as_i64)
}

fn opt_f32(obj: &Map<String, Value>, key: &str) -> Option<f32> {
    obj.get(key).and_then(Value::as_f64).map(|f| f as f32)
}

fn f32_list(value: Option<&Value>) -> Option<Vec<f32>> {
    value?
        .as_array()?
        .iter()
        .map(|v| v.as_f64().map(|f| f as f32))
        .collect()
}

/// Emits an `f32` with its shortest decimal form ("1.3", not "1.2999999523..."),
/// matching how upstream's serde writes `f32` fields.
fn f32_value(value: f32) -> Value {
    if !value.is_finite() {
        return Value::Null;
    }
    value
        .to_string()
        .parse::<f64>()
        .ok()
        .and_then(Number::from_f64)
        .map_or(Value::Null, Value::Number)
}

fn f32_list_value(values: &[f32]) -> Value {
    Value::Array(values.iter().copied().map(f32_value).collect())
}

fn id_or_null(id: i64) -> Value {
    if id == 0 { Value::Null } else { json!(id) }
}

/// Unmodelled keys, stored as a JSON object in the protobuf `other` field.
fn other_from(obj: &Map<String, Value>, reserved: &[&str]) -> Vec<u8> {
    let extra: BTreeMap<&String, &Value> = obj
        .iter()
        .filter(|(key, _)| !reserved.contains(&key.as_str()))
        .collect();
    if extra.is_empty() {
        Vec::new()
    } else {
        serde_json::to_vec(&extra).unwrap_or_default()
    }
}

/// Merges keys from a protobuf `other` field back into `obj`. Reserved keys are
/// skipped so a stale copy can never override a modelled value; a corrupt `other`
/// is dropped, as upstream does, rather than failing the whole object.
fn merge_other(obj: &mut Map<String, Value>, other: &[u8], reserved: &[&str]) {
    if other.is_empty() {
        return;
    }
    if let Ok(Value::Object(extra)) = serde_json::from_slice::<Value>(other) {
        for (key, value) in extra {
            if !reserved.contains(&key.as_str()) && !obj.contains_key(&key) {
                obj.insert(key, value);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Notetypes
// ---------------------------------------------------------------------------

const RESERVED_NOTETYPE_KEYS: &[&str] = &[
    "id",
    "name",
    "type",
    "mod",
    "usn",
    "sortf",
    "did",
    "tmpls",
    "flds",
    "css",
    "latexPre",
    "latexPost",
    "latexsvg",
    "req",
    "originalStockKind",
    "originalId",
];
const RESERVED_FIELD_KEYS: &[&str] = &[
    "name",
    "ord",
    "sticky",
    "rtl",
    "font",
    "size",
    "description",
    "plainText",
    "collapsed",
    "excludeFromSearch",
    "id",
    "tag",
    "preventDeletion",
];
const RESERVED_TEMPLATE_KEYS: &[&str] = &[
    "name", "ord", "qfmt", "afmt", "bqfmt", "bafmt", "did", "bfont", "bsize", "id",
];

fn requirement_kind_name(kind: i32) -> &'static str {
    match kind {
        CARD_REQUIREMENT_ANY => "any",
        CARD_REQUIREMENT_ALL => "all",
        _ => "none",
    }
}

pub fn notetype_to_schema11(rows: &NotetypeRows) -> MataResult<Value> {
    let nt = &rows.notetype;
    let cfg = decode_notetype_config(&nt.config)?;
    let mut flds = Vec::with_capacity(rows.fields.len());
    for field in &rows.fields {
        let fc = decode_field_config(&field.config)?;
        let mut obj = Map::new();
        obj.insert("name".into(), json!(field.name));
        obj.insert("ord".into(), json!(field.ord));
        obj.insert("sticky".into(), json!(fc.sticky));
        obj.insert("rtl".into(), json!(fc.rtl));
        obj.insert("font".into(), json!(fc.font_name));
        obj.insert("size".into(), json!(fc.font_size));
        obj.insert("description".into(), json!(fc.description));
        obj.insert("plainText".into(), json!(fc.plain_text));
        obj.insert("collapsed".into(), json!(fc.collapsed));
        obj.insert("excludeFromSearch".into(), json!(fc.exclude_from_search));
        obj.insert("id".into(), json!(fc.id));
        obj.insert("tag".into(), json!(fc.tag));
        obj.insert("preventDeletion".into(), json!(fc.prevent_deletion));
        merge_other(&mut obj, &fc.other, RESERVED_FIELD_KEYS);
        flds.push(Value::Object(obj));
    }
    let mut tmpls = Vec::with_capacity(rows.templates.len());
    for template in &rows.templates {
        let (tc, _) = decode_template_config(&template.name, &template.config)?;
        let mut obj = Map::new();
        obj.insert("name".into(), json!(template.name));
        obj.insert("ord".into(), json!(template.ord));
        obj.insert("qfmt".into(), json!(tc.q_format));
        obj.insert("afmt".into(), json!(tc.a_format));
        obj.insert("bqfmt".into(), json!(tc.q_format_browser));
        obj.insert("bafmt".into(), json!(tc.a_format_browser));
        obj.insert(
            "did".into(),
            if tc.target_deck_id > 0 {
                json!(tc.target_deck_id)
            } else {
                Value::Null
            },
        );
        obj.insert("bfont".into(), json!(tc.browser_font_name));
        obj.insert("bsize".into(), json!(tc.browser_font_size));
        obj.insert("id".into(), json!(tc.id));
        merge_other(&mut obj, &tc.other, RESERVED_TEMPLATE_KEYS);
        tmpls.push(Value::Object(obj));
    }
    let req: Vec<Value> = cfg
        .reqs
        .iter()
        .map(|r| json!([r.card_ord, requirement_kind_name(r.kind), r.field_ords]))
        .collect();

    let mut obj = Map::new();
    obj.insert("id".into(), json!(nt.id));
    obj.insert("name".into(), json!(nt.name));
    obj.insert(
        "type".into(),
        json!(if cfg.kind == NOTETYPE_KIND_CLOZE {
            NOTETYPE_KIND_CLOZE
        } else {
            NOTETYPE_KIND_NORMAL
        }),
    );
    obj.insert("mod".into(), json!(nt.mtime_secs));
    obj.insert("usn".into(), json!(nt.usn));
    obj.insert("sortf".into(), json!(cfg.sort_field_idx));
    obj.insert("did".into(), id_or_null(cfg.target_deck_id_unused));
    obj.insert("tmpls".into(), Value::Array(tmpls));
    obj.insert("flds".into(), Value::Array(flds));
    obj.insert("css".into(), json!(cfg.css));
    obj.insert("latexPre".into(), json!(cfg.latex_pre));
    obj.insert("latexPost".into(), json!(cfg.latex_post));
    obj.insert("latexsvg".into(), json!(cfg.latex_svg));
    obj.insert("req".into(), Value::Array(req));
    if cfg.original_stock_kind != 0 {
        obj.insert("originalStockKind".into(), json!(cfg.original_stock_kind));
    }
    if let Some(original_id) = cfg.original_id {
        obj.insert("originalId".into(), json!(original_id));
    }
    merge_other(&mut obj, &cfg.other, RESERVED_NOTETYPE_KEYS);
    Ok(Value::Object(obj))
}

fn requirement_from_schema11(value: &Value) -> Option<CardRequirement> {
    let parts = value.as_array()?;
    let [card_ord, kind, field_ords] = parts.as_slice() else {
        return None;
    };
    let kind = match kind.as_str()? {
        "any" => CARD_REQUIREMENT_ANY,
        "all" => CARD_REQUIREMENT_ALL,
        "none" => CARD_REQUIREMENT_NONE,
        _ => return None,
    };
    Some(CardRequirement {
        card_ord: u32::try_from(card_ord.as_u64()?).ok()?,
        kind,
        field_ords: field_ords
            .as_array()?
            .iter()
            .map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
            .collect::<Option<Vec<_>>>()?,
    })
}

/// Field and template `ord`s are their positions, as upstream rewrites them on save.
pub fn notetype_from_schema11(value: &Value) -> MataResult<NotetypeRows> {
    let what = "notetype";
    let obj = object(value, what)?;
    let id = required_i64(obj, "id", what)?;
    let name = required_string(obj, "name", what)?;
    let kind = match strict_i64(obj, "type", what)? {
        0 => NOTETYPE_KIND_NORMAL,
        1 => NOTETYPE_KIND_CLOZE,
        other => {
            return Err(invalid(&format!(
                "notetype.type {other} is neither 0 nor 1"
            )));
        }
    };
    let mtime_secs = strict_i64(obj, "mod", what)?;
    let usn = strict_i64(obj, "usn", what)?;
    let sort_field_idx = u32::try_from(strict_i64(obj, "sortf", what)?)
        .map_err(|_| invalid("notetype.sortf must be non-negative"))?;
    let did = required(obj, "did", what)?.as_i64().unwrap_or(0);
    let css = required(obj, "css", what)?
        .as_str()
        .unwrap_or_default()
        .to_string();
    let reqs = match obj.get("req") {
        Some(Value::Array(items)) => items
            .iter()
            .map(requirement_from_schema11)
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let cfg = NotetypeConfig {
        kind,
        sort_field_idx,
        css,
        target_deck_id_unused: did,
        latex_pre: opt_str(obj, "latexPre"),
        latex_post: opt_str(obj, "latexPost"),
        latex_svg: opt_bool(obj, "latexsvg"),
        reqs,
        original_stock_kind: obj
            .get("originalStockKind")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())
            .unwrap_or(0),
        original_id: opt_i64(obj, "originalId"),
        other: other_from(obj, RESERVED_NOTETYPE_KEYS),
    };

    let flds = required(obj, "flds", what)?
        .as_array()
        .ok_or_else(|| invalid("notetype.flds must be an array"))?;
    let mut fields = Vec::with_capacity(flds.len());
    for (ord, field) in flds.iter().enumerate() {
        let what = "notetype field";
        let fo = object(field, what)?;
        let fc = FieldConfig {
            sticky: required_loose_bool(fo, "sticky", what)?,
            rtl: required_loose_bool(fo, "rtl", what)?,
            font_name: required_string(fo, "font", what)?,
            font_size: u32::try_from(strict_i64(fo, "size", what)?)
                .map_err(|_| invalid("notetype field size must be non-negative"))?,
            description: opt_str(fo, "description"),
            plain_text: opt_bool(fo, "plainText"),
            collapsed: opt_bool(fo, "collapsed"),
            exclude_from_search: opt_bool(fo, "excludeFromSearch"),
            id: opt_i64(fo, "id"),
            tag: opt_u32(fo, "tag"),
            prevent_deletion: opt_bool(fo, "preventDeletion"),
            other: other_from(fo, RESERVED_FIELD_KEYS),
        };
        fields.push(SyncFieldRow {
            ntid: id,
            ord: ord as i64,
            name: required_string(fo, "name", what)?,
            config: encode_field_config(&fc),
        });
    }

    let tmpls = required(obj, "tmpls", what)?
        .as_array()
        .ok_or_else(|| invalid("notetype.tmpls must be an array"))?;
    let mut templates = Vec::with_capacity(tmpls.len());
    for (ord, template) in tmpls.iter().enumerate() {
        let what = "notetype template";
        let to = object(template, what)?;
        let tc = TemplateConfig {
            q_format: required_string(to, "qfmt", what)?,
            a_format: opt_str(to, "afmt"),
            q_format_browser: opt_str(to, "bqfmt"),
            a_format_browser: opt_str(to, "bafmt"),
            target_deck_id: opt_i64(to, "did").unwrap_or(0),
            browser_font_name: opt_str(to, "bfont"),
            browser_font_size: opt_u32(to, "bsize")
                .filter(|n| *n <= u32::from(u8::MAX))
                .unwrap_or(0),
            id: opt_i64(to, "id"),
            other: other_from(to, RESERVED_TEMPLATE_KEYS),
        };
        // Schema 11 templates carry no timestamps; upstream stores 0/0 for them.
        templates.push(SyncTemplateRow {
            ntid: id,
            ord: ord as i64,
            name: required_string(to, "name", what)?,
            mtime_secs: 0,
            usn: 0,
            config: encode_template_config(&tc),
        });
    }

    Ok(NotetypeRows {
        notetype: SyncNotetypeRow {
            id,
            name,
            mtime_secs,
            usn,
            config: encode_notetype_config(&cfg),
        },
        fields,
        templates,
    })
}

// ---------------------------------------------------------------------------
// Decks
// ---------------------------------------------------------------------------

const RESERVED_DECK_KEYS: &[&str] = &[
    "id",
    "mod",
    "name",
    "usn",
    "lrnToday",
    "revToday",
    "newToday",
    "timeToday",
    "collapsed",
    "browserCollapsed",
    "desc",
    "md",
    "dyn",
    "conf",
    "extendNew",
    "extendRev",
    "reviewLimit",
    "newLimit",
    "reviewLimitToday",
    "newLimitToday",
    "desiredRetention",
    "resched",
    "terms",
    "separate",
    "delays",
    "previewDelay",
    "previewAgainSecs",
    "previewHardSecs",
    "previewGoodSecs",
    "return",
];

fn day_limit_value(limit: Option<DayLimit>) -> Value {
    limit.map_or(Value::Null, |l| json!({"limit": l.limit, "today": l.today}))
}

fn day_limit_from(value: Option<&Value>) -> Option<DayLimit> {
    let obj = value?.as_object()?;
    Some(DayLimit {
        limit: opt_u32(obj, "limit").unwrap_or(0),
        today: opt_u32(obj, "today").unwrap_or(0),
    })
}

pub fn deck_to_schema11(row: &SyncDeckRow) -> MataResult<Value> {
    let common = decode_deck_common(&row.common)?;
    let kind = decode_deck_kind(&row.kind)?;
    let day = common.last_day_studied;
    let mut obj = Map::new();
    obj.insert("id".into(), json!(row.id));
    obj.insert("mod".into(), json!(row.mtime_secs));
    obj.insert("name".into(), json!(human_deck_name(&row.name)));
    obj.insert("usn".into(), json!(row.usn));
    obj.insert("lrnToday".into(), json!([day, common.learning_studied]));
    obj.insert("revToday".into(), json!([day, common.review_studied]));
    obj.insert("newToday".into(), json!([day, common.new_studied]));
    obj.insert(
        "timeToday".into(),
        json!([day, common.milliseconds_studied]),
    );
    obj.insert("collapsed".into(), json!(common.study_collapsed));
    obj.insert("browserCollapsed".into(), json!(common.browser_collapsed));
    match kind.kind {
        Some(deck_kind::Kind::Normal(normal)) => {
            obj.insert("desc".into(), json!(normal.description));
            if normal.markdown_description {
                obj.insert("md".into(), json!(true));
            }
            obj.insert("dyn".into(), json!(0));
            obj.insert("conf".into(), json!(normal.config_id));
            obj.insert("extendNew".into(), json!(normal.extend_new));
            obj.insert("extendRev".into(), json!(normal.extend_review));
            obj.insert("reviewLimit".into(), json!(normal.review_limit));
            obj.insert("newLimit".into(), json!(normal.new_limit));
            obj.insert(
                "reviewLimitToday".into(),
                day_limit_value(normal.review_limit_today),
            );
            obj.insert(
                "newLimitToday".into(),
                day_limit_value(normal.new_limit_today),
            );
            // Schema 11 stores the override as an integer percentage.
            obj.insert(
                "desiredRetention".into(),
                json!(normal.desired_retention.map(|r| (r * 100.0) as u32)),
            );
        }
        Some(deck_kind::Kind::Filtered(filtered)) => {
            obj.insert("desc".into(), json!(""));
            obj.insert("dyn".into(), json!(1));
            obj.insert("resched".into(), json!(filtered.reschedule));
            let terms: Vec<Value> = filtered
                .search_terms
                .iter()
                .map(|t| json!([t.search, t.limit, t.order]))
                .collect();
            obj.insert("terms".into(), Value::Array(terms));
            // Unused, but older clients require the key.
            obj.insert("separate".into(), json!(true));
            obj.insert(
                "delays".into(),
                if filtered.delays.is_empty() {
                    Value::Null
                } else {
                    f32_list_value(&filtered.delays)
                },
            );
            obj.insert("previewDelay".into(), json!(filtered.preview_delay));
            obj.insert(
                "previewAgainSecs".into(),
                json!(filtered.preview_again_secs),
            );
            obj.insert("previewHardSecs".into(), json!(filtered.preview_hard_secs));
            obj.insert("previewGoodSecs".into(), json!(filtered.preview_good_secs));
        }
        None => unreachable!("decode_deck_kind rejects an empty kind container"),
    }
    merge_other(&mut obj, &common.other, RESERVED_DECK_KEYS);
    Ok(Value::Object(obj))
}

/// `[day, amount]`; upstream tolerates short or malformed arrays as zeros.
fn today_pair(obj: &Map<String, Value>, key: &str) -> MataResult<(i64, i64)> {
    let items = required(obj, key, "deck")?
        .as_array()
        .ok_or_else(|| invalid(&format!("deck.{key} must be an array")))?;
    let amount = items.get(1).and_then(Value::as_i64).unwrap_or(0);
    let day = items.first().and_then(Value::as_i64).unwrap_or(0);
    Ok((day, amount))
}

pub fn deck_from_schema11(value: &Value) -> MataResult<SyncDeckRow> {
    let what = "deck";
    let obj = object(value, what)?;
    let is_filtered = match required(obj, "dyn", what)? {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() == Some(1),
        _ => return Err(invalid("deck.dyn must be a boolean or integer")),
    };
    let id = required_i64(obj, "id", what)?;
    let mtime_secs = obj.get("mod").and_then(number_or_string_i64).unwrap_or(0);
    let name = required_string(obj, "name", what)?;
    let usn = strict_i64(obj, "usn", what)?;

    // Study counters for earlier days are stale once folded into one `last_day_studied`.
    let (lrn_day, lrn) = today_pair(obj, "lrnToday")?;
    let (rev_day, rev) = today_pair(obj, "revToday")?;
    let (new_day, new) = today_pair(obj, "newToday")?;
    let (time_day, time) = today_pair(obj, "timeToday")?;
    let max_day = time_day.max(new_day).max(rev_day);
    let on_max = |day: i64, amount: i64| if day == max_day { amount } else { 0 };
    let common = DeckCommon {
        study_collapsed: required_bool(obj, "collapsed", what)?,
        browser_collapsed: opt_bool(obj, "browserCollapsed"),
        last_day_studied: u32::try_from(max_day).unwrap_or(0),
        new_studied: on_max(new_day, new) as i32,
        review_studied: on_max(rev_day, rev) as i32,
        learning_studied: on_max(lrn_day, lrn) as i32,
        milliseconds_studied: time as i32,
        other: other_from(obj, RESERVED_DECK_KEYS),
    };

    let kind = if is_filtered {
        let terms = required(obj, "terms", what)?
            .as_array()
            .ok_or_else(|| invalid("deck.terms must be an array"))?;
        let mut search_terms = Vec::with_capacity(terms.len());
        for term in terms {
            let parts = term
                .as_array()
                .filter(|p| p.len() == 3)
                .ok_or_else(|| invalid("deck.terms entries must be [search, limit, order]"))?;
            search_terms.push(FilteredSearchTerm {
                search: parts[0]
                    .as_str()
                    .ok_or_else(|| invalid("filtered search must be a string"))?
                    .to_string(),
                limit: number_or_string_i64(&parts[1])
                    .ok_or_else(|| invalid("filtered limit must be an integer"))?
                    .max(0) as u32,
                order: parts[2]
                    .as_i64()
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| invalid("filtered order must be an integer"))?,
            });
        }
        DeckKind {
            kind: Some(deck_kind::Kind::Filtered(FilteredDeck {
                reschedule: required_loose_bool(obj, "resched", what)?,
                search_terms,
                delays: f32_list(obj.get("delays")).unwrap_or_default(),
                preview_delay: opt_u32(obj, "previewDelay").unwrap_or(0),
                preview_again_secs: opt_u32(obj, "previewAgainSecs").unwrap_or(0),
                preview_hard_secs: opt_u32(obj, "previewHardSecs").unwrap_or(0),
                preview_good_secs: opt_u32(obj, "previewGoodSecs").unwrap_or(0),
            })),
        }
    } else {
        DeckKind {
            kind: Some(deck_kind::Kind::Normal(NormalDeck {
                config_id: required_i64(obj, "conf", what)?,
                extend_new: opt_i64(obj, "extendNew").unwrap_or(0).max(0) as u32,
                extend_review: opt_i64(obj, "extendRev").unwrap_or(0).max(0) as u32,
                description: opt_str(obj, "desc"),
                markdown_description: opt_bool(obj, "md"),
                review_limit: opt_u32(obj, "reviewLimit"),
                new_limit: opt_u32(obj, "newLimit"),
                review_limit_today: day_limit_from(obj.get("reviewLimitToday")),
                new_limit_today: day_limit_from(obj.get("newLimitToday")),
                desired_retention: opt_u32(obj, "desiredRetention").map(|p| p as f32 / 100.0),
            })),
        }
    };

    Ok(SyncDeckRow {
        id,
        name: native_deck_name(&name),
        mtime_secs,
        usn,
        common: encode_deck_common(&common),
        kind: encode_deck_kind(&kind),
    })
}

// ---------------------------------------------------------------------------
// Deck configs
// ---------------------------------------------------------------------------

const RESERVED_DECKCONF_KEYS: &[&str] = &[
    "id",
    "mod",
    "name",
    "usn",
    "maxTaken",
    "autoplay",
    "timer",
    "replayq",
    "new",
    "rev",
    "lapse",
    "dyn",
    "newMix",
    "newPerDayMinimum",
    "interdayLearningMix",
    "reviewOrder",
    "newSortOrder",
    "newGatherPriority",
    "buryInterdayLearning",
    "fsrsWeights",
    "fsrsParams5",
    "fsrsParams6",
    "desiredRetention",
    "ignoreRevlogsBeforeDate",
    "easyDaysPercentages",
    "stopTimerOnAnswer",
    "secondsToShowQuestion",
    "secondsToShowAnswer",
    "questionAction",
    "answerAction",
    "waitForAudio",
    "sm2Retention",
    "weightSearch",
];
const RESERVED_DECKCONF_NEW_KEYS: &[&str] =
    &["bury", "delays", "initialFactor", "ints", "order", "perDay"];
const RESERVED_DECKCONF_REV_KEYS: &[&str] =
    &["bury", "ease4", "ivlFct", "maxIvl", "perDay", "hardFactor"];
const RESERVED_DECKCONF_LAPSE_KEYS: &[&str] =
    &["delays", "leechAction", "leechFails", "minInt", "mult"];

/// Schema 11 new-card `order`: 0 = random, 1 = due (upstream `NewCardInsertOrder` is
/// the reverse: 0 = due, 1 = random).
const SCHEMA11_NEW_ORDER_RANDOM: i64 = 0;
const SCHEMA11_NEW_ORDER_DUE: i64 = 1;
const NEW_CARD_INSERT_ORDER_DUE: i32 = 0;
const NEW_CARD_INSERT_ORDER_RANDOM: i32 = 1;

pub fn deck_config_to_schema11(row: &SyncDeckConfigRow) -> MataResult<Value> {
    let c = decode_deck_config(&row.config)?;
    // Unmodelled keys of the nested new/rev/lapse objects live under those names
    // inside the top-level `other`.
    let mut top_other: Map<String, Value> = if c.other.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice(&c.other) {
            Ok(Value::Object(map)) => map,
            _ => Map::new(),
        }
    };
    let mut nested_other = |key: &str| -> Vec<u8> {
        match top_other.remove(key) {
            Some(Value::Object(map)) => serde_json::to_vec(&map).unwrap_or_default(),
            _ => Vec::new(),
        }
    };
    let new_other = nested_other("new");
    let rev_other = nested_other("rev");
    let lapse_other = nested_other("lapse");
    let top_other = serde_json::to_vec(&top_other).unwrap_or_default();

    let mut new = Map::new();
    new.insert("bury".into(), json!(c.bury_new));
    new.insert("delays".into(), f32_list_value(&c.learn_steps));
    new.insert(
        "initialFactor".into(),
        json!((c.initial_ease * 1000.0) as u16),
    );
    new.insert(
        "ints".into(),
        json!([
            c.graduating_interval_good as u16,
            c.graduating_interval_easy as u16,
            0
        ]),
    );
    new.insert(
        "order".into(),
        json!(if c.new_card_insert_order == NEW_CARD_INSERT_ORDER_RANDOM {
            SCHEMA11_NEW_ORDER_RANDOM
        } else {
            SCHEMA11_NEW_ORDER_DUE
        }),
    );
    new.insert("perDay".into(), json!(c.new_per_day));
    merge_other(&mut new, &new_other, RESERVED_DECKCONF_NEW_KEYS);

    let mut rev = Map::new();
    rev.insert("bury".into(), json!(c.bury_reviews));
    rev.insert("ease4".into(), f32_value(c.easy_multiplier));
    rev.insert("ivlFct".into(), f32_value(c.interval_multiplier));
    rev.insert("maxIvl".into(), json!(c.maximum_review_interval));
    rev.insert("perDay".into(), json!(c.reviews_per_day));
    rev.insert("hardFactor".into(), f32_value(c.hard_multiplier));
    merge_other(&mut rev, &rev_other, RESERVED_DECKCONF_REV_KEYS);

    let mut lapse = Map::new();
    lapse.insert("delays".into(), f32_list_value(&c.relearn_steps));
    lapse.insert(
        "leechAction".into(),
        json!(if c.leech_action == 1 { 1 } else { 0 }),
    );
    lapse.insert("leechFails".into(), json!(c.leech_threshold));
    lapse.insert("minInt".into(), json!(c.minimum_lapse_interval));
    lapse.insert("mult".into(), f32_value(c.lapse_multiplier));
    merge_other(&mut lapse, &lapse_other, RESERVED_DECKCONF_LAPSE_KEYS);

    let mut obj = Map::new();
    obj.insert("id".into(), json!(row.id));
    obj.insert("mod".into(), json!(row.mtime_secs));
    obj.insert("name".into(), json!(row.name));
    obj.insert("usn".into(), json!(row.usn));
    obj.insert("maxTaken".into(), json!(c.cap_answer_time_to_secs));
    obj.insert("autoplay".into(), json!(!c.disable_autoplay));
    obj.insert("timer".into(), json!(u8::from(c.show_timer)));
    obj.insert(
        "replayq".into(),
        json!(!c.skip_question_when_replaying_answer),
    );
    obj.insert("new".into(), Value::Object(new));
    obj.insert("rev".into(), Value::Object(rev));
    obj.insert("lapse".into(), Value::Object(lapse));
    obj.insert("dyn".into(), json!(false));
    obj.insert("newMix".into(), json!(c.new_mix));
    obj.insert("newPerDayMinimum".into(), json!(c.new_per_day_minimum));
    obj.insert("interdayLearningMix".into(), json!(c.interday_learning_mix));
    obj.insert("reviewOrder".into(), json!(c.review_order));
    obj.insert("newSortOrder".into(), json!(c.new_card_sort_order));
    obj.insert(
        "newGatherPriority".into(),
        json!(c.new_card_gather_priority),
    );
    obj.insert(
        "buryInterdayLearning".into(),
        json!(c.bury_interday_learning),
    );
    obj.insert("fsrsWeights".into(), f32_list_value(&c.fsrs_params_4));
    obj.insert("fsrsParams5".into(), f32_list_value(&c.fsrs_params_5));
    obj.insert("fsrsParams6".into(), f32_list_value(&c.fsrs_params_6));
    obj.insert("desiredRetention".into(), f32_value(c.desired_retention));
    obj.insert(
        "ignoreRevlogsBeforeDate".into(),
        json!(c.ignore_revlogs_before_date),
    );
    obj.insert(
        "easyDaysPercentages".into(),
        f32_list_value(&c.easy_days_percentages),
    );
    obj.insert("stopTimerOnAnswer".into(), json!(c.stop_timer_on_answer));
    obj.insert(
        "secondsToShowQuestion".into(),
        f32_value(c.seconds_to_show_question),
    );
    obj.insert(
        "secondsToShowAnswer".into(),
        f32_value(c.seconds_to_show_answer),
    );
    obj.insert(
        "questionAction".into(),
        json!(if c.question_action == 1 { 1 } else { 0 }),
    );
    obj.insert(
        "answerAction".into(),
        json!(if (1..=4).contains(&c.answer_action) {
            c.answer_action
        } else {
            0
        }),
    );
    obj.insert("waitForAudio".into(), json!(c.wait_for_audio));
    obj.insert("sm2Retention".into(), f32_value(c.historical_retention));
    obj.insert("weightSearch".into(), json!(c.param_search));
    merge_other(&mut obj, &top_other, RESERVED_DECKCONF_KEYS);
    Ok(Value::Object(obj))
}

fn nested_object<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
    what: &str,
) -> MataResult<Option<&'a Map<String, Value>>> {
    Ok(required(obj, key, what)?.as_object())
}

pub fn deck_config_from_schema11(value: &Value) -> MataResult<SyncDeckConfigRow> {
    let what = "deck config";
    let obj = object(value, what)?;
    let id = required_i64(obj, "id", what)?;
    let mtime_secs = required_i64(obj, "mod", what)?;
    let name = required_string(obj, "name", what)?;
    let usn = strict_i64(obj, "usn", what)?;
    let max_taken = strict_i64(obj, "maxTaken", what)?;
    let autoplay = required_bool(obj, "autoplay", what)?;
    let timer = required(obj, "timer", what)?.as_u64().unwrap_or(0);

    // `new`, `rev` and `lapse` must be present, but are read with `default_on_invalid`:
    // a malformed object yields upstream's schema 11 defaults for that whole section.
    let new = nested_object(obj, "new", what)?;
    let rev = nested_object(obj, "rev", what)?;
    let lapse = nested_object(obj, "lapse", what)?;

    let (learn_steps, initial_ease, ints, insert_order, new_per_day, bury_new) = match new {
        Some(n) => {
            let ints = n
                .get("ints")
                .and_then(Value::as_array)
                .and_then(|v| {
                    let vals: Option<Vec<u16>> = v
                        .iter()
                        .map(|x| x.as_u64().and_then(|n| u16::try_from(n).ok()))
                        .collect();
                    vals.filter(|v| v.len() >= 2).map(|v| (v[0], v[1]))
                })
                .unwrap_or((1, 4));
            (
                f32_list(n.get("delays")).unwrap_or_default(),
                n.get("initialFactor")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid("deck config new.initialFactor must be an integer"))?
                    as f32
                    / 1000.0,
                ints,
                match n.get("order").and_then(Value::as_i64) {
                    Some(SCHEMA11_NEW_ORDER_RANDOM) => NEW_CARD_INSERT_ORDER_RANDOM,
                    _ => NEW_CARD_INSERT_ORDER_DUE,
                },
                opt_u32(n, "perDay").unwrap_or(0),
                opt_bool(n, "bury"),
            )
        }
        None => (
            vec![1.0, 10.0],
            2.5,
            (1, 4),
            NEW_CARD_INSERT_ORDER_DUE,
            20,
            false,
        ),
    };
    let (
        easy_multiplier,
        interval_multiplier,
        max_ivl,
        reviews_per_day,
        hard_multiplier,
        bury_reviews,
    ) = match rev {
        Some(r) => (
            required_f32(r, "ease4", "deck config rev")?,
            required_f32(r, "ivlFct", "deck config rev")?,
            u32::try_from(strict_i64(r, "maxIvl", "deck config rev")?)
                .map_err(|_| invalid("deck config rev.maxIvl must be non-negative"))?,
            opt_u32(r, "perDay").unwrap_or(0),
            opt_f32(r, "hardFactor").unwrap_or(1.2),
            opt_bool(r, "bury"),
        ),
        None => (1.3, 1.0, 36_500, 200, 1.2, false),
    };
    let (relearn_steps, leech_action, leech_threshold, min_lapse_ivl, lapse_mult) = match lapse {
        Some(l) => (
            f32_list(l.get("delays")).unwrap_or_default(),
            match l.get("leechAction").and_then(Value::as_i64) {
                Some(0) => 0,
                _ => 1,
            },
            u32::try_from(strict_i64(l, "leechFails", "deck config lapse")?)
                .map_err(|_| invalid("deck config lapse.leechFails must be non-negative"))?,
            u32::try_from(strict_i64(l, "minInt", "deck config lapse")?)
                .map_err(|_| invalid("deck config lapse.minInt must be non-negative"))?,
            required_f32(l, "mult", "deck config lapse")?,
        ),
        None => (vec![10.0], 1, 8, 1, 0.0),
    };

    let mut other: Map<String, Value> = obj
        .iter()
        .filter(|(key, _)| !RESERVED_DECKCONF_KEYS.contains(&key.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (key, section, reserved) in [
        ("new", new, RESERVED_DECKCONF_NEW_KEYS),
        ("rev", rev, RESERVED_DECKCONF_REV_KEYS),
        ("lapse", lapse, RESERVED_DECKCONF_LAPSE_KEYS),
    ] {
        if let Some(section) = section {
            let extra: Map<String, Value> = section
                .iter()
                .filter(|(k, _)| !reserved.contains(&k.as_str()))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            if !extra.is_empty() {
                other.insert(key.to_string(), Value::Object(extra));
            }
        }
    }
    let other = if other.is_empty() {
        Vec::new()
    } else {
        let sorted: BTreeMap<String, Value> = other.into_iter().collect();
        serde_json::to_vec(&sorted).unwrap_or_default()
    };

    let small_enum = |key: &str, max: i64| -> i32 {
        obj.get(key)
            .and_then(Value::as_i64)
            .filter(|n| (0..=max).contains(n))
            .unwrap_or(0) as i32
    };
    let cfg = DeckConfigProto {
        learn_steps,
        relearn_steps,
        fsrs_params_4: f32_list(obj.get("fsrsWeights")).unwrap_or_default(),
        fsrs_params_5: f32_list(obj.get("fsrsParams5")).unwrap_or_default(),
        fsrs_params_6: f32_list(obj.get("fsrsParams6")).unwrap_or_default(),
        new_per_day,
        reviews_per_day,
        new_per_day_minimum: opt_u32(obj, "newPerDayMinimum").unwrap_or(0),
        initial_ease,
        easy_multiplier,
        hard_multiplier,
        lapse_multiplier: lapse_mult,
        interval_multiplier,
        maximum_review_interval: max_ivl,
        minimum_lapse_interval: min_lapse_ivl,
        graduating_interval_good: u32::from(ints.0),
        graduating_interval_easy: u32::from(ints.1),
        new_card_insert_order: insert_order,
        new_card_gather_priority: obj
            .get("newGatherPriority")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
        new_card_sort_order: obj.get("newSortOrder").and_then(Value::as_i64).unwrap_or(0) as i32,
        new_mix: obj.get("newMix").and_then(Value::as_i64).unwrap_or(0) as i32,
        review_order: obj.get("reviewOrder").and_then(Value::as_i64).unwrap_or(0) as i32,
        interday_learning_mix: obj
            .get("interdayLearningMix")
            .and_then(Value::as_i64)
            .unwrap_or(0) as i32,
        leech_action,
        leech_threshold,
        disable_autoplay: !autoplay,
        cap_answer_time_to_secs: max_taken.max(0) as u32,
        show_timer: timer != 0,
        stop_timer_on_answer: opt_bool(obj, "stopTimerOnAnswer"),
        seconds_to_show_question: opt_f32(obj, "secondsToShowQuestion").unwrap_or(0.0),
        seconds_to_show_answer: opt_f32(obj, "secondsToShowAnswer").unwrap_or(0.0),
        question_action: small_enum("questionAction", 1),
        answer_action: small_enum("answerAction", 4),
        wait_for_audio: obj
            .get("waitForAudio")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        skip_question_when_replaying_answer: !opt_bool(obj, "replayq"),
        bury_new,
        bury_reviews,
        bury_interday_learning: opt_bool(obj, "buryInterdayLearning"),
        desired_retention: opt_f32(obj, "desiredRetention").unwrap_or(0.0),
        ignore_revlogs_before_date: opt_str(obj, "ignoreRevlogsBeforeDate"),
        easy_days_percentages: f32_list(obj.get("easyDaysPercentages")).unwrap_or_default(),
        historical_retention: opt_f32(obj, "sm2Retention").unwrap_or(0.0),
        param_search: opt_str(obj, "weightSearch"),
        other,
    };

    Ok(SyncDeckConfigRow {
        id,
        name,
        mtime_secs,
        usn,
        config: encode_deck_config(&cfg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_proto::{default_deck_common_bytes, default_deck_kind_bytes};

    // Cases mirror upstream's `decks/name.rs` `from_human` and `normalize` tests.
    #[test]
    fn native_deck_name_matches_upstream_normalization() {
        assert_eq!(native_deck_name("foo"), "foo");
        assert_eq!(native_deck_name("foo::bar"), "foo\x1fbar");
        assert_eq!(native_deck_name("foo::::baz"), "foo\x1fblank\x1fbaz");
        assert_eq!(native_deck_name("fo\x1fo::ba\nr"), "foo\x1fbar");
        assert_eq!(native_deck_name("fo\u{a}o\x1fbar"), "foobar");
        assert_eq!(native_deck_name("foo:::bar"), "foo\x1fbar");
        assert_eq!(native_deck_name("foo:::bar:baz: "), "foo\x1fbar:baz");
        // NFC: a decomposed "é" is stored composed.
        assert_eq!(native_deck_name("cafe\u{301}"), "caf\u{e9}");
    }

    #[test]
    fn normalize_native_deck_name_matches_upstream() {
        assert_eq!(normalize_native_deck_name("foo\x1fbar"), "foo\x1fbar");
        assert_eq!(normalize_native_deck_name("fo\x1fo::ba\nr"), "fo\x1fo::bar");
        assert_eq!(normalize_native_deck_name("fo\u{a}obar"), "foobar");
    }

    #[test]
    fn deck_name_with_control_chars_round_trips_through_schema11() -> MataResult<()> {
        let json = serde_json::json!({
            "id": 1_700_000_000_123i64, "name": "Jap\x1fanese::Vo\tcab", "mod": 1, "usn": 0,
            "lrnToday": [0, 0], "revToday": [0, 0], "newToday": [0, 0], "timeToday": [0, 0],
            "collapsed": false, "browserCollapsed": false, "desc": "", "dyn": 0, "conf": 1,
            "extendNew": 0, "extendRev": 0
        });
        let row = deck_from_schema11(&json)?;
        assert_eq!(row.name, "Japanese\x1fVocab");
        let again = deck_from_schema11(&deck_to_schema11(&row)?)?;
        assert_eq!(again, row);
        Ok(())
    }

    fn basic_rows() -> NotetypeRows {
        let mut cfg = NotetypeConfig::default_preset();
        cfg.reqs = vec![CardRequirement {
            card_ord: 0,
            kind: CARD_REQUIREMENT_ANY,
            field_ords: vec![0],
        }];
        cfg.original_stock_kind = 1;
        cfg.other = br#"{"tags":["x"],"vers":[]}"#.to_vec();
        NotetypeRows {
            notetype: SyncNotetypeRow {
                id: 1_700_000_000_001,
                name: "Basic".into(),
                mtime_secs: 1_700_000_000,
                usn: -1,
                config: encode_notetype_config(&cfg),
            },
            fields: ["Front", "Back"]
                .iter()
                .enumerate()
                .map(|(ord, name)| SyncFieldRow {
                    ntid: 1_700_000_000_001,
                    ord: ord as i64,
                    name: (*name).into(),
                    config: encode_field_config(&FieldConfig {
                        id: Some(ord as i64 + 10),
                        ..FieldConfig::default_preset()
                    }),
                })
                .collect(),
            templates: vec![SyncTemplateRow {
                ntid: 1_700_000_000_001,
                ord: 0,
                name: "Card 1".into(),
                mtime_secs: 0,
                usn: 0,
                config: encode_template_config(&TemplateConfig {
                    q_format: "{{Front}}".into(),
                    a_format: "{{FrontSide}}<hr id=answer>{{Back}}".into(),
                    ..TemplateConfig::default()
                }),
            }],
        }
    }

    #[test]
    fn notetype_round_trips_with_upstream_keys() -> MataResult<()> {
        let rows = basic_rows();
        let json = notetype_to_schema11(&rows)?;
        assert_eq!(json["type"], 0);
        assert_eq!(json["sortf"], 0);
        assert_eq!(json["did"], Value::Null);
        assert_eq!(json["latexsvg"], false);
        assert_eq!(json["req"], json!([[0, "any", [0]]]));
        assert_eq!(json["originalStockKind"], 1);
        assert!(json.get("originalId").is_none());
        assert_eq!(
            json["vers"],
            json!([]),
            "unmodelled keys come back from `other`"
        );
        assert_eq!(json["flds"][1]["font"], "Arial");
        assert_eq!(json["flds"][1]["size"], 20);
        assert_eq!(json["flds"][1]["id"], 11);
        assert_eq!(json["tmpls"][0]["did"], Value::Null);
        assert_eq!(notetype_from_schema11(&json)?, rows);
        Ok(())
    }

    #[test]
    fn notetype_accepts_legacy_value_spellings() -> MataResult<()> {
        let mut json = notetype_to_schema11(&basic_rows())?;
        json["id"] = json!("1700000000001");
        json["flds"][0]["sticky"] = json!(1);
        json["did"] = json!("not-a-deck");
        let rows = notetype_from_schema11(&json)?;
        assert_eq!(rows.notetype.id, 1_700_000_000_001);
        assert!(decode_field_config(&rows.fields[0].config)?.sticky);
        assert_eq!(
            decode_notetype_config(&rows.notetype.config)?.target_deck_id_unused,
            0
        );

        json.as_object_mut().map(|o| o.remove("sortf"));
        assert!(
            notetype_from_schema11(&json).is_err(),
            "sortf is required upstream"
        );
        Ok(())
    }

    #[test]
    fn deck_round_trips_and_converts_names() -> MataResult<()> {
        let row = SyncDeckRow {
            id: 5,
            name: format!("Japanese{DECK_NAME_SEPARATOR}Vocab"),
            mtime_secs: 100,
            usn: 3,
            common: default_deck_common_bytes(),
            kind: default_deck_kind_bytes(1),
        };
        let json = deck_to_schema11(&row)?;
        assert_eq!(json["name"], "Japanese::Vocab");
        assert_eq!(json["dyn"], 0);
        assert_eq!(json["conf"], 1);
        assert_eq!(json["collapsed"], true);
        assert_eq!(json["newToday"], json!([0, 0]));
        assert_eq!(json["reviewLimit"], Value::Null);
        assert_eq!(deck_from_schema11(&json)?, row);
        Ok(())
    }

    #[test]
    fn deck_folds_stale_study_counters() -> MataResult<()> {
        let json = json!({
            "id": 2, "mod": 1, "name": " A :: B ", "usn": 0, "collapsed": false, "dyn": false,
            "conf": 1, "desc": "",
            "lrnToday": [5, 9], "revToday": [7, 4], "newToday": [7, 2], "timeToday": [7, 1000],
        });
        let row = deck_from_schema11(&json)?;
        assert_eq!(row.name, format!("A{DECK_NAME_SEPARATOR}B"));
        let common = decode_deck_common(&row.common)?;
        assert_eq!(
            (
                common.last_day_studied,
                common.learning_studied,
                common.review_studied,
                common.new_studied
            ),
            (7, 0, 4, 2)
        );
        Ok(())
    }

    #[test]
    fn filtered_deck_round_trips() -> MataResult<()> {
        let kind = DeckKind {
            kind: Some(deck_kind::Kind::Filtered(FilteredDeck {
                reschedule: true,
                search_terms: vec![FilteredSearchTerm {
                    search: "is:due".into(),
                    limit: 100,
                    order: 1,
                }],
                preview_again_secs: 60,
                preview_hard_secs: 600,
                ..FilteredDeck::default()
            })),
        };
        let row = SyncDeckRow {
            id: 9,
            name: "Filtered Deck 1".into(),
            mtime_secs: 1,
            usn: 0,
            common: default_deck_common_bytes(),
            kind: encode_deck_kind(&kind),
        };
        let json = deck_to_schema11(&row)?;
        assert_eq!(json["dyn"], 1);
        assert_eq!(json["terms"], json!([["is:due", 100, 1]]));
        assert_eq!(json["separate"], true);
        assert_eq!(json["delays"], Value::Null);
        assert_eq!(deck_from_schema11(&json)?, row);
        Ok(())
    }

    #[test]
    fn deck_config_round_trips_with_upstream_encoding() -> MataResult<()> {
        let row = SyncDeckConfigRow {
            id: 1,
            name: "Default".into(),
            mtime_secs: 0,
            usn: 0,
            config: encode_deck_config(&DeckConfigProto::default_preset()),
        };
        let json = deck_config_to_schema11(&row)?;
        assert_eq!(json["new"]["initialFactor"], 2500);
        assert_eq!(json["new"]["ints"], json!([1, 4, 0]));
        assert_eq!(json["new"]["order"], 1, "schema 11 order 1 means due");
        assert_eq!(json["new"]["delays"], json!([1.0, 10.0]));
        assert_eq!(
            json["rev"]["ease4"],
            json!(1.3),
            "f32 written in shortest form"
        );
        assert_eq!(json["rev"]["hardFactor"], json!(1.2));
        assert_eq!(json["lapse"]["leechAction"], 1);
        assert_eq!(json["maxTaken"], 60);
        assert_eq!(json["autoplay"], true);
        assert_eq!(json["replayq"], true);
        assert_eq!(json["desiredRetention"], json!(0.9));
        assert_eq!(deck_config_from_schema11(&json)?, row);
        Ok(())
    }

    #[test]
    fn deck_config_keeps_unmodelled_nested_keys() -> MataResult<()> {
        let mut json = deck_config_to_schema11(&SyncDeckConfigRow {
            id: 1,
            name: "Default".into(),
            mtime_secs: 0,
            usn: 0,
            config: encode_deck_config(&DeckConfigProto::default_preset()),
        })?;
        json["new"]["separate"] = json!(true);
        json["autoplayLegacy"] = json!(7);
        let row = deck_config_from_schema11(&json)?;
        let again = deck_config_to_schema11(&row)?;
        assert_eq!(again["new"]["separate"], true);
        assert_eq!(again["autoplayLegacy"], 7);
        assert!(again.get("lapse").and_then(|l| l.get("new")).is_none());
        Ok(())
    }
}
