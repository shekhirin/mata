//! Structured field types: what a field's HTML means (audio, images, furigana, a list,
//! a repeatable group of sub-fields), keyed by the field's stable id.
//!
//! The field itself stays the plain Anki HTML that every Anki client renders; a type is
//! a lens over it. [`parse_field`] reads the structured value out of the HTML and
//! [`render_field`] writes it back, so editing a typed field in Mata produces exactly the
//! HTML an Anki user would have typed for it. A field whose HTML does not fit its type
//! (edited in Anki, say) is reported by [`parse_field`] and is still shown as HTML.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use crate::collection::ANKI_FIELD_SEPARATOR;
use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::format::replicate::{MergePolicy, SyncedTable};
use crate::html_text::decode_entities;
use crate::schema_proto::decode_field_config;
use crate::vocab::dom::{self, Node};

pub const COMPONENT: Component = Component {
    name: "field_types",
    migrations: &[MIGRATION_1],
    triggers: "",
    synced: &[SyncedTable {
        table: "field_types",
        key: &["field_id"],
        columns: &["field_id", "notetype_id", "kind", "mod", "deleted"],
        policy: MergePolicy::LastWriterWins,
    }],
    adopt,
};

// 1: one row per typed field.
const MIGRATION_1: &str = r#"
    -- field_id is FieldConfig.id (see identity), stable across devices, renames and
    -- reorders. mod is 0 for a type inferred on conversion, which every device infers
    -- alike and any user choice outranks; a cleared type stays as a tombstone so a
    -- later sync carries the clearing and conversion does not infer it back.
    CREATE TABLE mata.field_types (
        field_id     INTEGER NOT NULL PRIMARY KEY,
        notetype_id  INTEGER NOT NULL,
        -- JSON: FieldKind.
        kind         TEXT NOT NULL,
        mod          INTEGER NOT NULL,
        deleted      INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
        lusn         INTEGER NOT NULL DEFAULT -1
    ) STRICT;
    CREATE INDEX mata.ix_field_types_notetype ON field_types (notetype_id);
    "#;

/// A single value inside a [`FieldKind::RepeatableGroup`]: every kind except a group,
/// so groups never nest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ScalarKind {
    Text,
    Html,
    Audio,
    Image,
    Furigana,
    List { separator: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupField {
    pub name: String,
    pub kind: ScalarKind,
}

/// What a field's HTML holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum FieldKind {
    /// Plain text: HTML-escaped, line breaks as `<br>`.
    Text,
    /// Anki's default: arbitrary HTML.
    Html,
    /// `[sound:a.mp3][sound:b.mp3]`.
    Audio,
    /// `<img src="a.jpg"><img src="b.jpg">`.
    Image,
    /// Anki's reading syntax, `漢字[かんじ]`, as `{{furigana:...}}` renders it.
    Furigana,
    /// Plain-text items joined by `separator` (`"、"`, `", "`), like tags.
    List { separator: String },
    /// Repeated rows of the same sub-fields (e.g. example sentence + translation); see
    /// [`render_field`] for the HTML.
    RepeatableGroup { fields: Vec<GroupField> },
}

impl From<&ScalarKind> for FieldKind {
    fn from(kind: &ScalarKind) -> Self {
        match kind {
            ScalarKind::Text => FieldKind::Text,
            ScalarKind::Html => FieldKind::Html,
            ScalarKind::Audio => FieldKind::Audio,
            ScalarKind::Image => FieldKind::Image,
            ScalarKind::Furigana => FieldKind::Furigana,
            ScalarKind::List { separator } => FieldKind::List {
                separator: separator.clone(),
            },
        }
    }
}

/// One run of a furigana field: text with an optional reading over it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FuriganaRun {
    /// HTML, kept verbatim. A base with a reading is one word: no spaces, brackets or tags.
    pub base: String,
    pub reading: Option<String>,
}

/// A field's structured value; the variant matches its [`FieldKind`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value")]
pub enum FieldValue {
    Text(String),
    Html(String),
    /// Media filenames, in order.
    Audio(Vec<String>),
    /// Media filenames, in order.
    Image(Vec<String>),
    Furigana(Vec<FuriganaRun>),
    List(Vec<String>),
    /// Rows; each row holds one value per [`GroupField`], in the kind's order.
    Group(Vec<Vec<FieldValue>>),
}

