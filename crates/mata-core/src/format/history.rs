//! Note revisions recorded by the capture triggers in [`super`]: undo for saved edits,
//! recovery of deleted notes, and the base versions three-way merges compare against.

use rusqlite::{Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use crate::collection::{ANKI_FIELD_SEPARATOR, CardRecord, card_from_row, parse_anki_tags};
use crate::error::MataResult;
use crate::format::Component;
use crate::format::replicate::{MergePolicy, SyncedTable};

pub const COMPONENT: Component = Component {
    name: "history",
    migrations: &[MIGRATION_1],
    triggers: CAPTURE_TRIGGERS,
    synced: &[SyncedTable {
        table: "note_revisions",
        key: &["key"],
        columns: &[
            "key", "note_id", "guid", "mid", "mod", "usn", "tags", "flds", "deleted",
        ],
        policy: MergePolicy::AppendOnly,
    }],
    adopt: |_| Ok(()),
};

/// Registers the SQL functions the capture triggers call; once per connection.
pub(crate) fn register_functions(conn: &Connection) -> MataResult<()> {
    use rusqlite::functions::FunctionFlags;
    conn.create_scalar_function(
        "mata_revision_key",
        6,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            Ok(revision_key(
                ctx.get(0)?,
                ctx.get(1)?,
                ctx.get(2)?,
                &ctx.get::<String>(3)?,
                &ctx.get::<String>(4)?,
                ctx.get::<i64>(5)? == 1,
            ))
        },
    )?;
    Ok(())
}

/// Names a note version by its content. Length prefixes keep the encoding unambiguous.
pub fn revision_key(
    note_id: i64,
    notetype_id: i64,
    mod_secs: i64,
    tags: &str,
    flds: &str,
    deleted: bool,
) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(&note_id.to_le_bytes());
    hasher.update(&notetype_id.to_le_bytes());
    hasher.update(&mod_secs.to_le_bytes());
    for text in [tags, flds] {
        hasher.update(&(text.len() as u64).to_le_bytes());
        hasher.update(text.as_bytes());
    }
    hasher.update(&[u8::from(deleted)]);
    hasher.finalize().to_hex().to_string()
}

// 1: note revisions and card sync bases.
const MIGRATION_1: &str = r#"
    -- Every version of a note that a write replaced or deleted. A row whose usn is not
    -- -1 was the synced version when it was replaced: the base a three-way merge compares
    -- both sides against. `key` names the version's content, so devices that recorded
    -- the same version (both edited from one synced state) hold it once after a layer
    -- sync; `lusn` is the layer sync's (see [`super::replicate`]).
    CREATE TABLE mata.note_revisions (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        key         TEXT NOT NULL UNIQUE,
        lusn        INTEGER NOT NULL DEFAULT -1,
        note_id     INTEGER NOT NULL,
        guid        TEXT NOT NULL,
        mid         INTEGER NOT NULL,
        mod         INTEGER NOT NULL,
        usn         INTEGER NOT NULL,
        tags        TEXT NOT NULL,
        flds        TEXT NOT NULL,
        deleted     INTEGER NOT NULL CHECK (deleted IN (0, 1))
    ) STRICT;
    CREATE INDEX mata.ix_note_revisions_note ON note_revisions (note_id, id);
    CREATE INDEX mata.ix_note_revisions_deleted ON note_revisions (deleted, id) WHERE deleted = 1;
    CREATE INDEX mata.ix_note_revisions_lusn ON note_revisions (lusn);

    -- The last synced version of each card that has local changes since: the base for
    -- merging a card both sides changed.
    CREATE TABLE mata.card_bases (
        card_id     INTEGER NOT NULL PRIMARY KEY,
        nid         INTEGER NOT NULL,
        did         INTEGER NOT NULL,
        ord         INTEGER NOT NULL,
        mod         INTEGER NOT NULL,
        usn         INTEGER NOT NULL,
        type        INTEGER NOT NULL,
        queue       INTEGER NOT NULL,
        due         INTEGER NOT NULL,
        ivl         INTEGER NOT NULL,
        factor      INTEGER NOT NULL,
        reps        INTEGER NOT NULL,
        lapses      INTEGER NOT NULL,
        left        INTEGER NOT NULL,
        odue        INTEGER NOT NULL,
        odid        INTEGER NOT NULL,
        flags       INTEGER NOT NULL,
        data        TEXT NOT NULL
    ) STRICT;
    "#;

