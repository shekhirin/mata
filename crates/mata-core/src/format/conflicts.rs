//! Rows two sides changed between syncs, and what a sync did about them.
//!
//! Anki keeps the newer row and silently drops the other. Mata merges the pair against
//! their common base ([`super::merge`]) and records here every part that genuinely
//! collided, with the value that lost, so a user can see it and take it back.

use rusqlite::{Connection, Row};
use serde::{Deserialize, Serialize};

use crate::collection::{ANKI_FIELD_SEPARATOR, CardRecord, parse_anki_tags};
use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::format::history::{card_base, note_base};
use crate::format::merge::{
    CardMerge, CardPart, NoteConflictPart, NoteContent, NoteMerge, Side, merge_card, merge_note,
};

pub const COMPONENT: Component = Component {
    name: "conflicts",
    migrations: &[MIGRATION_1],
    triggers: "",
    synced: &[],
    adopt: |_| Ok(()),
};

const MIGRATION_1: &str = r#"
CREATE TABLE mata.sync_conflicts (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    kind        TEXT NOT NULL CHECK (kind IN ('note', 'card')),
    entity_id   INTEGER NOT NULL,
    -- JSON: [`ConflictPart`].
    part        TEXT NOT NULL,
    kept        TEXT NOT NULL CHECK (kept IN ('local', 'remote')),
    -- JSON: the side that lost, whole ([`LostValue`]).
    lost        TEXT NOT NULL,
    -- The later of the two sides' modification times.
    mod         INTEGER NOT NULL
) STRICT;
CREATE INDEX mata.ix_sync_conflicts_entity ON sync_conflicts (kind, entity_id);
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictPart {
    Note(NoteConflictPart),
    Card(CardPart),
}

/// The losing side as it was before the sync replaced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LostValue {
    Note(NoteContent),
    Card(CardRecord),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncConflict {
    pub id: i64,
    pub entity_id: i64,
    pub part: ConflictPart,
    pub kept: Side,
    pub lost: LostValue,
    pub mod_secs: i64,
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Local => "local",
        Side::Remote => "remote",
    }
}

fn conflict_from_row(row: &Row<'_>) -> rusqlite::Result<(i64, i64, String, String, String, i64)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
    ))
}

/// Every recorded conflict, newest first.
pub fn list(conn: &Connection) -> MataResult<Vec<SyncConflict>> {
    let mut stmt = conn.prepare(
        "SELECT id, entity_id, part, kept, lost, mod FROM mata.sync_conflicts ORDER BY id DESC",
    )?;
    let rows = stmt.query_map([], conflict_from_row)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, entity_id, part, kept, lost, mod_secs) = row?;
        out.push(SyncConflict {
            id,
            entity_id,
            part: serde_json::from_str(&part)?,
            kept: match kept.as_str() {
                "local" => Side::Local,
                "remote" => Side::Remote,
                other => {
                    return Err(MataError::SchemaViolation(format!(
                        "sync conflict {id} kept unknown side {other}"
                    )));
                }
            },
            lost: serde_json::from_str(&lost)?,
            mod_secs,
        });
    }
    Ok(out)
}

pub fn dismiss(conn: &Connection, conflict_id: i64) -> MataResult<()> {
    if conn.execute(
        "DELETE FROM mata.sync_conflicts WHERE id = ?1",
        [conflict_id],
    )? == 0
    {
        return Err(MataError::NotFound(format!("sync conflict {conflict_id}")));
    }
    Ok(())
}

fn record(
    conn: &Connection,
    kind: &str,
    entity_id: i64,
    part: &ConflictPart,
    kept: Side,
    lost: &LostValue,
    mod_secs: i64,
) -> MataResult<()> {
    conn.execute(
        "INSERT INTO mata.sync_conflicts (kind, entity_id, part, kept, lost, mod)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        (
            kind,
            entity_id,
            serde_json::to_string(part)?,
            side_name(kept),
            serde_json::to_string(lost)?,
            mod_secs,
        ),
    )?;
    Ok(())
}

pub(crate) fn note_content_from_raw(
    mid: i64,
    flds: &str,
    tags: &str,
    mod_secs: i64,
) -> NoteContent {
    NoteContent {
        notetype_id: mid,
        fields: flds
            .split(ANKI_FIELD_SEPARATOR)
            .map(str::to_string)
            .collect(),
        tags: parse_anki_tags(tags),
        mod_secs,
    }
}

/// Merges an incoming note into one pending locally, recording what collided. Run
/// before the incoming row is written, while the local base is still recorded.
pub(crate) fn merge_pending_note(
    conn: &Connection,
    note_id: i64,
    local: &NoteContent,
    remote: &NoteContent,
) -> MataResult<NoteMerge> {
    let base = note_base(conn, note_id)?.map(|b| NoteContent {
        notetype_id: b.notetype_id,
        fields: b.fields,
        tags: b.tags,
        mod_secs: b.mod_secs,
    });
    let merge = merge_note(base.as_ref(), local, remote);
    for conflict in &merge.conflicts {
        let lost = match conflict.kept {
            Side::Local => remote,
            Side::Remote => local,
        };
        record(
            conn,
            "note",
            note_id,
            &ConflictPart::Note(conflict.part.clone()),
            conflict.kept,
            &LostValue::Note(lost.clone()),
            merge.merged.mod_secs,
        )?;
    }
    Ok(merge)
}

/// Card counterpart of [`merge_pending_note`].
pub(crate) fn merge_pending_card(
    conn: &Connection,
    local: &CardRecord,
    remote: &CardRecord,
) -> MataResult<CardMerge> {
    let base = card_base(conn, local.id)?;
    let merge = merge_card(base.as_ref(), local, remote);
    for conflict in &merge.conflicts {
        let lost = match conflict.kept {
            Side::Local => remote,
            Side::Remote => local,
        };
        record(
            conn,
            "card",
            local.id,
            &ConflictPart::Card(conflict.part),
            conflict.kept,
            &LostValue::Card(lost.clone()),
            merge.merged.mod_secs,
        )?;
    }
    Ok(merge)
}
