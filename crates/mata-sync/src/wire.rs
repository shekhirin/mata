//! Upstream Anki's Sync v11 JSON message shapes and their mapping onto Mata's
//! Schema v18 row types.
//!
//! Everything a peer sees on `/sync/*` is upstream's dialect: notes, cards and
//! revlog entries travel as positional arrays, notetypes/decks/deck configs as
//! schema 11 JSON, sanity counts as a tuple, and `finish` answers with a bare
//! millisecond timestamp. Mata-internal types never cross the wire.

use std::collections::BTreeMap;

use mata_core::{
    CollectionChanges, GraveBatch, NotetypeRows, SanityCheckCounts, SyncCardRow, SyncChunkData,
    SyncConfigRow, SyncFieldRow, SyncNoteRow, SyncRevlogRow, SyncTagRow, SyncTemplateRow,
    deck_config_from_schema11, deck_config_to_schema11, deck_from_schema11, deck_to_schema11,
    notetype_from_schema11, notetype_to_schema11,
};
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Map, Value, json};

use crate::error::{SyncError, SyncResult};

// ---------------------------------------------------------------------------
// meta / start / graves
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaRequest {
    #[serde(rename = "v")]
    pub sync_version: u8,
    #[serde(rename = "cv")]
    pub client_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncMeta {
    #[serde(rename = "mod")]
    pub modified_ms: i64,
    #[serde(rename = "scm")]
    pub schema_ms: i64,
    pub usn: i64,
    #[serde(rename = "ts")]
    pub current_time_secs: i64,
    #[serde(rename = "msg")]
    pub server_message: String,
    #[serde(rename = "cont")]
    pub should_continue: bool,
    /// Used by clients prior to sync version 11; always 0.
    #[serde(rename = "hostNum")]
    pub host_number: u32,
    #[serde(default)]
    pub empty: bool,
    pub media_usn: i64,
}

/// `{cards, decks, notes}`; also the `/sync/start` response body.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Graves {
    pub cards: Vec<i64>,
    pub decks: Vec<i64>,
    pub notes: Vec<i64>,
}

impl From<GraveBatch> for Graves {
    fn from(g: GraveBatch) -> Self {
        Self {
            cards: g.cards,
            decks: g.decks,
            notes: g.notes,
        }
    }
}

impl From<Graves> for GraveBatch {
    fn from(g: Graves) -> Self {
        Self {
            cards: g.cards,
            notes: g.notes,
            decks: g.decks,
        }
    }
}

/// Old AnkiMobile versions send grave ids as strings.
#[derive(Deserialize)]
#[serde(untagged)]
enum LegacyGraves {
    Normal(Graves),
    Strings {
        cards: Vec<String>,
        decks: Vec<String>,
        notes: Vec<String>,
    },
}

fn parse_ids(ids: Vec<String>) -> Result<Vec<i64>, String> {
    ids.iter()
        .map(|s| s.parse::<i64>().map_err(|e| format!("grave id {s:?}: {e}")))
        .collect()
}

fn legacy_graves<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Graves>, D::Error> {
    match Option::<LegacyGraves>::deserialize(d)? {
        None => Ok(None),
        Some(LegacyGraves::Normal(g)) => Ok(Some(g)),
        Some(LegacyGraves::Strings {
            cards,
            decks,
            notes,
        }) => Ok(Some(Graves {
            cards: parse_ids(cards).map_err(de::Error::custom)?,
            decks: parse_ids(decks).map_err(de::Error::custom)?,
            notes: parse_ids(notes).map_err(de::Error::custom)?,
        })),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartRequest {
    /// Upstream's `Usn(i32)`: values outside `i32` fail JSON decoding with 400.
    #[serde(rename = "minUsn")]
    pub client_usn: i32,
    #[serde(rename = "lnewer")]
    pub local_is_newer: bool,
    /// Clients before the separate `applyGraves` call (AnkiDroid still) send
    /// their deletions here.
    #[serde(
        rename = "graves",
        default,
        deserialize_with = "legacy_graves",
        skip_serializing_if = "Option::is_none"
    )]
    pub deprecated_client_graves: Option<Graves>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyGravesRequest {
    pub chunk: Graves,
}

// ---------------------------------------------------------------------------
// chunks
// ---------------------------------------------------------------------------

/// Upstream's `deserialize_int_from_number`: some clients send floats for ints.
fn int_from_number<'de, D: Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    match Value::deserialize(d)? {
        Value::Number(n) => n
            .as_i64()
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
            .ok_or_else(|| de::Error::custom("integer out of range")),
        other => Err(de::Error::custom(format!("expected a number, got {other}"))),
    }
}