/// TEMP triggers that record replaced note versions and card bases.
///
/// `INSERT OR REPLACE` (sync, import) deletes without firing DELETE triggers unless
/// `recursive_triggers` is on, so replacing an existing row is caught by the INSERT
/// triggers instead. SQLite forbids qualified names as trigger write targets; the
/// Mata tables exist only in `mata`, so unqualified names resolve there.
const CAPTURE_TRIGGERS: &str = r#"
-- Rows here pause note capture for the connection: a schema change rewrites every note
-- of a notetype into its new layout, which is not an edit (see [`super::schema`]).
CREATE TEMP TABLE IF NOT EXISTS mata_capture_paused (one INTEGER PRIMARY KEY CHECK (one = 1));
CREATE TEMP TRIGGER IF NOT EXISTS mata_note_replaced_by_update
BEFORE UPDATE OF mid, flds, tags ON main.notes
WHEN (OLD.mid IS NOT NEW.mid OR OLD.flds IS NOT NEW.flds OR OLD.tags IS NOT NEW.tags)
 AND NOT EXISTS (SELECT 1 FROM temp.mata_capture_paused)
BEGIN
    INSERT OR IGNORE INTO note_revisions (key, note_id, guid, mid, mod, usn, tags, flds, deleted)
    VALUES (mata_revision_key(OLD.id, OLD.mid, OLD.mod, OLD.tags, OLD.flds, 0),
            OLD.id, OLD.guid, OLD.mid, OLD.mod, OLD.usn, OLD.tags, OLD.flds, 0);
END;

CREATE TEMP TRIGGER IF NOT EXISTS mata_note_replaced_by_insert
BEFORE INSERT ON main.notes
WHEN NOT EXISTS (SELECT 1 FROM temp.mata_capture_paused) AND EXISTS (
    SELECT 1 FROM main.notes AS cur
    WHERE cur.id = NEW.id
      AND (cur.mid IS NOT NEW.mid OR cur.flds IS NOT NEW.flds OR cur.tags IS NOT NEW.tags)
)
BEGIN
    INSERT OR IGNORE INTO note_revisions (key, note_id, guid, mid, mod, usn, tags, flds, deleted)
    SELECT mata_revision_key(id, mid, mod, tags, flds, 0), id, guid, mid, mod, usn, tags, flds, 0
    FROM main.notes WHERE id = NEW.id;
END;

CREATE TEMP TRIGGER IF NOT EXISTS mata_note_deleted
BEFORE DELETE ON main.notes
WHEN NOT EXISTS (SELECT 1 FROM temp.mata_capture_paused)
BEGIN
    INSERT OR IGNORE INTO note_revisions (key, note_id, guid, mid, mod, usn, tags, flds, deleted)
    VALUES (mata_revision_key(OLD.id, OLD.mid, OLD.mod, OLD.tags, OLD.flds, 1),
            OLD.id, OLD.guid, OLD.mid, OLD.mod, OLD.usn, OLD.tags, OLD.flds, 1);
END;

CREATE TEMP TRIGGER IF NOT EXISTS mata_card_base_by_update
BEFORE UPDATE ON main.cards
WHEN OLD.usn != -1 AND NEW.usn = -1
BEGIN
    INSERT OR REPLACE INTO card_bases
        (card_id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses,
         left, odue, odid, flags, data)
    VALUES (OLD.id, OLD.nid, OLD.did, OLD.ord, OLD.mod, OLD.usn, OLD.type, OLD.queue,
            OLD.due, OLD.ivl, OLD.factor, OLD.reps, OLD.lapses, OLD.left, OLD.odue,
            OLD.odid, OLD.flags, OLD.data);
END;

CREATE TEMP TRIGGER IF NOT EXISTS mata_card_base_by_insert
BEFORE INSERT ON main.cards
WHEN NEW.usn = -1
 AND EXISTS (SELECT 1 FROM main.cards AS cur WHERE cur.id = NEW.id AND cur.usn != -1)
BEGIN
    INSERT OR REPLACE INTO card_bases
        (card_id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses,
         left, odue, odid, flags, data)
    SELECT id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses,
           left, odue, odid, flags, data
    FROM main.cards WHERE id = NEW.id;
END;

CREATE TEMP TRIGGER IF NOT EXISTS mata_card_base_dropped
AFTER DELETE ON main.cards
BEGIN
    DELETE FROM card_bases WHERE card_id = OLD.id;
END;
"#;

/// One replaced or deleted version of a note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteRevision {
    /// Increases with every recorded revision, across all notes.
    pub id: i64,
    pub note_id: i64,
    pub guid: String,
    pub notetype_id: i64,
    /// When this version was written (`notes.mod`), not when it was replaced.
    pub mod_secs: i64,
    /// `-1` if the version had not been synced yet; otherwise it was the synced version.
    pub usn: i64,
    pub tags: Vec<String>,
    pub fields: Vec<String>,
    /// The note was deleted; this is its last content.
    pub deleted: bool,
}

impl NoteRevision {
    pub fn was_synced(&self) -> bool {
        self.usn != -1
    }
}