/// A notetype field with its type; untyped fields are [`FieldKind::Html`], as Anki
/// treats every field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldType {
    pub field_id: i64,
    pub ord: usize,
    pub name: String,
    pub kind: FieldKind,
}

/// Anki's sound tag (rslib `text.rs` `AV_TAGS`): the filename runs to the first `]`.
static SOUND_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\[sound:([^\]]+)\]").unwrap_or_else(|e| panic!("sound tag regex: {e}"))
});

/// Anki's furigana syntax as `{{furigana:}}` applies it (see `template.rs`): a base of
/// non-space characters right before `[reading]`, after one optional separating space.
static FURIGANA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r" ?([^ >]+?)\[(.+?)\]").unwrap_or_else(|e| panic!("furigana regex: {e}"))
});

/// Separates a furigana word from the text before it: without it Anki's syntax would
/// take the preceding text as part of the base. Anki consumes it when rendering.
const FURIGANA_WORD_SEPARATOR: &str = " ";
/// Anki leaves `[sound:...]` alone when rendering furigana, so it is not a reading.
const SOUND_READING_PREFIX: &str = "sound:";

/// Group encoding. Unknown elements render as their content in every browser Anki uses,
/// and `<br>`/`·` keep rows and values readable there; the dedicated tag names cannot
/// collide with HTML a user writes inside a value.
const GROUP_ITEM_OPEN: &str = "<mata-item>";
const GROUP_ITEM_CLOSE: &str = "</mata-item>";
const GROUP_FIELD_OPEN_PREFIX: &str = "<mata-field name=\"";
const GROUP_FIELD_OPEN_SUFFIX: &str = "\">";
const GROUP_FIELD_CLOSE: &str = "</mata-field>";
const GROUP_ITEM_SEPARATOR: &str = "<br>";
const GROUP_FIELD_SEPARATOR: &str = " · ";

fn mismatch(kind: &str, why: impl std::fmt::Display) -> MataError {
    MataError::InvalidInput(format!("field is not {kind}: {why}"))
}

fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\n' => out.push_str("<br>"),
            _ => out.push(ch),
        }
    }
    out
}

/// Text with no markup but line breaks.
fn parse_text(html: &str, kind: &str) -> MataResult<String> {
    let mut out = String::new();
    for node in dom::parse(html) {
        match node {
            Node::Text(text) => out.push_str(&text),
            Node::Element(e) if e.tag == "br" => out.push('\n'),
            Node::Element(e) => return Err(mismatch(kind, format!("contains <{}>", e.tag))),
        }
    }
    Ok(out)
}

fn parse_audio(html: &str) -> MataResult<Vec<String>> {
    let mut names = Vec::new();
    let mut last = 0;
    for caps in SOUND_TAG.captures_iter(html) {
        let (Some(whole), Some(name)) = (caps.get(0), caps.get(1)) else {
            continue;
        };
        if !html[last..whole.start()].trim().is_empty() {
            return Err(mismatch("Audio", "has text outside [sound:] tags"));
        }
        names.push(name.as_str().to_string());
        last = whole.end();
    }
    if !html[last..].trim().is_empty() {
        return Err(mismatch("Audio", "has text outside [sound:] tags"));
    }
    Ok(names)
}

fn parse_image(html: &str) -> MataResult<Vec<String>> {
    let mut names = Vec::new();
    for node in dom::parse(html) {
        match node {
            Node::Text(text) if text.trim().is_empty() => {}
            Node::Text(_) => return Err(mismatch("Image", "has text outside <img>")),
            Node::Element(e) if e.tag == "img" => {
                // Any other attribute (size, style) would be lost when rendered back.
                if let Some((name, _)) = e.attrs.iter().find(|(name, _)| name != "src") {
                    return Err(mismatch("Image", format!("<img> has attribute {name}")));
                }
                match e.attr("src") {
                    Some(src) if !src.is_empty() => names.push(src.to_string()),
                    _ => return Err(mismatch("Image", "<img> without src")),
                }
            }
            Node::Element(e) => return Err(mismatch("Image", format!("contains <{}>", e.tag))),
        }
    }
    Ok(names)
}

fn push_plain(runs: &mut Vec<FuriganaRun>, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut()
        && last.reading.is_none()
    {
        last.base.push_str(text);
        return;
    }
    runs.push(FuriganaRun {
        base: text.to_string(),
        reading: None,
    });
}

