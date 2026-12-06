use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use rusqlite::backup::Backup;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::collection::{
    ANKI_FIELD_SEPARATOR, CardRecord, Collection, card_from_row, read_sort_field,
    validate_card_state,
};
use crate::error::{MataError, MataResult};
use crate::platform::Clock;
use crate::schema::{sanity_check_conn, verify_schema_v18};

/// Maximum uncompressed Sync v11 chunk payload size (4 MiB).
pub const SYNC_CHUNK_BYTES_MAX: usize = 4 * 1024 * 1024;

/// Maximum full SQLite database payload accepted during `/sync/upload` or `/sync/download` (256 MiB).
pub const SYNC_DB_BYTES_MAX: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanityCheckCounts {
    pub due_counts: [i64; 3],
    pub cards: i64,
    pub notes: i64,
    pub revlog: i64,
    pub graves: i64,
    pub notetypes: i64,
    pub decks: i64,
    pub deck_config: i64,
}

impl SanityCheckCounts {
    /// Compares structural collection counts between client and server per Anki `sanityCheck2`.
    pub fn matches_remote(&self, other: &Self) -> bool {
        self.cards == other.cards
            && self.notes == other.notes
            && self.revlog == other.revlog
            && self.notetypes == other.notetypes
            && self.decks == other.decks
            && self.deck_config == other.deck_config
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GraveBatch {
    pub cards: Vec<i64>,
    pub notes: Vec<i64>,
    pub decks: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncNotetypeRow {
    pub id: i64,
    pub name: String,
    pub mtime_secs: i64,
    pub usn: i64,
    pub config: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncFieldRow {
    pub ntid: i64,
    pub ord: i64,
    pub name: String,
    pub config: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTemplateRow {
    pub ntid: i64,
    pub ord: i64,
    pub name: String,
    pub mtime_secs: i64,
    pub usn: i64,
    pub config: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDeckRow {
    pub id: i64,
    pub name: String,
    pub mtime_secs: i64,
    pub usn: i64,
    pub common: Vec<u8>,
    pub kind: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncDeckConfigRow {
    pub id: i64,
    pub name: String,
    pub mtime_secs: i64,
    pub usn: i64,
    pub config: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncConfigRow {
    pub key: String,
    pub usn: i64,
    pub mtime_secs: i64,
    pub val: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTagRow {
    pub tag: String,
    pub usn: i64,
    pub collapsed: i64,
    pub config: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CollectionChanges {
    pub notetypes: Vec<SyncNotetypeRow>,
    pub fields: Vec<SyncFieldRow>,
    pub templates: Vec<SyncTemplateRow>,
    pub decks: Vec<SyncDeckRow>,
    pub deck_config: Vec<SyncDeckConfigRow>,
    pub config: Vec<SyncConfigRow>,
    pub tags: Vec<SyncTagRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncNoteRow {
    pub id: i64,
    pub guid: String,
    pub mid: i64,
    pub mod_secs: i64,
    pub usn: i64,
    pub tags: String,
    pub flds: String,
    pub sfld: String,
    pub csum: i64,
    pub flags: i64,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncCardRow {
    pub id: i64,
    pub nid: i64,
    pub did: i64,
    pub ord: i64,
    pub mod_secs: i64,
    pub usn: i64,
    pub card_type: i64,
    pub queue: i64,
    pub due: i64,
    pub ivl: i64,
    pub factor: i64,
    pub reps: i64,
    pub lapses: i64,
    pub left: i64,
    pub odue: i64,
    pub odid: i64,
    pub flags: i64,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRevlogRow {
    pub id: i64,
    pub cid: i64,
    pub usn: i64,
    pub ease: i64,
    pub ivl: i64,
    pub last_ivl: i64,
    pub factor: i64,
    pub time_ms: i64,
    pub rev_type: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ChunkCursor {
    pub last_note_id: i64,
    pub notes_done: bool,
    pub last_card_id: i64,
    pub cards_done: bool,
    pub last_revlog_id: i64,
    pub revlog_done: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SyncChunkData {
    pub notes: Vec<SyncNoteRow>,
    pub cards: Vec<SyncCardRow>,
    pub revlog: Vec<SyncRevlogRow>,
    pub done: bool,
}

pub fn compute_sanity_counts(col: &Collection, clock: &dyn Clock) -> MataResult<SanityCheckCounts> {
    let conn = col.anki_connection();
    let col_crt: i64 = conn.query_row("SELECT crt FROM col WHERE id = 1", [], |r| r.get(0))?;
    let today_day = (clock.now_epoch_secs() - col_crt).div_euclid(86_400);

    let new_due: i64 = conn.query_row("SELECT COUNT(*) FROM cards WHERE queue = 0", [], |r| {
        r.get(0)
    })?;
    let lrn_due: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cards WHERE queue = 1 OR queue = 3",
        [],
        |r| r.get(0),
    )?;
    let rev_due: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cards WHERE queue = 2 AND due <= ?1",
        [today_day],
        |r| r.get(0),
    )?;

    let cards: i64 = conn.query_row("SELECT COUNT(*) FROM cards", [], |r| r.get(0))?;
    let notes: i64 = conn.query_row("SELECT COUNT(*) FROM notes", [], |r| r.get(0))?;
    let revlog: i64 = conn.query_row("SELECT COUNT(*) FROM revlog", [], |r| r.get(0))?;
    let graves: i64 = conn.query_row("SELECT COUNT(*) FROM graves", [], |r| r.get(0))?;
    let notetypes: i64 = conn.query_row("SELECT COUNT(*) FROM notetypes", [], |r| r.get(0))?;
    let decks: i64 = conn.query_row("SELECT COUNT(*) FROM decks", [], |r| r.get(0))?;
    let deck_config: i64 = conn.query_row("SELECT COUNT(*) FROM deck_config", [], |r| r.get(0))?;

    Ok(SanityCheckCounts {
        due_counts: [new_due, lrn_due, rev_due],
        cards,
        notes,
        revlog,
        graves,
        notetypes,
        decks,
        deck_config,
    })
}

pub fn extract_graves_since_usn(col: &Collection, min_usn: i64) -> MataResult<GraveBatch> {
    let conn = col.anki_connection();
    let mut stmt = conn.prepare(
        "SELECT oid, type FROM graves WHERE usn = -1 OR usn > ?1 ORDER BY type ASC, oid ASC",
    )?;
    let rows = stmt.query_map([min_usn], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
    })?;

    let mut batch = GraveBatch::default();
    for row in rows {
        let (oid, gtype) = row?;
        match gtype {
            0 => batch.cards.push(oid),
            1 => batch.notes.push(oid),
            2 => batch.decks.push(oid),
            other => {
                return Err(MataError::SchemaViolation(format!(
                    "unknown grave type {other} for oid {oid}"
                )));
            }
        }
    }
    Ok(batch)
}

pub fn extract_changes_since_usn(col: &Collection, min_usn: i64) -> MataResult<CollectionChanges> {
    let conn = col.anki_connection();
    let mut changes = CollectionChanges::default();
    let mut changed_ntids = BTreeSet::new();

    {
        let mut stmt = conn.prepare(
            "SELECT id, name, mtime_secs, usn, config FROM notetypes
             WHERE usn = -1 OR usn > ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([min_usn], |r| {
            Ok(SyncNotetypeRow {
                id: r.get(0)?,
                name: r.get(1)?,
                mtime_secs: r.get(2)?,
                usn: r.get(3)?,
                config: r.get(4)?,
            })
        })?;
        for row in rows {
            let nt = row?;
            changed_ntids.insert(nt.id);
            changes.notetypes.push(nt);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT ntid, ord, name, mtime_secs, usn, config FROM templates
             WHERE usn = -1 OR usn > ?1 ORDER BY ntid ASC, ord ASC",
        )?;
        let rows = stmt.query_map([min_usn], |r| {
            Ok(SyncTemplateRow {
                ntid: r.get(0)?,
                ord: r.get(1)?,
                name: r.get(2)?,
                mtime_secs: r.get(3)?,
                usn: r.get(4)?,
                config: r.get(5)?,
            })
        })?;
        for row in rows {
            let tpl = row?;
            changed_ntids.insert(tpl.ntid);
            changes.templates.push(tpl);
        }
    }

    for &ntid in &changed_ntids {
        let mut f_stmt = conn.prepare(
            "SELECT ntid, ord, name, config FROM fields WHERE ntid = ?1 ORDER BY ord ASC",
        )?;
        let f_rows = f_stmt.query_map([ntid], |r| {
            Ok(SyncFieldRow {
                ntid: r.get(0)?,
                ord: r.get(1)?,
                name: r.get(2)?,
                config: r.get(3)?,
            })
        })?;
        for row in f_rows {
            changes.fields.push(row?);
        }

        if changes.templates.iter().all(|t| t.ntid != ntid) {
            let mut t_stmt = conn.prepare(
                "SELECT ntid, ord, name, mtime_secs, usn, config FROM templates
                 WHERE ntid = ?1 ORDER BY ord ASC",
            )?;
            let t_rows = t_stmt.query_map([ntid], |r| {
                Ok(SyncTemplateRow {
                    ntid: r.get(0)?,
                    ord: r.get(1)?,
                    name: r.get(2)?,
                    mtime_secs: r.get(3)?,
                    usn: r.get(4)?,
                    config: r.get(5)?,
                })
            })?;
            for row in t_rows {
                changes.templates.push(row?);
            }
        }
    }
    changes
        .templates
        .sort_by(|a, b| a.ntid.cmp(&b.ntid).then(a.ord.cmp(&b.ord)));

    {
        let mut stmt = conn.prepare(
            "SELECT id, name, mtime_secs, usn, common, kind FROM decks
             WHERE usn = -1 OR usn > ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([min_usn], |r| {
            Ok(SyncDeckRow {
                id: r.get(0)?,
                name: r.get(1)?,
                mtime_secs: r.get(2)?,
                usn: r.get(3)?,
                common: r.get(4)?,
                kind: r.get(5)?,
            })
        })?;
        for row in rows {
            changes.decks.push(row?);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT id, name, mtime_secs, usn, config FROM deck_config
             WHERE usn = -1 OR usn > ?1 ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([min_usn], |r| {
            Ok(SyncDeckConfigRow {
                id: r.get(0)?,
                name: r.get(1)?,
                mtime_secs: r.get(2)?,
                usn: r.get(3)?,
                config: r.get(4)?,
            })
        })?;
        for row in rows {
            changes.deck_config.push(row?);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT key, usn, mtime_secs, val FROM config
             WHERE usn = -1 OR usn > ?1 ORDER BY key ASC",
        )?;
        let rows = stmt.query_map([min_usn], |r| {
            Ok(SyncConfigRow {
                key: r.get(0)?,
                usn: r.get(1)?,
                mtime_secs: r.get(2)?,
                val: r.get(3)?,
            })
        })?;
        for row in rows {
            changes.config.push(row?);
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT tag, usn, collapsed, config FROM tags
             WHERE usn = -1 OR usn > ?1 ORDER BY tag ASC",
        )?;
        let rows = stmt.query_map([min_usn], |r| {
            Ok(SyncTagRow {
                tag: r.get(0)?,
                usn: r.get(1)?,
                collapsed: r.get(2)?,
                config: r.get(3)?,
            })
        })?;
        for row in rows {
            changes.tags.push(row?);
        }
    }

    Ok(changes)
}

pub fn extract_chunk(
    col: &Collection,
    min_usn: i64,
    cursor: &mut ChunkCursor,
    max_bytes: usize,
) -> MataResult<SyncChunkData> {
    if max_bytes == 0 {
        return Err(MataError::InvalidInput(
            "sync chunk max_bytes must be > 0".to_string(),
        ));
    }
    if max_bytes > SYNC_CHUNK_BYTES_MAX {
        return Err(MataError::BoundExceeded {
            name: "sync_chunk_bytes",
            limit: SYNC_CHUNK_BYTES_MAX,
        });
    }

    let conn = col.anki_connection();
    let mut chunk = SyncChunkData::default();
    let mut used_bytes = 32usize;

    if !cursor.notes_done {
        let mut stmt = conn.prepare(
            "SELECT id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data
             FROM notes
             WHERE (usn = -1 OR usn > ?1) AND id > ?2
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map((min_usn, cursor.last_note_id), |r| {
            Ok(SyncNoteRow {
                id: r.get(0)?,
                guid: r.get(1)?,
                mid: r.get(2)?,
                mod_secs: r.get(3)?,
                usn: r.get(4)?,
                tags: r.get(5)?,
                flds: r.get(6)?,
                sfld: read_sort_field(r, 7)?,
                csum: r.get(8)?,
                flags: r.get(9)?,
                data: r.get(10)?,
            })
        })?;

        let mut hit_limit = false;
        for row in rows {
            let note = row?;
            let row_bytes = serde_json::to_vec(&note)?.len() + 2;
            if used_bytes.saturating_add(row_bytes) > max_bytes {
                if chunk.notes.is_empty() && chunk.cards.is_empty() && chunk.revlog.is_empty() {
                    return Err(MataError::BoundExceeded {
                        name: "sync_chunk_bytes",
                        limit: max_bytes,
                    });
                }
                hit_limit = true;
                break;
            }
            used_bytes += row_bytes;
            cursor.last_note_id = note.id;
            chunk.notes.push(note);
        }
        if !hit_limit {
            cursor.notes_done = true;
        } else {
            chunk.done = false;
            return Ok(chunk);
        }
    }

    if !cursor.cards_done {
        let mut stmt = conn.prepare(
            "SELECT id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data
             FROM cards
             WHERE (usn = -1 OR usn > ?1) AND id > ?2
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map((min_usn, cursor.last_card_id), |r| {
            Ok(SyncCardRow {
                id: r.get(0)?,
                nid: r.get(1)?,
                did: r.get(2)?,
                ord: r.get(3)?,
                mod_secs: r.get(4)?,
                usn: r.get(5)?,
                card_type: r.get(6)?,
                queue: r.get(7)?,
                due: r.get(8)?,
                ivl: r.get(9)?,
                factor: r.get(10)?,
                reps: r.get(11)?,
                lapses: r.get(12)?,
                left: r.get(13)?,
                odue: r.get(14)?,
                odid: r.get(15)?,
                flags: r.get(16)?,
                data: r.get(17)?,
            })
        })?;

        let mut hit_limit = false;
        for row in rows {
            let card = row?;
            let row_bytes = serde_json::to_vec(&card)?.len() + 2;
            if used_bytes.saturating_add(row_bytes) > max_bytes {
                if chunk.notes.is_empty() && chunk.cards.is_empty() && chunk.revlog.is_empty() {
                    return Err(MataError::BoundExceeded {
                        name: "sync_chunk_bytes",
                        limit: max_bytes,
                    });
                }
                hit_limit = true;
                break;
            }
            used_bytes += row_bytes;
            cursor.last_card_id = card.id;
            chunk.cards.push(card);
        }
        if !hit_limit {
            cursor.cards_done = true;
        } else {
            chunk.done = false;
            return Ok(chunk);
        }
    }

    if !cursor.revlog_done {
        let mut stmt = conn.prepare(
            "SELECT id, cid, usn, ease, ivl, lastIvl, factor, time, type
             FROM revlog
             WHERE (usn = -1 OR usn > ?1) AND id > ?2
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map((min_usn, cursor.last_revlog_id), |r| {
            Ok(SyncRevlogRow {
                id: r.get(0)?,
                cid: r.get(1)?,
                usn: r.get(2)?,
                ease: r.get(3)?,
                ivl: r.get(4)?,
                last_ivl: r.get(5)?,
                factor: r.get(6)?,
                time_ms: r.get(7)?,
                rev_type: r.get(8)?,
            })
        })?;

        let mut hit_limit = false;
        for row in rows {
            let rev = row?;
            let row_bytes = serde_json::to_vec(&rev)?.len() + 2;
            if used_bytes.saturating_add(row_bytes) > max_bytes {
                if chunk.notes.is_empty() && chunk.cards.is_empty() && chunk.revlog.is_empty() {
                    return Err(MataError::BoundExceeded {
                        name: "sync_chunk_bytes",
                        limit: max_bytes,
                    });
                }
                hit_limit = true;
                break;
            }
            used_bytes += row_bytes;
            cursor.last_revlog_id = rev.id;
            chunk.revlog.push(rev);
        }
        if !hit_limit {
            cursor.revlog_done = true;
        }
    }

    chunk.done = cursor.notes_done && cursor.cards_done && cursor.revlog_done;
    Ok(chunk)
}

pub fn apply_graves(col: &mut Collection, graves: &GraveBatch) -> MataResult<()> {
    let tx = col.anki_connection_mut().unchecked_transaction()?;
    for &card_id in &graves.cards {
        tx.execute("DELETE FROM cards WHERE id = ?1", [card_id])?;
    }
    for &note_id in &graves.notes {
        tx.execute("DELETE FROM cards WHERE nid = ?1", [note_id])?;
        tx.execute("DELETE FROM notes WHERE id = ?1", [note_id])?;
    }
    for &deck_id in &graves.decks {
        tx.execute("DELETE FROM cards WHERE did = ?1", [deck_id])?;
        tx.execute("DELETE FROM decks WHERE id = ?1", [deck_id])?;
    }
    tx.commit()?;
    Ok(())
}

/// Merges a peer's unchunked changes with upstream's rules: an incoming object
/// replaces the stored one unless the stored copy is newer; a newer notetype
/// whose field or template count differs means the peers diverged in schema,
/// which only a full sync can resolve; names that collide with a different
/// object get `+` appended (the name columns are unique); tags are only added.
/// A sync peer's whole config replaces ours (upstream `set_all_config`): the
/// sender always sends every key, so a key it lacks was removed there.
pub fn replace_all_config(col: &mut Collection, rows: &[SyncConfigRow]) -> MataResult<()> {
    let tx = col.anki_connection_mut().unchecked_transaction()?;
    tx.execute("DELETE FROM config", [])?;
    for cfg in rows {
        tx.execute(
            "INSERT INTO config (KEY, usn, mtime_secs, val) VALUES (?1, ?2, ?3, ?4)",
            (&cfg.key, cfg.usn, cfg.mtime_secs, &cfg.val),
        )?;
    }
    tx.commit()?;
    Ok(())
}

/// Once our whole config has gone to a sync peer, no key is pending any more
/// (upstream `changed_config` → `clear_config_usns`).
pub fn clear_config_usns(col: &mut Collection) -> MataResult<()> {
    col.anki_connection()
        .execute("UPDATE config SET usn = 0 WHERE usn != 0", [])?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NameConflict {
    /// Server side (and plain `apply_changes`): existing holder keeps the name,
    /// incoming row gets `+` appended until unique (matches upstream's sync server).
    RenameIncoming,
    /// Client side: incoming server row keeps its name, existing local holder gets `+`
    /// appended so client and server converge on the same id -> name mapping.
    RenameExisting,
}

pub fn apply_changes(col: &mut Collection, changes: &CollectionChanges) -> MataResult<()> {
    apply_changes_with(
        col,
        changes,
        NameConflict::RenameIncoming,
        |_existing_usn, existing_mtime, incoming_mtime| existing_mtime <= incoming_mtime,
    )
}

/// Applies unchunked changes from a sync peer so both ends converge on ties and name
/// collisions:
/// - On a same-second `mtime_secs` tie between two pending edits, the server keeps its
///   copy (matching upstream's sync server) and the client takes the server's copy,
///   instead of both overwriting each other and swapping rows permanently.
/// - On a deck or notetype name collision between distinct ids, the server renames the
///   incoming row (`+`) and the client renames its colliding local row (`+`) so both
///   sides agree on which id owns the unsuffixed name.
pub fn apply_changes_from_peer(
    col: &mut Collection,
    changes: &CollectionChanges,
    pending: LocalPending,
) -> MataResult<()> {
    match pending {
        LocalPending::AfterUsn(_) => apply_changes_with(
            col,
            changes,
            NameConflict::RenameIncoming,
            |existing_usn, existing_mtime, incoming_mtime| {
                !pending.contains(existing_usn) || existing_mtime < incoming_mtime
            },
        ),
        LocalPending::Unsynced => apply_changes_with(
            col,
            changes,
            NameConflict::RenameExisting,
            |existing_usn, existing_mtime, incoming_mtime| {
                !pending.contains(existing_usn) || existing_mtime <= incoming_mtime
            },
        ),
    }
}

fn apply_changes_with<F>(
    col: &mut Collection,
    changes: &CollectionChanges,
    conflict: NameConflict,
    should_replace: F,
) -> MataResult<()>
where
    F: Fn(i64, i64, i64) -> bool,
{
    let tx = col.anki_connection_mut().unchecked_transaction()?;

    for dc in &changes.deck_config {
        let existing: Option<(i64, i64)> = tx
            .query_row(
                "SELECT mtime_secs, usn FROM deck_config WHERE id = ?1",
                [dc.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if existing.is_none_or(|(m, u)| should_replace(u, m, dc.mtime_secs)) {
            tx.execute(
                "INSERT OR REPLACE INTO deck_config (id, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                (dc.id, &dc.name, dc.mtime_secs, dc.usn, &dc.config),
            )?;
        }
    }

    for deck in &changes.decks {
        let existing: Option<(i64, i64)> = tx
            .query_row(
                "SELECT mtime_secs, usn FROM decks WHERE id = ?1",
                [deck.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if existing.is_none_or(|(m, u)| should_replace(u, m, deck.mtime_secs)) {
            let name = resolve_name(&tx, "decks", deck.id, &deck.name, conflict)?;
            tx.execute(
                "INSERT OR REPLACE INTO decks (id, name, mtime_secs, usn, common, kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    deck.id,
                    &name,
                    deck.mtime_secs,
                    deck.usn,
                    &deck.common,
                    &deck.kind,
                ),
            )?;
        }
    }

    for nt in &changes.notetypes {
        let incoming_fields: Vec<&SyncFieldRow> =
            changes.fields.iter().filter(|f| f.ntid == nt.id).collect();
        let incoming_templates: Vec<&SyncTemplateRow> = changes
            .templates
            .iter()
            .filter(|t| t.ntid == nt.id)
            .collect();
        let existing: Option<(i64, i64)> = tx
            .query_row(
                "SELECT mtime_secs, usn FROM notetypes WHERE id = ?1",
                [nt.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((existing_mtime, existing_usn)) = existing {
            if !should_replace(existing_usn, existing_mtime, nt.mtime_secs) {
                continue;
            }
            let count = |table: &str| -> MataResult<usize> {
                let n: i64 = tx.query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE ntid = ?1"),
                    [nt.id],
                    |r| r.get(0),
                )?;
                Ok(usize::try_from(n).unwrap_or(usize::MAX))
            };
            if count("fields")? != incoming_fields.len()
                || count("templates")? != incoming_templates.len()
            {
                return Err(MataError::InvalidInput(format!(
                    "notetype {} schema changed; a full sync is required",
                    nt.id
                )));
            }
        }
        let name = resolve_name(&tx, "notetypes", nt.id, &nt.name, conflict)?;
        tx.execute(
            "INSERT OR REPLACE INTO notetypes (id, name, mtime_secs, usn, config)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            (nt.id, &name, nt.mtime_secs, nt.usn, &nt.config),
        )?;
        // Positions are the ords, and names are unique per notetype, so the old
        // rows must go before the new ones arrive.
        tx.execute("DELETE FROM fields WHERE ntid = ?1", [nt.id])?;
        tx.execute("DELETE FROM templates WHERE ntid = ?1", [nt.id])?;
        for field in incoming_fields {
            tx.execute(
                "INSERT INTO fields (ntid, ord, name, config) VALUES (?1, ?2, ?3, ?4)",
                (field.ntid, field.ord, &field.name, &field.config),
            )?;
        }
        for tpl in incoming_templates {
            tx.execute(
                "INSERT INTO templates (ntid, ord, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    tpl.ntid,
                    tpl.ord,
                    &tpl.name,
                    tpl.mtime_secs,
                    tpl.usn,
                    &tpl.config,
                ),
            )?;
        }
    }

    for cfg in &changes.config {
        tx.execute(
            "INSERT OR REPLACE INTO config (KEY, usn, mtime_secs, val) VALUES (?1, ?2, ?3, ?4)",
            (&cfg.key, cfg.usn, cfg.mtime_secs, &cfg.val),
        )?;
    }

    for tag in &changes.tags {
        tx.execute(
            "INSERT OR IGNORE INTO tags (tag, usn, collapsed, config) VALUES (?1, ?2, ?3, ?4)",
            (&tag.tag, tag.usn, tag.collapsed, &tag.config),
        )?;
    }

    tx.commit()?;
    col.refresh_id_floor()?;
    Ok(())
}

fn resolve_name(
    conn: &Connection,
    table: &str,
    id: i64,
    name: &str,
    conflict: NameConflict,
) -> MataResult<String> {
    match conflict {
        NameConflict::RenameIncoming => unique_name(conn, table, id, name),
        NameConflict::RenameExisting => {
            let holder: Option<(i64, String)> = conn
                .query_row(
                    &format!("SELECT id, name FROM {table} WHERE name = ?1 AND id != ?2 LIMIT 1"),
                    (name, id),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((holder_id, holder_name)) = holder {
                let mut candidate = format!("{holder_name}+");
                loop {
                    let taken: Option<i64> = conn
                        .query_row(
                            &format!("SELECT id FROM {table} WHERE name = ?1 AND id != ?2 LIMIT 1"),
                            (&candidate, holder_id),
                            |r| r.get(0),
                        )
                        .optional()?;
                    if taken.is_none() {
                        break;
                    }
                    candidate.push('+');
                }
                conn.execute(
                    &format!("UPDATE {table} SET name = ?1 WHERE id = ?2"),
                    (&candidate, holder_id),
                )?;
            }
            Ok(name.to_string())
        }
    }
}

/// Upstream's `ensure_*_name_unique`: append `+` while another object owns the
/// name. The comparison uses the column's `unicase` collation.
fn unique_name(conn: &Connection, table: &str, id: i64, name: &str) -> MataResult<String> {
    let mut candidate = name.to_string();
    loop {
        let taken: Option<i64> = conn
            .query_row(
                &format!("SELECT id FROM {table} WHERE name = ?1 AND id != ?2 LIMIT 1"),
                (&candidate, id),
                |r| r.get(0),
            )
            .optional()?;
        if taken.is_none() {
            return Ok(candidate);
        }
        candidate.push('+');
    }
}

pub fn apply_chunk(col: &mut Collection, chunk: &SyncChunkData) -> MataResult<()> {
    apply_chunk_with(col, chunk, |_existing_usn, existing_mod, incoming_mod| {
        incoming_mod >= existing_mod
    })
}

/// Which of our rows changed since the peer last saw them (upstream
/// `Usn::is_pending_sync`), and so compete with the peer's copy by `mod`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalPending {
    /// A client's rows not yet sent (`usn = -1`).
    Unsynced,
    /// A server's rows stamped after the client's last sync (`usn > since_usn`),
    /// plus rows already written during the current session (`usn = -1`):
    /// another device or an earlier chunk in this session wrote them, so an
    /// incoming row only wins if its `mod` is strictly newer.
    AfterUsn(i64),
}

impl LocalPending {
    fn contains(self, usn: i64) -> bool {
        match self {
            Self::Unsynced => usn == -1,
            Self::AfterUsn(since_usn) => usn == -1 || usn > since_usn,
        }
    }
}

/// Applies a chunk received from a sync peer with Anki's merge rule: the
/// peer's row replaces ours unless ours is `pending` and at least as recent.
///
/// Unlike [`apply_chunk`]'s plain newest-`mod`-wins, this converges under
/// clock skew: a row already synced is always superseded by the peer's newer
/// revision, whatever its timestamp says.
pub fn apply_chunk_from_peer(
    col: &mut Collection,
    chunk: &SyncChunkData,
    pending: LocalPending,
) -> MataResult<()> {
    apply_chunk_with(col, chunk, |existing_usn, existing_mod, incoming_mod| {
        !pending.contains(existing_usn) || existing_mod < incoming_mod
    })
}

/// What a client applies from its sync server: rows it has not changed since the last
/// sync are replaced, and rows it has are merged three-way with the incoming ones
/// ([`crate::format::merge`]). A merge that differs from the incoming row stays pending
/// (usn -1), so the client's upload carries the merged row to the server; the incoming
/// row becomes its new base. Collisions are recorded in [`crate::format::conflicts`].
pub fn apply_chunk_merging_pending(col: &mut Collection, chunk: &SyncChunkData) -> MataResult<()> {
    let mut plain = SyncChunkData {
        done: chunk.done,
        revlog: chunk.revlog.clone(),
        ..SyncChunkData::default()
    };
    let conn = col.anki_connection();
    let tx = conn.unchecked_transaction()?;
    let mut merged_notes = Vec::new();
    for note in &chunk.notes {
        let local: Option<(String, i64, String, String, i64, i64, String)> = tx
            .query_row(
                "SELECT guid, mid, flds, tags, mod, flags, data FROM notes WHERE id = ?1 AND usn = -1",
                [note.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()?;
        let Some((_, mid, flds, tags, mod_secs, flags, data)) = local else {
            plain.notes.push(note.clone());
            continue;
        };
        let local = crate::format::conflicts::note_content_from_raw(mid, &flds, &tags, mod_secs);
        let remote = crate::format::conflicts::note_content_from_raw(
            note.mid,
            &note.flds,
            &note.tags,
            note.mod_secs,
        );
        let merge = crate::format::conflicts::merge_pending_note(&tx, note.id, &local, &remote)?;
        if merge.equals(&remote) {
            plain.notes.push(note.clone());
        } else {
            let local_newer = mod_secs > note.mod_secs;
            let keep_local = merge.equals(&local);
            merged_notes.push((
                note.clone(),
                merge.merged,
                if local_newer { flags } else { note.flags },
                if local_newer { data } else { note.data.clone() },
                keep_local,
            ));
        }
    }
    let mut merged_cards = Vec::new();
    for card in &chunk.cards {
        let local = tx
            .query_row(
                "SELECT id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data
                 FROM cards WHERE id = ?1 AND usn = -1",
                [card.id],
                card_from_row,
            )
            .optional()?;
        let Some(local) = local else {
            plain.cards.push(card.clone());
            continue;
        };
        let remote = card_record_from_sync(card);
        validate_card_state(&remote)?;
        let merge = crate::format::conflicts::merge_pending_card(&tx, &local, &remote)?;
        let same = |a: &CardRecord, b: &CardRecord| {
            CardRecord {
                mod_secs: 0,
                usn: 0,
                ..a.clone()
            } == CardRecord {
                mod_secs: 0,
                usn: 0,
                ..b.clone()
            }
        };
        if same(&merge.merged, &remote) {
            plain.cards.push(card.clone());
        } else {
            merged_cards.push((remote, merge.merged.clone(), same(&merge.merged, &local)));
        }
    }
    tx.commit()?;

    // Plain rows replace whatever is there, as for an unchanged local row.
    apply_chunk_with(col, &plain, |_, _, _| true)?;

    let tx = col.anki_connection().unchecked_transaction()?;
    for (remote, mut merged, flags, data, keep_local) in merged_notes {
        // A merge that differs from the incoming row is a new edit superseding it. Servers
        // (upstream's, AnkiWeb's, mata-server's) keep their own row unless the incoming one
        // is strictly newer, so it must leave here with a later `mod` than the server's;
        // otherwise a same-second merge is dropped and this device never converges.
        let supersedes = merged.mod_secs > remote.mod_secs;
        merged.mod_secs = merged.mod_secs.max(remote.mod_secs + 1);
        if !keep_local || !supersedes {
            let keys =
                crate::collection::derive_note_keys(&tx, merged.notetype_id, &merged.fields)?;
            tx.execute(
                "UPDATE notes SET mid = ?1, flds = ?2, sfld = ?3, csum = ?4, tags = ?5, mod = ?6,
                     flags = ?7, data = ?8, usn = -1
                 WHERE id = ?9",
                rusqlite::params![
                    merged.notetype_id,
                    merged.fields.join(&ANKI_FIELD_SEPARATOR.to_string()),
                    &keys.sort_field,
                    keys.checksum,
                    crate::collection::format_anki_tags(&merged.tags),
                    merged.mod_secs,
                    flags,
                    &data,
                    remote.id,
                ],
            )?;
        }
        // The server now holds the incoming row: that is what both sides agree on.
        tx.execute(
            "INSERT OR IGNORE INTO mata.note_revisions (key, note_id, guid, mid, mod, usn, tags, flds, deleted)
             VALUES (mata_revision_key(?1, ?3, ?4, ?6, ?7, 0), ?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
            (remote.id, &remote.guid, remote.mid, remote.mod_secs, remote.usn, &remote.tags, &remote.flds),
        )?;
    }
    for (remote, mut merged, keep_local) in merged_cards {
        // As for notes: the merged card must be strictly newer than the server's.
        let supersedes = merged.mod_secs > remote.mod_secs;
        merged.mod_secs = merged.mod_secs.max(remote.mod_secs + 1);
        if !keep_local || !supersedes {
            tx.execute(
                "UPDATE cards SET did = ?1, mod = ?2, usn = -1, type = ?3, queue = ?4, due = ?5,
                     ivl = ?6, factor = ?7, reps = ?8, lapses = ?9, left = ?10, odue = ?11,
                     odid = ?12, flags = ?13, data = ?14
                 WHERE id = ?15",
                rusqlite::params![
                    merged.deck_id,
                    merged.mod_secs,
                    merged.card_type,
                    merged.queue,
                    merged.due,
                    merged.ivl,
                    merged.factor,
                    merged.reps,
                    merged.lapses,
                    merged.left,
                    merged.odue,
                    merged.odid,
                    merged.flags,
                    &merged.data,
                    merged.id,
                ],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO mata.card_bases
                 (card_id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses,
                  left, odue, odid, flags, data)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
            rusqlite::params![
                remote.id, remote.note_id, remote.deck_id, remote.ord, remote.mod_secs, remote.usn,
                remote.card_type, remote.queue, remote.due, remote.ivl, remote.factor, remote.reps,
                remote.lapses, remote.left, remote.odue, remote.odid, remote.flags, &remote.data,
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn card_record_from_sync(card: &SyncCardRow) -> CardRecord {
    CardRecord {
        id: card.id,
        note_id: card.nid,
        deck_id: card.did,
        ord: card.ord,
        mod_secs: card.mod_secs,
        usn: card.usn,
        card_type: card.card_type,
        queue: card.queue,
        due: card.due,
        ivl: card.ivl,
        factor: card.factor,
        reps: card.reps,
        lapses: card.lapses,
        left: card.left,
        odue: card.odue,
        odid: card.odid,
        flags: card.flags,
        data: card.data.clone(),
    }
}

fn apply_chunk_with(
    col: &mut Collection,
    chunk: &SyncChunkData,
    replace: impl Fn(i64, i64, i64) -> bool,
) -> MataResult<()> {
    for card in &chunk.cards {
        let record = CardRecord {
            id: card.id,
            note_id: card.nid,
            deck_id: card.did,
            ord: card.ord,
            mod_secs: card.mod_secs,
            usn: card.usn,
            card_type: card.card_type,
            queue: card.queue,
            due: card.due,
            ivl: card.ivl,
            factor: card.factor,
            reps: card.reps,
            lapses: card.lapses,
            left: card.left,
            odue: card.odue,
            odid: card.odid,
            flags: card.flags,
            data: card.data.clone(),
        };
        validate_card_state(&record)?;
    }

    let tx = col.anki_connection_mut().unchecked_transaction()?;

    for note in &chunk.notes {
        let existing: Option<(i64, i64)> = tx
            .query_row("SELECT usn, mod FROM notes WHERE id = ?1", [note.id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if existing.is_none_or(|(usn, m)| replace(usn, m, note.mod_secs)) {
            tx.execute(
                "INSERT OR REPLACE INTO notes
                 (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                (
                    note.id,
                    &note.guid,
                    note.mid,
                    note.mod_secs,
                    note.usn,
                    &note.tags,
                    &note.flds,
                    &note.sfld,
                    note.csum,
                    note.flags,
                    &note.data,
                ),
            )?;
        }
    }

    for card in &chunk.cards {
        let existing: Option<(i64, i64)> = tx
            .query_row("SELECT usn, mod FROM cards WHERE id = ?1", [card.id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        if existing.is_none_or(|(usn, m)| replace(usn, m, card.mod_secs)) {
            tx.execute(
                "INSERT OR REPLACE INTO cards
                 (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                rusqlite::params![
                    card.id,
                    card.nid,
                    card.did,
                    card.ord,
                    card.mod_secs,
                    card.usn,
                    card.card_type,
                    card.queue,
                    card.due,
                    card.ivl,
                    card.factor,
                    card.reps,
                    card.lapses,
                    card.left,
                    card.odue,
                    card.odid,
                    card.flags,
                    &card.data,
                ],
            )?;
        }
    }

    for rev in &chunk.revlog {
        tx.execute(
            "INSERT OR IGNORE INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            (
                rev.id,
                rev.cid,
                rev.usn,
                rev.ease,
                rev.ivl,
                rev.last_ivl,
                rev.factor,
                rev.time_ms,
                rev.rev_type,
            ),
        )?;
    }

    tx.commit()?;
    col.refresh_id_floor()?;
    Ok(())
}

pub fn mark_synced(col: &mut Collection, new_usn: i64, synced_mod_ms: i64) -> MataResult<()> {
    let tx = col.anki_connection_mut().unchecked_transaction()?;
    crate::format::clear_card_bases(&tx)?;
    tx.execute("UPDATE notes SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("UPDATE cards SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("UPDATE revlog SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("UPDATE decks SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("UPDATE deck_config SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("UPDATE notetypes SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("UPDATE templates SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("UPDATE config SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("UPDATE tags SET usn = ?1 WHERE usn = -1", [new_usn])?;
    tx.execute("DELETE FROM graves WHERE usn = -1", [])?;
    tx.execute(
        "UPDATE col SET usn = ?1, ls = ?2, mod = ?2, dty = 0 WHERE id = 1",
        (new_usn, synced_mod_ms),
    )?;
    tx.commit()?;

    col.clear_undo_checkpoints()?;
    Ok(())
}

/// Readies a collection to be uploaded whole (upstream `before_upload`): the
/// server stores the file as sent, so the uploader does the bookkeeping. Nothing
/// is pending any more (usns 0), deletions are moot (graves cleared), the usn
/// moves past every stamp in the file so the next session's rows sort after, and
/// `scm` advances so peers that synced before the upload must take a full sync
/// rather than attempting an incremental sync against a replaced collection.
pub fn prepare_full_upload(col: &mut Collection, now_ms: i64) -> MataResult<()> {
    let tx = col.anki_connection_mut().unchecked_transaction()?;
    tx.execute("DELETE FROM graves", [])?;
    for table in ["notes", "cards", "revlog", "templates", "config"] {
        tx.execute(&format!("UPDATE {table} SET usn = 0 WHERE usn = -1"), [])?;
    }
    for table in ["tags", "deck_config", "decks", "notetypes"] {
        tx.execute(&format!("UPDATE {table} SET usn = 0 WHERE usn != 0"), [])?;
    }
    tx.execute(
        "UPDATE col SET usn = usn + 1, scm = MAX(scm + 1, ?1), mod = MAX(mod + 1, ?1), ls = MAX(mod + 1, ?1), dty = 0 WHERE id = 1",
        [now_ms],
    )?;
    tx.commit()?;
    col.clear_undo_checkpoints()?;
    Ok(())
}

/// Records deletions received from a sync peer as pending (`usn = -1`) graves.
///
/// A sync server must remember every deletion so that other devices learn about
/// it on their next incremental sync; `apply_graves` alone only removes the rows.
///
/// A deletion the server already holds keeps its usn (upstream `add_grave` is
/// `INSERT OR IGNORE`): re-stamping it would send it again to the devices that
/// already applied it, including the one that deleted the row first.
pub fn record_graves(col: &mut Collection, graves: &GraveBatch) -> MataResult<()> {
    let tx = col.anki_connection_mut().unchecked_transaction()?;
    // Grave `type` codes follow Anki: 0 = card, 1 = note, 2 = deck.
    for (kind, ids) in [
        (0i64, &graves.cards),
        (1, &graves.notes),
        (2, &graves.decks),
    ] {
        for &oid in ids {
            tx.execute(
                "INSERT OR IGNORE INTO graves (oid, type, usn) VALUES (?1, ?2, -1)",
                (oid, kind),
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Server-side counterpart of [`mark_synced`]: stamps every pending (`usn = -1`)
/// row with `new_usn` and advances the collection's sync markers.
///
/// Unlike a client, the server keeps its graves (re-stamped with `new_usn`)
/// because other devices still have to download those deletions.
pub fn mark_synced_as_server(
    col: &mut Collection,
    new_usn: i64,
    synced_mod_ms: i64,
) -> MataResult<()> {
    assert!(new_usn >= 0, "server usn must be non-negative");
    let tx = col.anki_connection_mut().unchecked_transaction()?;
    for table in [
        "notes",
        "cards",
        "revlog",
        "decks",
        "deck_config",
        "notetypes",
        "templates",
        "config",
        "tags",
        "graves",
    ] {
        tx.execute(
            &format!("UPDATE {table} SET usn = ?1 WHERE usn = -1"),
            [new_usn],
        )?;
    }
    tx.execute(
        "UPDATE col SET usn = ?1, ls = ?2, mod = ?2, dty = 0 WHERE id = 1",
        (new_usn, synced_mod_ms),
    )?;
    tx.commit()?;

    col.clear_undo_checkpoints()?;
    Ok(())
}

/// Advances the collection modification stamp (`col.mod`) past both its
/// previous value and `now_ms`, so sync peers comparing stamps see a change.
pub fn mark_modified(col: &mut Collection, now_ms: i64) -> MataResult<()> {
    col.anki_connection_mut().execute(
        "UPDATE col SET mod = MAX(mod + 1, ?1) WHERE id = 1",
        [now_ms],
    )?;
    Ok(())
}

pub fn export_sqlite_bytes(col: &Collection) -> MataResult<Vec<u8>> {
    let data = col.anki_connection().serialize(rusqlite::MAIN_DB)?;
    Ok(data.to_vec())
}

/// The whole collection, Anki database and Mata layer, as one rollback point.
#[derive(Debug, Clone)]
pub struct CollectionSnapshot {
    anki: Vec<u8>,
    layer: Vec<u8>,
}

impl CollectionSnapshot {
    pub fn take(col: &Collection) -> MataResult<Self> {
        Ok(Self {
            anki: export_sqlite_bytes(col)?,
            layer: crate::format::export_layer_bytes(col.anki_connection())?,
        })
    }

    pub fn restore(&self, col: &mut Collection) -> MataResult<()> {
        // The layer first: restoring the Anki database re-runs conversion, which must
        // see the bases and history the snapshot had.
        crate::format::restore_layer_bytes(col.anki_connection_mut(), &self.layer)?;
        replace_from_sqlite_bytes(col, &self.anki)
    }
}

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

pub fn replace_from_sqlite_bytes(col: &mut Collection, sqlite_bytes: &[u8]) -> MataResult<()> {
    if sqlite_bytes.len() > SYNC_DB_BYTES_MAX {
        return Err(MataError::BoundExceeded {
            name: "sync_db_bytes",
            limit: SYNC_DB_BYTES_MAX,
        });
    }
    if !sqlite_bytes.starts_with(SQLITE_MAGIC) {
        return Err(not_sqlite());
    }

    // Upstream uploads WAL-mode images; see `open_anki_image`.
    let mem_src = crate::schema::open_anki_image(sqlite_bytes)?;
    validate_replacement(&mem_src)?;
    install_replacement(col, &mem_src)
}

/// [`replace_from_sqlite_bytes`] from a database file, which is read in place rather
/// than loaded: the caller bounds its size (it is a full upload, spooled to disk).
///
/// The file is the caller's scratch copy: its journal mode is rewritten.
pub fn replace_from_sqlite_file(col: &mut Collection, path: &Path) -> MataResult<()> {
    let src = open_replacement_file(path)?;
    validate_replacement(&src)?;
    install_replacement(col, &src)
}

/// Writes the committed Anki database to a new file at `path`, never holding it in
/// memory. `VACUUM INTO` compacts while it copies, so the file has the rows of
/// [`export_sqlite_bytes`] but not necessarily its page layout.
pub fn export_sqlite_file(col: &Collection, path: &Path) -> MataResult<()> {
    vacuum_into(col.anki_connection(), "main", path)
}

/// The Mata layer as a new file: with [`export_sqlite_file`], a snapshot of the whole
/// collection that [`restore_from_files`] puts back.
pub fn export_layer_file(col: &Collection, path: &Path) -> MataResult<()> {
    vacuum_into(col.anki_connection(), "mata", path)
}

/// Puts back a snapshot written by [`export_sqlite_file`] and [`export_layer_file`], as
/// [`CollectionSnapshot::restore`] does from bytes. The Anki database is validated
/// before either part is written, so a corrupt snapshot leaves the collection as it was.
pub fn restore_from_files(
    col: &mut Collection,
    anki_path: &Path,
    layer_path: &Path,
) -> MataResult<()> {
    let anki = open_replacement_file(anki_path)?;
    validate_replacement(&anki)?;
    let layer = open_sqlite_file(layer_path)?;
    let integrity: String = layer.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(MataError::SchemaViolation(format!(
            "Mata layer integrity check: {integrity}"
        )));
    }
    // The layer first: installing the Anki database re-runs conversion, which must see
    // the bases and history the snapshot had.
    {
        let backup = Backup::new_with_names(
            &layer,
            rusqlite::MAIN_DB,
            col.anki_connection_mut(),
            c"mata",
        )?;
        backup.run_to_completion(BACKUP_PAGES_PER_STEP, Duration::ZERO, None)?;
    }
    install_replacement(col, &anki)
}

/// An in-memory copy of `col`, Anki database and Mata layer both, for a sync session to
/// work on. `col` is committed: it passed the checks [`replace_from_sqlite_bytes`] makes
/// on foreign bytes when it was written, and its layer already describes its rows.
/// Copying the layer rather than converting the copy from scratch skips rebuilding the
/// search index for every note, which was nearly all of the server's `/sync/start`.
pub fn clone_in_memory(col: &Collection, clock: &dyn Clock) -> MataResult<Collection> {
    let mut copy = Collection::open_in_memory(clock)?;
    for schema in [rusqlite::MAIN_DB, c"mata"] {
        let backup = Backup::new_with_names(
            col.anki_connection(),
            schema,
            copy.anki_connection_mut(),
            schema,
        )?;
        backup.run_to_completion(BACKUP_PAGES_PER_STEP, Duration::ZERO, None)?;
    }
    // The copied headers carry the source's journal mode; see `format::attach`.
    crate::format::pin_rollback_journal(copy.anki_connection())?;
    copy.refresh_id_floor()?;
    Ok(copy)
}

/// Pages copied per backup step; the copy runs to completion either way, so this
/// trades nothing but how often SQLite checks for concurrent writers.
const BACKUP_PAGES_PER_STEP: std::os::raw::c_int = 1024;

fn not_sqlite() -> MataError {
    MataError::InvalidInput("payload is not a valid SQLite 3 database".to_string())
}

fn vacuum_into(conn: &Connection, schema: &str, path: &Path) -> MataResult<()> {
    let target = path.to_str().ok_or_else(|| {
        MataError::InvalidInput(format!("export path is not UTF-8: {}", path.display()))
    })?;
    conn.execute(&format!("VACUUM {schema} INTO ?1"), [target])?;
    Ok(())
}

fn open_sqlite_file(path: &Path) -> MataResult<Connection> {
    // SQLite opens any file, and an empty one as an empty database; check the magic
    // so garbage is reported as such rather than as a schema mismatch.
    let mut magic = [0u8; SQLITE_MAGIC.len()];
    let mut file = std::fs::File::open(path)?;
    if file.read_exact(&mut magic).is_err() || &magic != SQLITE_MAGIC {
        return Err(not_sqlite());
    }
    crate::schema::open_anki_file(path)
}

fn open_replacement_file(path: &Path) -> MataResult<Connection> {
    let src = open_sqlite_file(path)?;
    // Upstream uploads WAL-mode images (see `open_anki_image`). With no -wal file beside
    // it the pages are complete; a rollback journal reads them without creating one.
    let mode: String = src.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
    if mode != "delete" {
        return Err(MataError::SchemaViolation(format!(
            "upload refused journal_mode = DELETE (is {mode})"
        )));
    }
    Ok(src)
}

fn validate_replacement(src: &Connection) -> MataResult<()> {
    // Reject bit-corrupted SQLite pages (indexes, freelists, untouched tables)
    // before installing the replacement into the live collection.
    let integrity: String = src.query_row("PRAGMA integrity_check(1)", [], |r| r.get(0))?;
    if integrity != "ok" {
        return Err(MataError::SchemaViolation(format!(
            "SQLite integrity check: {integrity}"
        )));
    }
    verify_schema_v18(src)?;
    sanity_check_conn(src)?;
    let mut stmt = src.prepare(
        "SELECT id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data
         FROM cards",
    )?;
    let rows = stmt.query_map([], card_from_row)?;
    for row in rows {
        validate_card_state(&row?)?;
    }
    Ok(())
}

fn install_replacement(col: &mut Collection, src: &Connection) -> MataResult<()> {
    {
        let backup = Backup::new(src, col.anki_connection_mut())?;
        backup.run_to_completion(BACKUP_PAGES_PER_STEP, Duration::ZERO, None)?;
    }
    // The copied header carries the uploader's journal mode; see `format::attach`.
    crate::format::pin_rollback_journal(col.anki_connection())?;
    crate::format::convert(col.anki_connection())?;

    col.clear_undo_checkpoints()?;
    col.refresh_id_floor()?;
    col.sanity_check()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{NewNote, ReviewCommit, TemplateSpec};
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::revlog::{ReviewKind, RevlogInterval};

    #[test]
    fn delta_chunk_pagination_graves_and_mark_synced_clear_undo() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(7);

        let mut local = Collection::open_in_memory(&clock)?;
        let mut remote = Collection::open_in_memory(&clock)?;

        let deck = local.create_deck("SyncDeck", &clock)?;
        let nt = local.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;

        let mut card_ids = Vec::new();
        for i in 0..4 {
            clock.advance_ms(100);
            let fields = vec![format!("word_{i}"), format!("meaning_{i}")];
            let (_, cards) = local.add_note(
                &NewNote {
                    deck_id: deck.id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &["sync".to_string()],
                    allow_duplicate: false,
                },
                &clock,
                &mut rng,
            )?;
            card_ids.push(cards[0].id);
        }

        clock.advance_ms(500);
        local.commit_review(
            ReviewCommit {
                card_id: card_ids[0],
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                revlog_ivl: RevlogInterval::Days(1),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                time_ms: 800,
                next_card_type: 2,
                next_queue: 2,
                next_due: 5,
                next_ivl: 1,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )?;
        assert_eq!(local.sidecar().undo_checkpoint_count()?, 1);

        let changes = extract_changes_since_usn(&local, 0)?;
        apply_changes(&mut remote, &changes)?;

        let mut cursor = ChunkCursor::default();
        let mut chunk_count = 0usize;
        loop {
            let chunk = extract_chunk(&local, 0, &mut cursor, 600)?;
            chunk_count += 1;
            apply_chunk(&mut remote, &chunk)?;
            if chunk.done {
                break;
            }
        }
        assert!(chunk_count > 1, "expected multi-chunk pagination");

        let local_counts = compute_sanity_counts(&local, &clock)?;
        let remote_counts = compute_sanity_counts(&remote, &clock)?;
        assert!(local_counts.matches_remote(&remote_counts));

        // Mark synced must advance USN and clear local undo checkpoints
        mark_synced(&mut local, 5, clock.now_epoch_ms())?;
        mark_synced(&mut remote, 5, clock.now_epoch_ms())?;
        assert_eq!(local.sidecar().undo_checkpoint_count()?, 0);

        // Delete a note on local and sync graves to remote
        let note_id = local
            .get_card(card_ids[1])?
            .ok_or_else(|| MataError::NotFound("card".to_string()))?
            .note_id;
        local.delete_notes(&[note_id], &clock)?;
        let graves = extract_graves_since_usn(&local, 5)?;
        assert_eq!(graves.notes, vec![note_id]);
        apply_graves(&mut remote, &graves)?;
        mark_synced(&mut local, 6, clock.now_epoch_ms())?;
        mark_synced(&mut remote, 6, clock.now_epoch_ms())?;

        assert!(
            compute_sanity_counts(&local, &clock)?
                .matches_remote(&compute_sanity_counts(&remote, &clock)?)
        );
        Ok(())
    }

    /// A sync session's copy answers like the collection it came from, search index
    /// included, and nothing written to it reaches the source before commit.
    #[test]
    fn clone_in_memory_copies_both_layers_and_stays_detached() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(13);
        let mut src = Collection::open_in_memory(&clock)?;
        let deck = src.create_deck("Clone", &clock)?;
        let nt = src.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let mut add = |col: &mut Collection, clock: &mut DeterministicClock, front: &str| {
            clock.advance_ms(100);
            let fields = vec![front.to_string(), "back".to_string()];
            col.add_note(
                &NewNote {
                    deck_id: deck.id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: false,
                },
                clock,
                &mut rng,
            )
            .map(|(note, _)| note.id)
        };
        let kept = add(&mut src, &mut clock, "neko")?;

        let mut copy = clone_in_memory(&src, &clock)?;
        assert_eq!(copy.find_notes("neko", &clock)?, vec![kept]);
        assert!(
            compute_sanity_counts(&copy, &clock)?
                .matches_remote(&compute_sanity_counts(&src, &clock)?)
        );

        let added = add(&mut copy, &mut clock, "inu")?;
        assert_ne!(added, kept);
        assert_eq!(copy.find_notes("inu", &clock)?, vec![added]);
        assert!(src.find_notes("inu", &clock)?.is_empty());
        assert_eq!(src.find_notes("", &clock)?, vec![kept]);
        Ok(())
    }

    #[test]
    fn sqlite_bytes_export_and_replace_validates_schema() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(11);
        let mut src = Collection::open_in_memory(&clock)?;
        let nt = src.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let fields = vec!["空".to_string(), "sky".to_string()];
        let (note, _) = src.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        let bytes = export_sqlite_bytes(&src)?;
        let mut dst = Collection::open_in_memory(&clock)?;
        replace_from_sqlite_bytes(&mut dst, &bytes)?;
        let reloaded = dst
            .get_note(note.id)?
            .ok_or_else(|| MataError::NotFound("note".to_string()))?;
        assert_eq!(reloaded.sort_field, "空");

        // Reject corrupt bytes without mutating dst
        assert!(matches!(
            replace_from_sqlite_bytes(&mut dst, b"not-sqlite"),
            Err(MataError::InvalidInput(_))
        ));
        assert!(dst.get_note(note.id)?.is_some());
        dst.sanity_check()?;
        Ok(())
    }

    #[test]
    fn replace_from_sqlite_bytes_rejects_orphan_card_atomically() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(17);

        let mut dst = Collection::open_in_memory(&clock)?;
        let nt = dst.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let (existing_note, existing_cards) = dst.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["keep".to_string(), "original".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        clock.advance_ms(1_000);
        dst.commit_review(
            ReviewCommit {
                card_id: existing_cards[0].id,
                now_epoch_ms: clock.now_epoch_ms(),
                ease: 3,
                kind: ReviewKind::Learning,
                revlog_ivl: RevlogInterval::Days(1),
                revlog_last_ivl: RevlogInterval::Seconds(0),
                time_ms: 500,
                next_card_type: 2,
                next_queue: 2,
                next_due: 5,
                next_ivl: 1,
                next_factor: 2500,
                next_reps: 1,
                next_lapses: 0,
                next_left: 0,
            },
            None,
        )?;

        // Build a Schema v18 DB that passes verify_schema_v18 but contains an orphan card.
        let bad_src = Collection::open_in_memory(&clock)?;
        bad_src.anki_connection().execute(
            "INSERT INTO cards
             (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
             VALUES (999999, 888888, 1, 0, 1700000000, -1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, '')",
            [],
        )?;
        let bad_bytes = export_sqlite_bytes(&bad_src)?;

        let err = replace_from_sqlite_bytes(&mut dst, &bad_bytes);
        assert!(
            matches!(err, Err(MataError::SchemaViolation(_))),
            "expected SchemaViolation for orphan card payload, got {err:?}"
        );

        // dst and its undo stack must remain completely untouched and valid.
        assert!(dst.get_note(existing_note.id)?.is_some());
        assert!(dst.get_card(999999)?.is_none());
        assert_eq!(dst.sidecar().undo_checkpoint_count()?, 1);
        dst.sanity_check()?;
        Ok(())
    }

    /// A directory of its own per test, so parallel tests never share files.
    fn scratch(name: &str) -> MataResult<std::path::PathBuf> {
        let dir = std::env::temp_dir().join(format!("mata-core-{name}-{}", std::process::id()));
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn basic_collection(clock: &DeterministicClock, front: &str) -> MataResult<(Collection, i64)> {
        let mut rng = DeterministicRng::from_seed(23);
        let mut col = Collection::open_in_memory(clock)?;
        let nt = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            clock,
        )?;
        let fields = vec![front.to_string(), "back".to_string()];
        let (note, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            },
            clock,
            &mut rng,
        )?;
        Ok((col, note.id))
    }

    fn sort_field(col: &Collection, note_id: i64) -> MataResult<String> {
        Ok(col
            .get_note(note_id)?
            .ok_or_else(|| MataError::NotFound("note".to_string()))?
            .sort_field)
    }

    fn layer_marker(col: &Collection) -> MataResult<Option<i64>> {
        Ok(col
            .anki_connection()
            .query_row(
                "SELECT lusn FROM mata.layer_servers WHERE server = 'marker'",
                [],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn set_layer_marker(col: &Collection, lusn: i64) -> MataResult<()> {
        col.anki_connection().execute(
            "INSERT OR REPLACE INTO mata.layer_servers (server, lusn, table_index, row) VALUES ('marker', ?1, 0, 0)",
            [lusn],
        )?;
        Ok(())
    }

    #[test]
    fn sqlite_file_export_and_replace_round_trip_without_loading_bytes() -> MataResult<()> {
        let dir = scratch("file-round-trip")?;
        let clock = DeterministicClock::new(1_700_000_000_000);
        let (src, note) = basic_collection(&clock, "海")?;
        let path = dir.join("export.anki2");
        export_sqlite_file(&src, &path)?;

        let (mut dst, _) = basic_collection(&clock, "other")?;
        replace_from_sqlite_file(&mut dst, &path)?;
        assert_eq!(sort_field(&dst, note)?, "海");
        dst.sanity_check()?;
        // Same rows as the in-memory export, which the sync path used before.
        let mut via_bytes = Collection::open_in_memory(&clock)?;
        replace_from_sqlite_bytes(&mut via_bytes, &export_sqlite_bytes(&src)?)?;
        assert!(
            compute_sanity_counts(&dst, &clock)?
                .matches_remote(&compute_sanity_counts(&via_bytes, &clock)?)
        );
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn sqlite_file_replace_accepts_wal_uploads_and_rejects_garbage_untouched() -> MataResult<()> {
        let dir = scratch("file-wal-garbage")?;
        let clock = DeterministicClock::new(1_700_000_000_000);
        let (src, note) = basic_collection(&clock, "wal")?;
        let path = dir.join("wal.anki2");
        export_sqlite_file(&src, &path)?;
        {
            // Upstream clients upload WAL-mode files, checkpointed with no -wal beside them.
            let conn = Connection::open(&path)?;
            let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
            assert_eq!(mode, "wal");
        }
        assert_eq!(std::fs::read(&path)?.get(18..20), Some(&[2u8, 2][..]));
        let (mut dst, _) = basic_collection(&clock, "kept")?;
        replace_from_sqlite_file(&mut dst, &path)?;
        assert_eq!(sort_field(&dst, note)?, "wal");
        dst.sanity_check()?;

        for (name, bytes) in [("garbage", &b"not-sqlite"[..]), ("empty", &b""[..])] {
            let (mut dst, kept) = basic_collection(&clock, "kept")?;
            let bad = dir.join(name);
            std::fs::write(&bad, bytes)?;
            assert!(matches!(
                replace_from_sqlite_file(&mut dst, &bad),
                Err(MataError::InvalidInput(_))
            ));
            assert_eq!(sort_field(&dst, kept)?, "kept");
        }
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn file_snapshots_restore_the_layer_and_the_anki_database_together() -> MataResult<()> {
        let dir = scratch("file-snapshot")?;
        let clock = DeterministicClock::new(1_700_000_000_000);
        let (mut col, note) = basic_collection(&clock, "then")?;
        set_layer_marker(&col, 1)?;
        let (anki, layer) = (dir.join("snap.anki2"), dir.join("snap.mata"));
        export_sqlite_file(&col, &anki)?;
        export_layer_file(&col, &layer)?;

        col.anki_connection()
            .execute("UPDATE notes SET sfld = 'now' WHERE id = ?1", [note])?;
        set_layer_marker(&col, 2)?;
        restore_from_files(&mut col, &anki, &layer)?;
        assert_eq!(sort_field(&col, note)?, "then");
        assert_eq!(layer_marker(&col)?, Some(1));

        // A corrupt Anki half is refused before the layer is touched.
        set_layer_marker(&col, 3)?;
        let bad = dir.join("bad.anki2");
        std::fs::write(&bad, b"not-sqlite")?;
        assert!(restore_from_files(&mut col, &bad, &layer).is_err());
        assert_eq!(layer_marker(&col)?, Some(3));
        col.sanity_check()?;
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }
    #[test]
    fn prepare_full_upload_advances_scm_and_mod() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let (mut col, _) = basic_collection(&clock, "word")?;
        let markers = |c: &Collection| -> MataResult<(i64, i64, i64, i64)> {
            Ok(c.anki_connection().query_row(
                "SELECT scm, mod, ls, usn FROM col WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        };
        let (before_scm, _, _, before_usn) = markers(&col)?;

        prepare_full_upload(&mut col, before_scm + 5_000)?;
        let (after_scm, after_mod, after_ls, after_usn) = markers(&col)?;
        assert_eq!(after_scm, before_scm + 5_000);
        assert_eq!(after_mod, before_scm + 5_000);
        assert_eq!(after_ls, before_scm + 5_000);
        assert_eq!(after_usn, before_usn + 1);

        // Even when the caller's clock has not advanced, scm still moves forward so
        // peers from before the upload are forced onto a full sync.
        prepare_full_upload(&mut col, after_scm)?;
        let (again_scm, again_mod, again_ls, again_usn) = markers(&col)?;
        assert_eq!(again_scm, after_scm + 1);
        assert_eq!(again_mod, after_mod + 1);
        assert_eq!(again_ls, after_mod + 1);
        assert_eq!(again_usn, after_usn + 1);
        Ok(())
    }

    #[test]
    fn replace_from_sqlite_bytes_rejects_corrupt_index_page() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let (src, _) = basic_collection(&clock, "source")?;
        let mut bytes = export_sqlite_bytes(&src)?;
        // Corrupt the final page (an index/leaf page outside sqlite_master) so header
        // and schema checks alone would miss it without PRAGMA integrity_check.
        let page_size: i64 = src
            .anki_connection()
            .query_row("PRAGMA page_size", [], |r| r.get(0))?;
        let page_size = usize::try_from(page_size)
            .map_err(|e| MataError::InvalidInput(format!("page_size: {e}")))?;
        assert!(bytes.len() >= page_size * 2);
        let last_page = bytes.len() - page_size;
        for b in &mut bytes[last_page..] {
            *b ^= 0xff;
        }
        let (mut dst, kept) = basic_collection(&clock, "kept")?;
        assert!(replace_from_sqlite_bytes(&mut dst, &bytes).is_err());
        assert_eq!(sort_field(&dst, kept)?, "kept");
        dst.sanity_check()?;
        Ok(())
    }

    #[test]
    fn peer_changes_converge_on_concurrent_deck_name_collision() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = Collection::open_in_memory(&clock)?;
        let mut client = Collection::open_in_memory(&clock)?;
        replace_from_sqlite_bytes(&mut client, &export_sqlite_bytes(&server)?)?;

        // Server received device A's "Mata" deck at usn 5.
        let deck_a = server.create_deck("Mata", &clock)?;
        mark_synced_as_server(&mut server, 5, clock.now_epoch_ms())?;

        // Client concurrently created its own "Mata" deck locally (usn -1) with a new id.
        clock.advance_ms(2_000);
        let deck_b = client.create_deck("Mata", &clock)?;
        assert_ne!(deck_a.id, deck_b.id);

        let outgoing = extract_changes_since_usn(&client, -2)?;
        let server_reply = extract_changes_since_usn(&server, 0)?;
        apply_changes_from_peer(&mut server, &outgoing, LocalPending::AfterUsn(0))?;
        apply_changes_from_peer(&mut client, &server_reply, LocalPending::Unsynced)?;

        let name = |col: &Collection, id: i64| -> MataResult<String> {
            Ok(col.anki_connection().query_row(
                "SELECT name FROM decks WHERE id = ?1",
                [id],
                |r| r.get(0),
            )?)
        };
        assert_eq!(name(&server, deck_a.id)?, "Mata");
        assert_eq!(name(&server, deck_b.id)?, "Mata+");
        assert_eq!(name(&client, deck_a.id)?, "Mata");
        assert_eq!(name(&client, deck_b.id)?, "Mata+");
        Ok(())
    }

    #[test]
    fn peer_changes_converge_on_same_second_notetype_tie() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut server = Collection::open_in_memory(&clock)?;
        let nt = server.create_notetype(
            "Cloze",
            &["Text".to_string(), "Extra".to_string()],
            &[TemplateSpec {
                name: "Cloze".to_string(),
                qfmt: "{{cloze:Text}}".to_string(),
                afmt: "{{cloze:Text}}<br>{{Extra}}".to_string(),
            }],
            &clock,
        )?;
        mark_synced_as_server(&mut server, 1, clock.now_epoch_ms())?;
        let mut client = Collection::open_in_memory(&clock)?;
        replace_from_sqlite_bytes(&mut client, &export_sqlite_bytes(&server)?)?;

        // Both server (from another device) and client rename field 0 in the same second.
        clock.advance_ms(5_000);
        let field_id =
            nt.field_ids[0].ok_or_else(|| MataError::NotFound("field id".to_string()))?;
        server.rename_field(nt.id, field_id, "ServerName", &clock)?;
        mark_synced_as_server(&mut server, 2, clock.now_epoch_ms())?;
        client.rename_field(nt.id, field_id, "ClientName", &clock)?;

        let outgoing = extract_changes_since_usn(&client, -2)?;
        let server_reply = extract_changes_since_usn(&server, 1)?;
        apply_changes_from_peer(&mut server, &outgoing, LocalPending::AfterUsn(1))?;
        apply_changes_from_peer(&mut client, &server_reply, LocalPending::Unsynced)?;

        let field0 = |col: &Collection| -> MataResult<String> {
            Ok(col.anki_connection().query_row(
                "SELECT name FROM fields WHERE ntid = ?1 AND ord = 0",
                [nt.id],
                |r| r.get(0),
            )?)
        };
        assert_eq!(field0(&server)?, "ServerName");
        assert_eq!(field0(&client)?, "ServerName");
        Ok(())
    }
}