const REVISION_COLUMNS: &str = "id, note_id, guid, mid, mod, usn, tags, flds, deleted";

fn revision_from_row(row: &Row<'_>) -> rusqlite::Result<NoteRevision> {
    let tags: String = row.get(6)?;
    let flds: String = row.get(7)?;
    Ok(NoteRevision {
        id: row.get(0)?,
        note_id: row.get(1)?,
        guid: row.get(2)?,
        notetype_id: row.get(3)?,
        mod_secs: row.get(4)?,
        usn: row.get(5)?,
        tags: parse_anki_tags(&tags),
        fields: flds
            .split(ANKI_FIELD_SEPARATOR)
            .map(str::to_string)
            .collect(),
        deleted: row.get::<_, i64>(8)? == 1,
    })
}

/// Every recorded revision of `note_id`, oldest first. The note's current content is
/// not among them: it is the note itself.
pub fn note_revisions(conn: &Connection, note_id: i64) -> MataResult<Vec<NoteRevision>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REVISION_COLUMNS} FROM mata.note_revisions WHERE note_id = ?1 ORDER BY mod, id"
    ))?;
    let rows = stmt.query_map([note_id], revision_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn note_revision(conn: &Connection, revision_id: i64) -> MataResult<Option<NoteRevision>> {
    Ok(conn
        .query_row(
            &format!("SELECT {REVISION_COLUMNS} FROM mata.note_revisions WHERE id = ?1"),
            [revision_id],
            revision_from_row,
        )
        .optional()?)
}

/// The last content of each note that was deleted and has not come back, most recently
/// deleted first.
pub fn deleted_notes(conn: &Connection) -> MataResult<Vec<NoteRevision>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {REVISION_COLUMNS} FROM mata.note_revisions AS r
         WHERE r.deleted = 1
           AND r.id = (SELECT id FROM mata.note_revisions WHERE note_id = r.note_id
                       ORDER BY mod DESC, deleted DESC, id DESC LIMIT 1)
           AND NOT EXISTS (SELECT 1 FROM main.notes WHERE id = r.note_id)
         ORDER BY r.id DESC"
    ))?;
    let rows = stmt.query_map([], revision_from_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The synced version a pending note was edited from, if the note is pending and that
/// version was recorded. A note added locally since the last sync has none.
pub fn note_base(conn: &Connection, note_id: i64) -> MataResult<Option<NoteRevision>> {
    // The first edit after a sync replaces a row whose usn is not -1, so the synced
    // revision with the highest usn is the version both sides last agreed on. Ordering
    // by usn, not by arrival, matters once other devices' revisions arrive by layer
    // sync: an older synced version recorded elsewhere may arrive after ours.
    Ok(conn
        .query_row(
            &format!(
                "SELECT {REVISION_COLUMNS} FROM mata.note_revisions
                 WHERE note_id = ?1 AND usn != -1 AND deleted = 0
                   AND EXISTS (SELECT 1 FROM main.notes WHERE id = ?1 AND usn = -1)
                 ORDER BY usn DESC, mod DESC, id DESC LIMIT 1"
            ),
            [note_id],
            revision_from_row,
        )
        .optional()?)
}

/// The synced version a pending card changed from; see [`note_base`].
pub fn card_base(conn: &Connection, card_id: i64) -> MataResult<Option<CardRecord>> {
    Ok(conn
        .query_row(
            "SELECT b.card_id, b.nid, b.did, b.ord, b.mod, b.usn, b.type, b.queue, b.due,
                    b.ivl, b.factor, b.reps, b.lapses, b.left, b.odue, b.odid, b.flags, b.data
             FROM mata.card_bases AS b
             JOIN main.cards AS c ON c.id = b.card_id
             WHERE b.card_id = ?1 AND c.usn = -1",
            [card_id],
            card_from_row,
        )
        .optional()?)
}

/// Drops revisions written before `before_mod_secs` (retention is the caller's policy),
/// except the base of every note still pending sync, which a merge may yet need.
pub fn prune_note_revisions(conn: &Connection, before_mod_secs: i64) -> MataResult<usize> {
    Ok(conn.execute(
        "DELETE FROM mata.note_revisions
         WHERE mod < ?1
           AND id NOT IN (
               SELECT base FROM (
                   SELECT (SELECT r.id FROM mata.note_revisions AS r
                           WHERE r.note_id = n.id AND r.usn != -1 AND r.deleted = 0
                           ORDER BY r.usn DESC, r.mod DESC, r.id DESC LIMIT 1) AS base
                   FROM main.notes AS n WHERE n.usn = -1
               )
               -- A pending note never synced has no base; one NULL here would make
               -- `NOT IN` NULL for every row and prune nothing.
               WHERE base IS NOT NULL
           )",
        [before_mod_secs],
    )?)
}