/// Anki turns `&nbsp;` into a space before applying the syntax, so this does too.
fn parse_furigana(html: &str) -> Vec<FuriganaRun> {
    let text = html.replace("&nbsp;", " ");
    let mut runs = Vec::new();
    let mut last = 0;
    for caps in FURIGANA.captures_iter(&text) {
        let (Some(whole), Some(base), Some(reading)) = (caps.get(0), caps.get(1), caps.get(2))
        else {
            continue;
        };
        if reading.as_str().starts_with(SOUND_READING_PREFIX) {
            continue;
        }
        push_plain(&mut runs, &text[last..whole.start()]);
        runs.push(FuriganaRun {
            base: base.as_str().to_string(),
            reading: Some(reading.as_str().to_string()),
        });
        last = whole.end();
    }
    push_plain(&mut runs, &text[last..]);
    runs
}

fn render_furigana(runs: &[FuriganaRun]) -> String {
    let mut out = String::new();
    for run in runs {
        match &run.reading {
            Some(reading) => {
                if !out.is_empty() {
                    out.push_str(FURIGANA_WORD_SEPARATOR);
                }
                out.push_str(&run.base);
                out.push('[');
                out.push_str(reading);
                out.push(']');
            }
            None => out.push_str(&run.base),
        }
    }
    out
}

fn parse_list(html: &str, separator: &str) -> MataResult<Vec<String>> {
    if html.is_empty() {
        return Ok(Vec::new());
    }
    html.split(separator)
        .map(|item| parse_text(item, "List"))
        .collect()
}

/// Takes `<mata-field name="..">value</mata-field>` off the front of `rest`: the
/// sub-field's name, its HTML, and what follows.
fn take_group_field(rest: &str) -> MataResult<(String, &str, &str)> {
    let after_open = rest
        .strip_prefix(GROUP_FIELD_OPEN_PREFIX)
        .ok_or_else(|| mismatch("RepeatableGroup", "expected <mata-field>"))?;
    let name_end = after_open
        .find(GROUP_FIELD_OPEN_SUFFIX)
        .ok_or_else(|| mismatch("RepeatableGroup", "unterminated <mata-field>"))?;
    let name = decode_entities(&after_open[..name_end]);
    let body = &after_open[name_end + GROUP_FIELD_OPEN_SUFFIX.len()..];
    let close = body
        .find(GROUP_FIELD_CLOSE)
        .ok_or_else(|| mismatch("RepeatableGroup", "unclosed <mata-field>"))?;
    Ok((
        name,
        &body[..close],
        &body[close + GROUP_FIELD_CLOSE.len()..],
    ))
}

fn parse_group_row<'a>(
    mut rest: &'a str,
    fields: &[GroupField],
) -> MataResult<(Vec<FieldValue>, &'a str)> {
    rest = rest
        .strip_prefix(GROUP_ITEM_OPEN)
        .ok_or_else(|| mismatch("RepeatableGroup", "expected <mata-item>"))?;
    let mut row = Vec::with_capacity(fields.len());
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            rest = rest
                .strip_prefix(GROUP_FIELD_SEPARATOR)
                .ok_or_else(|| mismatch("RepeatableGroup", "values are not separated by ·"))?;
        }
        let (name, body, after) = take_group_field(rest)?;
        if name != field.name {
            return Err(mismatch(
                "RepeatableGroup",
                format!("expected sub-field {} but found {name}", field.name),
            ));
        }
        row.push(parse_field(&FieldKind::from(&field.kind), body)?);
        rest = after;
    }
    let rest = rest
        .strip_prefix(GROUP_ITEM_CLOSE)
        .ok_or_else(|| mismatch("RepeatableGroup", "expected </mata-item>"))?;
    Ok((row, rest))
}

fn parse_group(html: &str, fields: &[GroupField]) -> MataResult<Vec<Vec<FieldValue>>> {
    let mut rows = Vec::new();
    let mut rest = html.trim();
    while !rest.is_empty() {
        if !rows.is_empty() {
            rest = rest
                .strip_prefix(GROUP_ITEM_SEPARATOR)
                .ok_or_else(|| mismatch("RepeatableGroup", "rows are not separated by <br>"))?
                .trim_start();
        }
        let (row, after) = parse_group_row(rest, fields)?;
        rows.push(row);
        rest = after.trim_start();
    }
    Ok(rows)
}