/// `[id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data]`. Upstream
/// sends `sfld` and `csum` empty and the receiver recomputes them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NoteEntry {
    pub id: i64,
    pub guid: String,
    pub mid: i64,
    #[serde(rename = "mod")]
    pub mtime: i64,
    pub usn: i64,
    pub tags: String,
    pub fields: String,
    #[serde(default)]
    pub sfld: Value,
    #[serde(default)]
    pub csum: Value,
    #[serde(default)]
    pub flags: u32,
    #[serde(default)]
    pub data: String,
}

impl Serialize for NoteEntry {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (
            self.id,
            &self.guid,
            self.mid,
            self.mtime,
            self.usn,
            &self.tags,
            &self.fields,
            "",
            "",
            self.flags,
            &self.data,
        )
            .serialize(s)
    }
}

/// `[id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses,
/// left, odue, odid, flags, data]`.
///
/// Unsigned/narrow wire types match upstream's `CardEntry`, so negative or
/// out-of-range values fail JSON decoding (400) before touching an active sync
/// session.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct CardEntry {
    pub id: i64,
    pub nid: i64,
    pub did: i64,
    pub ord: u32,
    #[serde(deserialize_with = "int_from_number")]
    pub mtime: i64,
    pub usn: i64,
    pub ctype: u8,
    pub queue: i8,
    #[serde(deserialize_with = "int_from_number")]
    pub due: i64,
    #[serde(deserialize_with = "int_from_number")]
    pub ivl: i64,
    pub factor: u32,
    pub reps: u32,
    pub lapses: u32,
    pub left: u32,
    #[serde(deserialize_with = "int_from_number")]
    pub odue: i64,
    pub odid: i64,
    pub flags: u32,
    pub data: String,
}

impl Serialize for CardEntry {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        json!([
            self.id,
            self.nid,
            self.did,
            self.ord,
            self.mtime,
            self.usn,
            self.ctype,
            self.queue,
            self.due,
            self.ivl,
            self.factor,
            self.reps,
            self.lapses,
            self.left,
            self.odue,
            self.odid,
            self.flags,
            self.data
        ])
        .serialize(s)
    }
}

/// `[id, cid, usn, ease, ivl, lastIvl, factor, time, type]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RevlogEntry {
    pub id: i64,
    pub cid: i64,
    pub usn: i64,
    pub ease: i64,
    #[serde(deserialize_with = "int_from_number")]
    pub ivl: i64,
    #[serde(rename = "lastIvl", deserialize_with = "int_from_number")]
    pub last_ivl: i64,
    #[serde(deserialize_with = "int_from_number")]
    pub factor: i64,
    #[serde(deserialize_with = "int_from_number")]
    pub time: i64,
    #[serde(rename = "type", default)]
    pub kind: i64,
}