fn render_group(fields: &[GroupField], rows: &[Vec<FieldValue>]) -> MataResult<String> {
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        if row.len() != fields.len() {
            return Err(MataError::InvalidInput(format!(
                "group row {index} has {} values for {} sub-fields",
                row.len(),
                fields.len()
            )));
        }
        if index > 0 {
            out.push_str(GROUP_ITEM_SEPARATOR);
        }
        out.push_str(GROUP_ITEM_OPEN);
        for (position, (field, value)) in fields.iter().zip(row).enumerate() {
            if position > 0 {
                out.push_str(GROUP_FIELD_SEPARATOR);
            }
            out.push_str(GROUP_FIELD_OPEN_PREFIX);
            out.push_str(&escape_text(&field.name));
            out.push_str(GROUP_FIELD_OPEN_SUFFIX);
            out.push_str(&render_unchecked(&FieldKind::from(&field.kind), value)?);
            out.push_str(GROUP_FIELD_CLOSE);
        }
        out.push_str(GROUP_ITEM_CLOSE);
    }
    Ok(out)
}

/// Reads the structured value of a field of `kind` out of its HTML; an error names
/// what in the HTML does not fit the kind.
pub fn parse_field(kind: &FieldKind, html: &str) -> MataResult<FieldValue> {
    Ok(match kind {
        FieldKind::Text => FieldValue::Text(parse_text(html, "Text")?),
        FieldKind::Html => FieldValue::Html(html.to_string()),
        FieldKind::Audio => FieldValue::Audio(parse_audio(html)?),
        FieldKind::Image => FieldValue::Image(parse_image(html)?),
        FieldKind::Furigana => FieldValue::Furigana(parse_furigana(html)),
        FieldKind::List { separator } => FieldValue::List(parse_list(html, separator)?),
        FieldKind::RepeatableGroup { fields } => FieldValue::Group(parse_group(html, fields)?),
    })
}

fn render_unchecked(kind: &FieldKind, value: &FieldValue) -> MataResult<String> {
    Ok(match (kind, value) {
        (FieldKind::Text, FieldValue::Text(text)) => escape_text(text),
        (FieldKind::Html, FieldValue::Html(html)) => html.clone(),
        (FieldKind::Audio, FieldValue::Audio(names)) => {
            names.iter().map(|name| format!("[sound:{name}]")).collect()
        }
        (FieldKind::Image, FieldValue::Image(names)) => names
            .iter()
            .map(|name| format!("<img src=\"{}\">", escape_text(name)))
            .collect(),
        (FieldKind::Furigana, FieldValue::Furigana(runs)) => render_furigana(runs),
        (FieldKind::List { separator }, FieldValue::List(items)) => items
            .iter()
            .map(|item| escape_text(item))
            .collect::<Vec<_>>()
            .join(separator),
        (FieldKind::RepeatableGroup { fields }, FieldValue::Group(rows)) => {
            render_group(fields, rows)?
        }
        (kind, value) => {
            return Err(MataError::InvalidInput(format!(
                "{value:?} is not a value of {kind:?}"
            )));
        }
    })
}

/// Writes `value` as the HTML Anki stores for a field of `kind`.
///
/// Group HTML is `<mata-item><mata-field name="Sentence">..</mata-field> · <mata-field
/// name="Meaning">..</mata-field></mata-item><br><mata-item>..</mata-item>`, which Anki
/// shows as one `Sentence · Meaning` line per row.
///
/// A value whose HTML would read back as something else (a filename with `]`, a list
/// item containing the separator, a furigana base with a space) is an error rather than
/// HTML that silently changes meaning.
pub fn render_field(kind: &FieldKind, value: &FieldValue) -> MataResult<String> {
    validate_kind(kind)?;
    let html = render_unchecked(kind, value)?;
    let back = parse_field(kind, &html)?;
    if back != *value {
        return Err(MataError::InvalidInput(format!(
            "{value:?} cannot be written as {kind:?}: it would read back as {back:?}"
        )));
    }
    Ok(html)
}

fn validate_separator(separator: &str) -> MataResult<()> {
    if separator.is_empty() {
        return Err(MataError::InvalidInput(
            "list separator is empty".to_string(),
        ));
    }
    Ok(())
}

pub fn validate_kind(kind: &FieldKind) -> MataResult<()> {
    match kind {
        FieldKind::List { separator } => validate_separator(separator),
        FieldKind::RepeatableGroup { fields } => {
            if fields.is_empty() {
                return Err(MataError::InvalidInput(
                    "repeatable group has no sub-fields".to_string(),
                ));
            }
            let mut names = BTreeSet::new();
            for field in fields {
                if field.name.is_empty() {
                    return Err(MataError::InvalidInput(
                        "group sub-field has no name".to_string(),
                    ));
                }
                if !names.insert(field.name.as_str()) {
                    return Err(MataError::InvalidInput(format!(
                        "group sub-field {} appears twice",
                        field.name
                    )));
                }
                if let ScalarKind::List { separator } = &field.kind {
                    validate_separator(separator)?;
                }
            }
            Ok(())
        }
        FieldKind::Text
        | FieldKind::Html
        | FieldKind::Audio
        | FieldKind::Image
        | FieldKind::Furigana => Ok(()),
    }
}

/// What conversion can tell from a field's values: media-only fields are unambiguous,
/// anything else stays HTML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Inferred {
    NoValues,
    Audio,
    Image,
    Html,
}

impl Inferred {
    fn with(self, value: &str) -> Inferred {
        if value.trim().is_empty() || self == Inferred::Html {
            return self;
        }
        let audio = matches!(parse_audio(value), Ok(names) if !names.is_empty());
        let image = !audio && matches!(parse_image(value), Ok(names) if !names.is_empty());
        match (self, audio, image) {
            (Inferred::NoValues | Inferred::Audio, true, _) => Inferred::Audio,
            (Inferred::NoValues | Inferred::Image, _, true) => Inferred::Image,
            _ => Inferred::Html,
        }
    }

    fn kind(self) -> Option<FieldKind> {
        match self {
            Inferred::NoValues => None,
            Inferred::Audio => Some(FieldKind::Audio),
            Inferred::Image => Some(FieldKind::Image),
            Inferred::Html => Some(FieldKind::Html),
        }
    }
}