impl Serialize for RevlogEntry {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (
            self.id,
            self.cid,
            self.usn,
            self.ease,
            self.ivl,
            self.last_ivl,
            self.factor,
            self.time,
            self.kind,
        )
            .serialize(s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Chunk {
    #[serde(default)]
    pub done: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub revlog: Vec<RevlogEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cards: Vec<CardEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<NoteEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyChunkRequest {
    pub chunk: Chunk,
}

/// Wire chunk → Mata rows. `sfld`/`csum` are left empty for the receiver to
/// derive from the fields, as upstream does.
pub fn chunk_to_rows(chunk: Chunk) -> SyncChunkData {
    SyncChunkData {
        notes: chunk
            .notes
            .into_iter()
            .map(|n| SyncNoteRow {
                id: n.id,
                guid: n.guid,
                mid: n.mid,
                mod_secs: n.mtime,
                usn: n.usn,
                tags: n.tags,
                flds: n.fields,
                sfld: String::new(),
                csum: 0,
                flags: i64::from(n.flags),
                data: n.data,
            })
            .collect(),
        cards: chunk
            .cards
            .into_iter()
            .map(|c| SyncCardRow {
                id: c.id,
                nid: c.nid,
                did: c.did,
                ord: i64::from(c.ord),
                mod_secs: c.mtime,
                usn: c.usn,
                card_type: i64::from(c.ctype),
                queue: i64::from(c.queue),
                due: c.due,
                ivl: c.ivl,
                factor: i64::from(c.factor),
                reps: i64::from(c.reps),
                lapses: i64::from(c.lapses),
                left: i64::from(c.left),
                odue: c.odue,
                odid: c.odid,
                flags: i64::from(c.flags),
                data: c.data,
            })
            .collect(),
        revlog: chunk
            .revlog
            .into_iter()
            .map(|r| SyncRevlogRow {
                id: r.id,
                cid: r.cid,
                usn: r.usn,
                ease: r.ease,
                ivl: r.ivl,
                last_ivl: r.last_ivl,
                factor: r.factor,
                time_ms: r.time,
                rev_type: r.kind,
            })
            .collect(),
        done: chunk.done,
    }
}

/// Mata rows → wire chunk. `usn_override` stamps every row, as an upstream
/// client does with the server's usn when sending pending rows.
pub fn rows_to_chunk(rows: &SyncChunkData, usn_override: Option<i64>) -> SyncResult<Chunk> {
    let usn = |u: i64| usn_override.unwrap_or(u);
    let field_u32 = |field: &str, v: i64| {
        u32::try_from(v).map_err(|_| SyncError::Internal(format!("card {field} {v} out of u32")))
    };
    let field_u8 = |field: &str, v: i64| {
        u8::try_from(v).map_err(|_| SyncError::Internal(format!("card {field} {v} out of u8")))
    };
    let field_i8 = |field: &str, v: i64| {
        i8::try_from(v).map_err(|_| SyncError::Internal(format!("card {field} {v} out of i8")))
    };
    let cards = rows
        .cards
        .iter()
        .map(|c| {
            Ok(CardEntry {
                id: c.id,
                nid: c.nid,
                did: c.did,
                ord: field_u32("ord", c.ord)?,
                mtime: c.mod_secs,
                usn: usn(c.usn),
                ctype: field_u8("type", c.card_type)?,
                queue: field_i8("queue", c.queue)?,
                due: c.due,
                ivl: c.ivl,
                factor: field_u32("factor", c.factor)?,
                reps: field_u32("reps", c.reps)?,
                lapses: field_u32("lapses", c.lapses)?,
                left: field_u32("left", c.left)?,
                odue: c.odue,
                odid: c.odid,
                flags: field_u32("flags", c.flags)?,
                data: c.data.clone(),
            })
        })
        .collect::<SyncResult<Vec<_>>>()?;
    Ok(Chunk {
        done: rows.done,
        revlog: rows
            .revlog
            .iter()
            .map(|r| RevlogEntry {
                id: r.id,
                cid: r.cid,
                usn: usn(r.usn),
                ease: r.ease,
                ivl: r.ivl,
                last_ivl: r.last_ivl,
                factor: r.factor,
                time: r.time_ms,
                kind: r.rev_type,
            })
            .collect(),
        cards,
        notes: rows
            .notes
            .iter()
            .map(|n| NoteEntry {
                id: n.id,
                guid: n.guid.clone(),
                mid: n.mid,
                mtime: n.mod_secs,
                usn: usn(n.usn),
                tags: n.tags.clone(),
                fields: n.flds.clone(),
                sfld: Value::String(String::new()),
                csum: Value::String(String::new()),
                // Upstream never syncs note flags or data.
                flags: 0,
                data: String::new(),
            })
            .collect(),
    })
}

// ---------------------------------------------------------------------------
// applyChanges
// ---------------------------------------------------------------------------

/// `{models, decks: [decks, dconf], tags, conf?, crt?}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct UnchunkedChanges {
    // Required, as upstream's `UnchunkedChanges`: a body without them is not a
    // set of changes (a misframed one, like `[{"changes": ...}]`, would otherwise
    // read as "nothing changed"), and upstream answers it with 400.
    #[serde(rename = "models")]
    pub notetypes: Vec<Value>,
    #[serde(rename = "decks")]
    pub decks_and_config: DecksAndConfig,
    pub tags: Vec<String>,
    /// Only sent by the side whose collection is newer.
    #[serde(rename = "conf", default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Map<String, Value>>,
    #[serde(rename = "crt", default, skip_serializing_if = "Option::is_none")]
    pub creation_stamp: Option<i64>,
}

/// `[decks, dconf]`.
#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
pub struct DecksAndConfig {
    pub decks: Vec<Value>,
    pub config: Vec<Value>,
}

impl Serialize for DecksAndConfig {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (&self.decks, &self.config).serialize(s)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApplyChangesRequest {
    pub changes: UnchunkedChanges,
}

/// Mata rows → schema 11 JSON. `usn_override` mirrors an upstream client
/// stamping outgoing objects with the server's usn.
pub fn changes_to_wire(
    rows: &CollectionChanges,
    usn_override: Option<i64>,
    config: Option<Map<String, Value>>,
    creation_stamp: Option<i64>,
) -> SyncResult<UnchunkedChanges> {
    let mut notetypes = Vec::with_capacity(rows.notetypes.len());
    for nt in &rows.notetypes {
        let mut nt = nt.clone();
        if let Some(usn) = usn_override {
            nt.usn = usn;
        }
        let group = NotetypeRows {
            fields: rows
                .fields
                .iter()
                .filter(|f| f.ntid == nt.id)
                .cloned()
                .collect(),
            templates: rows
                .templates
                .iter()
                .filter(|t| t.ntid == nt.id)
                .cloned()
                .collect(),
            notetype: nt,
        };
        notetypes.push(notetype_to_schema11(&group)?);
    }
    let mut decks = Vec::with_capacity(rows.decks.len());
    for deck in &rows.decks {
        let mut deck = deck.clone();
        if let Some(usn) = usn_override {
            deck.usn = usn;
        }
        decks.push(deck_to_schema11(&deck)?);
    }
    let mut dconf = Vec::with_capacity(rows.deck_config.len());
    for conf in &rows.deck_config {
        let mut conf = conf.clone();
        if let Some(usn) = usn_override {
            conf.usn = usn;
        }
        dconf.push(deck_config_to_schema11(&conf)?);
    }
    Ok(UnchunkedChanges {
        notetypes,
        decks_and_config: DecksAndConfig {
            decks,
            config: dconf,
        },
        tags: rows.tags.iter().map(|t| t.tag.clone()).collect(),
        config,
        creation_stamp,
    })
}

/// The whole config table as upstream's `conf` map (key → JSON value).
pub fn config_map(rows: &[SyncConfigRow]) -> SyncResult<Map<String, Value>> {
    let mut map = Map::new();
    for row in rows {
        let value: Value = serde_json::from_slice(&row.val).map_err(|e| {
            SyncError::Internal(format!("config value {:?} is not JSON: {e}", row.key))
        })?;
        map.insert(row.key.clone(), value);
    }
    Ok(map)
}

/// Schema 11 JSON → Mata rows. Tags and config entries take `latest_usn`, as in
/// upstream's merge; notetypes, decks and deck configs keep the usn they carry.
pub fn changes_from_wire(
    changes: &UnchunkedChanges,
    latest_usn: i64,
    now_secs: i64,
) -> SyncResult<CollectionChanges> {
    let mut rows = CollectionChanges::default();
    for nt in &changes.notetypes {
        let group = notetype_from_schema11(nt).map_err(SyncError::from_peer_data)?;
        rows.fields.extend(group.fields);
        rows.templates.extend(group.templates);
        rows.notetypes.push(group.notetype);
    }
    for deck in &changes.decks_and_config.decks {
        rows.decks
            .push(deck_from_schema11(deck).map_err(SyncError::from_peer_data)?);
    }
    for conf in &changes.decks_and_config.config {
        rows.deck_config
            .push(deck_config_from_schema11(conf).map_err(SyncError::from_peer_data)?);
    }
    for tag in &changes.tags {
        // Upstream registers a peer's tag as `Tag::new(name, latest_usn)`, whose
        // `expanded: false` is stored as collapsed = 1; existing tags stay untouched.
        rows.tags.push(SyncTagRow {
            tag: tag.clone(),
            usn: latest_usn,
            collapsed: 1,
            config: None,
        });
    }
    if let Some(config) = &changes.config {
        let sorted: BTreeMap<&String, &Value> = config.iter().collect();
        for (key, value) in sorted {
            rows.config.push(SyncConfigRow {
                key: key.clone(),
                usn: latest_usn,
                mtime_secs: now_secs,
                val: serde_json::to_vec(value)?,
            });
        }
    }
    Ok(rows)
}

/// Field and template rows of `rows` grouped by notetype id.
pub fn notetype_shapes(
    rows: &CollectionChanges,
) -> BTreeMap<i64, (Vec<&SyncFieldRow>, Vec<&SyncTemplateRow>)> {
    let mut map: BTreeMap<i64, (Vec<&SyncFieldRow>, Vec<&SyncTemplateRow>)> = BTreeMap::new();
    for f in &rows.fields {
        map.entry(f.ntid).or_default().0.push(f);
    }
    for t in &rows.templates {
        map.entry(t.ntid).or_default().1.push(t);
    }
    map
}

// ---------------------------------------------------------------------------
// sanity check
// ---------------------------------------------------------------------------

/// `[[new, learn, review], cards, notes, revlog, graves, models, decks, deck_config]`.
///
/// Unsigned 32-bit as upstream's `SanityCheckCounts`: a request with a negative or
/// wider count fails to parse there (HTTP 400) instead of comparing as "bad".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct WireSanityCounts {
    pub counts: (u32, u32, u32),
    pub cards: u32,
    pub notes: u32,
    pub revlog: u32,
    pub graves: u32,
    #[serde(rename = "models")]
    pub notetypes: u32,
    pub decks: u32,
    pub deck_config: u32,
}

impl Serialize for WireSanityCounts {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        (
            [self.counts.0, self.counts.1, self.counts.2],
            self.cards,
            self.notes,
            self.revlog,
            self.graves,
            self.notetypes,
            self.decks,
            self.deck_config,
        )
            .serialize(s)
    }
}

impl TryFrom<&SanityCheckCounts> for WireSanityCounts {
    type Error = SyncError;