/// Fields without a row, by notetype then ord.
fn untyped_fields(conn: &Connection) -> MataResult<BTreeMap<i64, BTreeMap<usize, i64>>> {
    let mut stmt = conn.prepare("SELECT ntid, ord, config FROM main.fields ORDER BY ntid, ord")?;
    let rows: Vec<(i64, i64, Vec<u8>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mut typed = conn.prepare("SELECT 1 FROM mata.field_types WHERE field_id = ?1")?;
    let mut out: BTreeMap<i64, BTreeMap<usize, i64>> = BTreeMap::new();
    for (ntid, ord, config) in rows {
        let Some(field_id) = decode_field_config(&config)?.id else {
            return Err(MataError::SchemaViolation(format!(
                "field {ord} of notetype {ntid} has no id after identity conversion"
            )));
        };
        if typed.exists([field_id])? {
            continue;
        }
        let ord = usize::try_from(ord).map_err(|_| {
            MataError::SchemaViolation(format!("notetype {ntid} has field ord {ord}"))
        })?;
        out.entry(ntid).or_default().insert(ord, field_id);
    }
    Ok(out)
}

/// Infers a type for every field that has no row yet and holds at least one value,
/// recorded with `mod` 0 (see the table). A field without values is looked at again on
/// the next conversion; once a row exists, conversion never touches it.
fn adopt(conn: &Connection) -> MataResult<()> {
    let mut notes = conn.prepare("SELECT flds FROM main.notes WHERE mid = ?1 ORDER BY id")?;
    for (ntid, fields) in untyped_fields(conn)? {
        let mut inferred: BTreeMap<usize, Inferred> = fields
            .keys()
            .map(|&ord| (ord, Inferred::NoValues))
            .collect();
        let mut rows = notes.query([ntid])?;
        while let Some(row) = rows.next()? {
            let flds: String = row.get(0)?;
            for (ord, value) in flds.split(ANKI_FIELD_SEPARATOR).enumerate() {
                if let Some(state) = inferred.get_mut(&ord) {
                    *state = state.with(value);
                }
            }
            if inferred.values().all(|state| *state == Inferred::Html) {
                break;
            }
        }
        drop(rows);
        for (ord, state) in inferred {
            let (Some(kind), Some(field_id)) = (state.kind(), fields.get(&ord)) else {
                continue;
            };
            conn.execute(
                "INSERT INTO mata.field_types (field_id, notetype_id, kind, mod, deleted, lusn)
                 VALUES (?1, ?2, ?3, 0, 0, -1)",
                (field_id, ntid, serde_json::to_string(&kind)?),
            )?;
        }
    }
    Ok(())
}

/// Live types of `notetype_id`'s fields, by field id.
pub(crate) fn kinds_of_notetype(
    conn: &Connection,
    notetype_id: i64,
) -> MataResult<BTreeMap<i64, FieldKind>> {
    let mut stmt = conn.prepare(
        "SELECT field_id, kind FROM mata.field_types WHERE notetype_id = ?1 AND deleted = 0 ORDER BY field_id",
    )?;
    let rows = stmt.query_map([notetype_id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (field_id, kind) = row?;
        out.insert(field_id, serde_json::from_str(&kind)?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{Collection, NewNote, TemplateSpec};
    use crate::platform::{Clock, DeterministicClock, DeterministicRng};

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    fn roundtrip(kind: &FieldKind, value: FieldValue, html: &str) -> MataResult<()> {
        assert_eq!(render_field(kind, &value)?, html);
        assert_eq!(parse_field(kind, html)?, value);
        Ok(())
    }

    #[test]
    fn scalar_kinds_round_trip_through_anki_html() -> MataResult<()> {
        roundtrip(
            &FieldKind::Text,
            FieldValue::Text("a < b & \"c\"\nd".into()),
            "a &lt; b &amp; &quot;c&quot;<br>d",
        )?;
        roundtrip(
            &FieldKind::Html,
            FieldValue::Html("<b>x</b>".into()),
            "<b>x</b>",
        )?;
        roundtrip(
            &FieldKind::Audio,
            FieldValue::Audio(strings(&["a.mp3", "b c.ogg"])),
            "[sound:a.mp3][sound:b c.ogg]",
        )?;
        roundtrip(&FieldKind::Audio, FieldValue::Audio(Vec::new()), "")?;
        roundtrip(
            &FieldKind::Image,
            FieldValue::Image(strings(&["a.jpg", "x&\"y.png"])),
            "<img src=\"a.jpg\"><img src=\"x&amp;&quot;y.png\">",
        )?;
        let list = FieldKind::List {
            separator: "、".into(),
        };
        roundtrip(
            &list,
            FieldValue::List(strings(&["食べる", "飲む"])),
            "食べる、飲む",
        )?;
        roundtrip(&list, FieldValue::List(Vec::new()), "")?;
        let ruby = |base: &str, reading: Option<&str>| FuriganaRun {
            base: base.into(),
            reading: reading.map(str::to_string),
        };
        roundtrip(
            &FieldKind::Furigana,
            FieldValue::Furigana(vec![
                ruby("漢字", Some("かんじ")),
                ruby("を", None),
                ruby("読", Some("よ")),
                ruby("む", None),
            ]),
            "漢字[かんじ]を 読[よ]む",
        )?;
        Ok(())
    }

    #[test]
    fn furigana_reads_like_anki_renders() -> MataResult<()> {
        // Anki takes every non-space character before the bracket as the base, and keeps
        // sound tags as they are.
        let FieldValue::Furigana(runs) = parse_field(
            &FieldKind::Furigana,
            "私は日本[にほん]&nbsp;人[じん][sound:a.mp3]",
        )?
        else {
            panic!("expected furigana");
        };
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].base, "私は日本");
        assert_eq!(runs[0].reading.as_deref(), Some("にほん"));
        assert_eq!(runs[1].base, "人");
        assert_eq!(
            runs[2],
            FuriganaRun {
                base: "[sound:a.mp3]".into(),
                reading: None
            }
        );
        // A base that Anki would split or extend is refused, not written.
        let spaced = FieldValue::Furigana(vec![FuriganaRun {
            base: "日 本".into(),
            reading: Some("にほん".into()),
        }]);
        assert!(render_field(&FieldKind::Furigana, &spaced).is_err());
        Ok(())
    }

    #[test]
    fn groups_round_trip_and_degrade_to_readable_lines() -> MataResult<()> {
        let kind = FieldKind::RepeatableGroup {
            fields: vec![
                GroupField {
                    name: "Sentence".into(),
                    kind: ScalarKind::Furigana,
                },
                GroupField {
                    name: "Meaning".into(),
                    kind: ScalarKind::Html,
                },
                GroupField {
                    name: "Audio".into(),
                    kind: ScalarKind::Audio,
                },
            ],
        };
        let row = |sentence: &str, meaning: &str, audio: &[&str]| {
            vec![
                FieldValue::Furigana(vec![FuriganaRun {
                    base: sentence.into(),
                    reading: None,
                }]),
                FieldValue::Html(meaning.into()),
                FieldValue::Audio(strings(audio)),
            ]
        };
        let value = FieldValue::Group(vec![
            row("はい", "<i>yes</i>", &["a.mp3"]),
            row("いいえ", "no", &[]),
        ]);
        let html = render_field(&kind, &value)?;
        assert_eq!(
            html,
            "<mata-item><mata-field name=\"Sentence\">はい</mata-field> · <mata-field name=\"Meaning\"><i>yes</i></mata-field> · <mata-field name=\"Audio\">[sound:a.mp3]</mata-field></mata-item><br><mata-item><mata-field name=\"Sentence\">いいえ</mata-field> · <mata-field name=\"Meaning\">no</mata-field> · <mata-field name=\"Audio\"></mata-field></mata-item>"
        );
        assert_eq!(parse_field(&kind, &html)?, value);
        assert_eq!(
            crate::html_text::strip_html_preserving_media_filenames(&html),
            "はい · yes · [sound:a.mp3]いいえ · no · "
        );
        assert_eq!(parse_field(&kind, "")?, FieldValue::Group(Vec::new()));
        // Values that would read back differently are refused.
        let breaking = FieldValue::Group(vec![row("x", "</mata-field>", &[])]);
        assert!(render_field(&kind, &breaking).is_err());
        assert!(
            render_field(
                &kind,
                &FieldValue::Group(vec![vec![FieldValue::Html("x".into())]])
            )
            .is_err()
        );
        assert!(
            parse_field(
                &kind,
                "<mata-item><mata-field name=\"Meaning\">x</mata-field></mata-item>"
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn html_that_does_not_fit_is_an_error() {
        assert!(parse_field(&FieldKind::Audio, "listen: [sound:a.mp3]").is_err());
        assert!(parse_field(&FieldKind::Image, "<img src=a.jpg width=10>").is_err());
        assert!(parse_field(&FieldKind::Image, "<b>x</b>").is_err());
        assert!(parse_field(&FieldKind::Text, "<b>x</b>").is_err());
        assert!(render_field(&FieldKind::Audio, &FieldValue::Audio(strings(&["a].mp3"]))).is_err());
        let list = FieldKind::List {
            separator: ", ".into(),
        };
        assert!(render_field(&list, &FieldValue::List(strings(&["a, b"]))).is_err());
        assert!(
            render_field(
                &FieldKind::List {
                    separator: String::new()
                },
                &FieldValue::List(Vec::new())
            )
            .is_err()
        );
        assert!(render_field(&FieldKind::Text, &FieldValue::Html("x".into())).is_err());
        assert!(validate_kind(&FieldKind::RepeatableGroup { fields: Vec::new() }).is_err());
    }

    #[test]
    fn kinds_serialize_as_tagged_json() -> MataResult<()> {
        let kind = FieldKind::RepeatableGroup {
            fields: vec![GroupField {
                name: "Tags".into(),
                kind: ScalarKind::List {
                    separator: ";".into(),
                },
            }],
        };
        let json = serde_json::to_string(&kind)?;
        assert_eq!(
            json,
            r#"{"type":"RepeatableGroup","fields":[{"name":"Tags","kind":{"type":"List","separator":";"}}]}"#
        );
        assert_eq!(serde_json::from_str::<FieldKind>(&json)?, kind);
        Ok(())
    }

    struct Fixture {
        clock: DeterministicClock,
        rng: DeterministicRng,
        col: Collection,
        notetype: i64,
    }

    fn fixture() -> MataResult<Fixture> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let notetype = col
            .create_notetype(
                "Typed",
                &strings(&["Word", "Audio", "Picture", "Empty"]),
                &[TemplateSpec {
                    name: "Card 1".into(),
                    qfmt: "{{Word}}".into(),
                    afmt: "{{Audio}}".into(),
                }],
                &clock,
            )?
            .id;
        Ok(Fixture {
            clock,
            rng: DeterministicRng::from_seed(5),
            col,
            notetype,
        })
    }

    impl Fixture {
        fn add(&mut self, fields: &[&str]) -> MataResult<()> {
            let fields = strings(fields);
            self.col.add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: self.notetype,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: false,
                },
                &self.clock,
                &mut self.rng,
            )?;
            Ok(())
        }

        fn kinds(&self) -> MataResult<Vec<FieldKind>> {
            Ok(self
                .col
                .field_kinds(self.notetype)?
                .into_iter()
                .map(|t| t.kind)
                .collect())
        }

        fn rows(&self) -> MataResult<Vec<(i64, String, i64, i64)>> {
            let mut stmt = self.col.anki_connection().prepare(
                "SELECT field_id, kind, mod, deleted FROM mata.field_types ORDER BY field_id",
            )?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            Ok(rows.collect::<Result<_, _>>()?)
        }
    }

    #[test]
    fn set_and_clear_kinds() -> MataResult<()> {
        let mut f = fixture()?;
        let types = f.col.field_kinds(f.notetype)?;
        assert_eq!(
            types.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["Word", "Audio", "Picture", "Empty"]
        );
        assert!(types.iter().all(|t| t.kind == FieldKind::Html));
        let word = types[0].field_id;
        f.col
            .set_field_kind(f.notetype, word, &FieldKind::Furigana, &f.clock)?;
        assert_eq!(f.kinds()?[0], FieldKind::Furigana);
        assert_eq!(
            f.rows()?,
            vec![(
                word,
                r#"{"type":"Furigana"}"#.to_string(),
                f.clock.now_epoch_secs(),
                0
            )]
        );

        f.clock.advance_ms(1_000);
        assert!(f.col.clear_field_kind(f.notetype, word, &f.clock)?);
        assert!(!f.col.clear_field_kind(f.notetype, word, &f.clock)?);
        assert_eq!(f.kinds()?[0], FieldKind::Html);
        assert_eq!(f.rows()?[0].3, 1, "clearing leaves a tombstone for sync");
        assert_eq!(f.rows()?[0].2, f.clock.now_epoch_secs());

        assert!(
            f.col
                .set_field_kind(f.notetype, word + 1, &FieldKind::Audio, &f.clock)
                .is_err()
        );
        assert!(
            f.col
                .set_field_kind(f.notetype + 1, word, &FieldKind::Audio, &f.clock)
                .is_err()
        );
        assert!(
            f.col
                .set_field_kind(
                    f.notetype,
                    word,
                    &FieldKind::List {
                        separator: String::new()
                    },
                    &f.clock
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn conversion_infers_media_fields_once_and_keeps_user_choices() -> MataResult<()> {
        let mut f = fixture()?;
        f.add(&["一", "[sound:1.mp3]", "<img src=\"1.jpg\">", ""])?;
        f.add(&["二", " [sound:2.mp3] ", "", ""])?;
        crate::format::convert(f.col.anki_connection())?;
        let ids: Vec<i64> = f
            .col
            .field_kinds(f.notetype)?
            .iter()
            .map(|t| t.field_id)
            .collect();
        assert_eq!(
            f.kinds()?,
            vec![
                FieldKind::Html,
                FieldKind::Audio,
                FieldKind::Image,
                FieldKind::Html
            ]
        );
        let inferred = f.rows()?;
        assert_eq!(
            inferred.len(),
            3,
            "a field without values gets no row: {inferred:?}"
        );
        assert!(
            inferred.iter().all(|row| row.2 == 0),
            "inferred types rank below any user choice"
        );

        // Idempotent, and a row once made is never re-inferred, even when it was cleared.
        crate::format::convert(f.col.anki_connection())?;
        assert_eq!(f.rows()?, inferred);
        assert!(f.col.clear_field_kind(f.notetype, ids[1], &f.clock)?);
        f.col
            .set_field_kind(f.notetype, ids[2], &FieldKind::Html, &f.clock)?;
        f.add(&["三", "x", "", "[sound:3.mp3]"])?;
        let before = f.rows()?;
        crate::format::convert(f.col.anki_connection())?;
        let after = f.rows()?;
        assert_eq!(after[..3], before[..3]);
        assert_eq!(after.len(), 4);
        assert_eq!(
            f.kinds()?,
            vec![
                FieldKind::Html,
                FieldKind::Html,
                FieldKind::Html,
                FieldKind::Audio
            ]
        );
        Ok(())
    }
}