    fn try_from(c: &SanityCheckCounts) -> SyncResult<Self> {
        let wire = |name: &str, n: i64| {
            u32::try_from(n)
                .map_err(|_| SyncError::Internal(format!("sanity count {name} = {n} is not a u32")))
        };
        Ok(Self {
            counts: (
                wire("new", c.due_counts[0])?,
                wire("learn", c.due_counts[1])?,
                wire("review", c.due_counts[2])?,
            ),
            cards: wire("cards", c.cards)?,
            notes: wire("notes", c.notes)?,
            revlog: wire("revlog", c.revlog)?,
            graves: wire("graves", c.graves)?,
            notetypes: wire("models", c.notetypes)?,
            decks: wire("decks", c.decks)?,
            deck_config: wire("deck_config", c.deck_config)?,
        })
    }
}

impl WireSanityCounts {
    /// Upstream zeroes due counts and graves before comparing: clients on
    /// older schemas may send duplicate deletion markers.
    pub fn comparable(mut self) -> Self {
        self.counts = (0, 0, 0);
        self.graves = 0;
        self
    }
}

/// The body of `chunk`, `finish`, `abort` and `download` (upstream `EmptyInput`,
/// with the same serde shape): `{}` or `{"_pad": null}`. Anything else is a
/// malformed request there (HTTP 400), so it is here too.
/// Mata's own `/mata/v1/replay-checkpoints` answer: how many checkpoints of the request
/// the server now holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayCheckpointsStored {
    pub stored: usize,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyInput {
    #[serde(default)]
    _pad: std::marker::PhantomData<()>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanityCheckRequest {
    pub client: WireSanityCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SanityCheckStatus {
    Ok,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanityCheckResponse {
    pub status: SanityCheckStatus,
    #[serde(rename = "c", default)]
    pub client: Option<WireSanityCounts>,
    #[serde(rename = "s", default)]
    pub server: Option<WireSanityCounts>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_changes_requires_models_decks_and_tags_like_upstream() -> SyncResult<()> {
        let whole: UnchunkedChanges =
            serde_json::from_str(r#"{"models":[],"decks":[[],[]],"tags":[]}"#)?;
        assert_eq!(whole, UnchunkedChanges::default());
        for partial in [
            r#"{}"#,
            r#"{"decks":[[],[]],"tags":[]}"#,
            r#"{"models":[],"tags":[]}"#,
            r#"{"models":[],"decks":[[],[]]}"#,
        ] {
            assert!(
                serde_json::from_str::<UnchunkedChanges>(partial).is_err(),
                "{partial}"
            );
        }
        Ok(())
    }

    #[test]
    fn chunk_rows_are_positional_like_upstream() -> SyncResult<()> {
        let chunk = Chunk {
            done: true,
            revlog: vec![RevlogEntry {
                id: 1,
                cid: 2,
                usn: 3,
                ease: 3,
                ivl: 4,
                last_ivl: -600,
                factor: 2500,
                time: 4200,
                kind: 1,
            }],
            cards: vec![CardEntry {
                id: 2,
                nid: 5,
                did: 1,
                ord: 0,
                mtime: 9,
                usn: 3,
                ctype: 2,
                queue: 2,
                due: 10,
                ivl: 4,
                factor: 2500,
                reps: 1,
                lapses: 0,
                left: 0,
                odue: 0,
                odid: 0,
                flags: 0,
                data: "{}".into(),
            }],
            notes: vec![NoteEntry {
                id: 5,
                guid: "g".into(),
                mid: 7,
                mtime: 9,
                usn: 3,
                tags: " a ".into(),
                fields: "x\u{1f}y".into(),
                sfld: Value::Null,
                csum: Value::Null,
                flags: 0,
                data: String::new(),
            }],
        };
        let json = serde_json::to_value(&chunk)?;
        assert_eq!(
            json,
            json!({
                "done": true,
                "revlog": [[1, 2, 3, 3, 4, -600, 2500, 4200, 1]],
                "cards": [[2, 5, 1, 0, 9, 3, 2, 2, 10, 4, 2500, 1, 0, 0, 0, 0, 0, "{}"]],
                "notes": [[5, "g", 7, 9, 3, " a ", "x\u{1f}y", "", "", 0, ""]],
            })
        );
        let back: Chunk = serde_json::from_value(json)?;
        assert_eq!(back.cards, chunk.cards);
        assert_eq!(back.revlog, chunk.revlog);
        Ok(())
    }

    #[test]
    fn card_numbers_sent_as_floats_are_accepted() -> SyncResult<()> {
        let card: CardEntry = serde_json::from_value(json!([
            2, 5, 1, 0, 9.0, 3, 2, 2, 10.0, 4.0, 2500, 1, 0, 0, 0.0, 0, 0, ""
        ]))?;
        assert_eq!((card.mtime, card.due, card.ivl), (9, 10, 4));
        Ok(())
    }

    #[test]
    fn card_unsigned_wire_fields_reject_negative_values() {
        let base = [
            json!(2),
            json!(5),
            json!(1),
            json!(0),
            json!(9),
            json!(3),
            json!(2),
            json!(-1), // queue may be negative (suspended/buried)
            json!(10),
            json!(4),
            json!(2500),
            json!(1),
            json!(0),
            json!(0),
            json!(0),
            json!(0),
            json!(0),
            json!(""),
        ];
        assert!(serde_json::from_value::<CardEntry>(Value::Array(base.to_vec())).is_ok());
        // ord, type, factor, reps, lapses, left, flags are unsigned on the wire.
        for idx in [3, 6, 10, 11, 12, 13, 16] {
            let mut bad = base.to_vec();
            bad[idx] = json!(-1);
            assert!(
                serde_json::from_value::<CardEntry>(Value::Array(bad)).is_err(),
                "expected index {idx} = -1 to fail deserialization"
            );
        }
    }

    #[test]
    fn sanity_counts_and_start_match_upstream_shapes() -> SyncResult<()> {
        let counts = WireSanityCounts {
            counts: (1, 2, 3),
            cards: 4,
            notes: 5,
            revlog: 6,
            graves: 7,
            notetypes: 8,
            decks: 9,
            deck_config: 10,
        };
        let json = serde_json::to_value(SanityCheckRequest { client: counts })?;
        assert_eq!(json, json!({"client": [[1, 2, 3], 4, 5, 6, 7, 8, 9, 10]}));
        assert_eq!(
            serde_json::from_value::<SanityCheckRequest>(json)?.client,
            counts
        );
        // Upstream's counts are u32: a negative one is a malformed request.
        assert!(
            serde_json::from_value::<SanityCheckRequest>(
                json!({"client": [[0, 0, 0], 4, 5, -1, 7, 8, 9, 10]})
            )
            .is_err()
        );

        let legacy: StartRequest = serde_json::from_value(json!({
            "minUsn": 4, "lnewer": true,
            "graves": {"cards": ["1"], "decks": [], "notes": ["2", "3"]},
        }))?;
        assert_eq!(
            legacy.deprecated_client_graves,
            Some(Graves {
                cards: vec![1],
                decks: vec![],
                notes: vec![2, 3]
            })
        );
        let modern: StartRequest = serde_json::from_value(json!({"minUsn": 0, "lnewer": false}))?;
        assert_eq!(modern.deprecated_client_graves, None);
        Ok(())
    }

    #[test]
    fn unchunked_changes_use_upstream_layout() -> SyncResult<()> {
        let changes = UnchunkedChanges {
            tags: vec!["t".into()],
            ..UnchunkedChanges::default()
        };
        assert_eq!(
            serde_json::to_value(&changes)?,
            json!({"models": [], "decks": [[], []], "tags": ["t"]})
        );
        Ok(())
    }
}
