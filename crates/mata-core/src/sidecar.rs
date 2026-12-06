use std::path::Path;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};
use crate::replay_check::ReplayCheckpoint;
use crate::study_days::{ServerSupport, StudyDay, StudyDayRecord, StudyDays, StudyDaysServer};

const STUDY_DAYS_SINCE_KEY: &str = "study_days.since";
const STUDY_DAYS_SERVER_KEY: &str = "study_days.server";

/// Upper bound on a single serialized RWKV recurrent state blob (1 MiB).
pub const RWKV_STATE_BYTES_MAX: usize = 1024 * 1024;

const SIDECAR_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS mata_meta (
    key             TEXT NOT NULL PRIMARY KEY,
    val             TEXT NOT NULL
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS rwkv_states (
    scope_kind      INTEGER NOT NULL,
    scope_id        INTEGER NOT NULL,
    model_hash      TEXT NOT NULL,
    last_revlog_id  INTEGER NOT NULL,
    state_blob      BLOB NOT NULL,
    PRIMARY KEY (scope_kind, scope_id)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS undo_checkpoints (
    checkpoint_id   INTEGER PRIMARY KEY AUTOINCREMENT,
    revlog_id       INTEGER NOT NULL,
    card_id         INTEGER NOT NULL,
    snapshot_json   TEXT NOT NULL
) STRICT;

-- Notetypes the user wants shown with their own HTML instead of Mata's native view.
CREATE TABLE IF NOT EXISTS html_notetypes (
    notetype_id     INTEGER NOT NULL PRIMARY KEY
) STRICT;

-- Decks left out of the collection-wide daily study. Mata-only: Anki has no root session,
-- so official clients keep studying these decks as usual.
CREATE TABLE IF NOT EXISTS paused_decks (
    deck_id         INTEGER NOT NULL PRIMARY KEY
) STRICT;

-- Parsed vocab notes (crate::vocab), valid while parser_version and fields_hash match the
-- note as it is now.
CREATE TABLE IF NOT EXISTS vocab_models (
    note_id         INTEGER NOT NULL PRIMARY KEY,
    notetype_id     INTEGER NOT NULL,
    parser_version  INTEGER NOT NULL,
    fields_hash     BLOB NOT NULL,
    model_json      TEXT NOT NULL
) STRICT;

-- Per study day, the fewest reviews and learning cards any device saw left in the
-- collection study (crate::study_days). Account-level rather than collection-level: kept
-- across full uploads and downloads, since the review history they describe survives them.
-- The first tracked day lives in mata_meta under study_days.since.
CREATE TABLE IF NOT EXISTS study_days (
    day             INTEGER NOT NULL PRIMARY KEY,
    cards_left      INTEGER NOT NULL CHECK (cards_left >= 0),
    observed_at_ms  INTEGER NOT NULL CHECK (observed_at_ms >= 0)
) WITHOUT ROWID, STRICT;

-- Study counts recorded right after each answer (crate::replay_check). A device keeps them
-- until a sync hands them to its Mata server; the server keeps them until it has replayed
-- their answers.
CREATE TABLE IF NOT EXISTS replay_checkpoints (
    revlog_id       INTEGER NOT NULL PRIMARY KEY,
    checkpoint_json TEXT NOT NULL
) STRICT;

-- Superseded by html_notetypes; held per-template layouts from an earlier build.
DROP TABLE IF EXISTS template_renderings;
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RwkvStateRecord {
    pub scope_kind: i64,
    pub scope_id: i64,
    pub model_hash: String,
    pub last_revlog_id: i64,
    pub state_blob: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoCheckpoint {
    pub checkpoint_id: i64,
    pub revlog_id: i64,
    pub card_id: i64,
    pub snapshot_json: String,
}

/// A stored parse of one note; see [`crate::Collection::vocab_model`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VocabModelRecord {
    pub note_id: i64,
    pub notetype_id: i64,
    pub parser_version: u32,
    pub fields_hash: [u8; 32],
    pub model_json: String,
}

/// Separate local SQLite sidecar (`mata_state.db`) holding RWKV recurrent states
/// and local undo checkpoints so Anki's Schema v18 DB remains bit-compatible.
pub struct SidecarStore {
    conn: Connection,
}

impl SidecarStore {
    pub fn open_in_memory() -> MataResult<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SIDECAR_DDL)?;
        Ok(Self { conn })
    }

    pub fn open_file(path: &Path) -> MataResult<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SIDECAR_DDL)?;
        Ok(Self { conn })
    }

    pub fn put_meta(&self, key: &str, val: &str) -> MataResult<()> {
        if key.trim().is_empty() {
            return Err(MataError::InvalidInput(
                "sidecar metadata key cannot be empty".to_string(),
            ));
        }
        self.conn.execute(
            "INSERT INTO mata_meta (key, val) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET val = excluded.val",
            (key, val),
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> MataResult<Option<String>> {
        self.conn
            .query_row("SELECT val FROM mata_meta WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()
            .map_err(MataError::Storage)
    }

    pub fn put_rwkv_state(&self, record: &RwkvStateRecord) -> MataResult<()> {
        put_rwkv_state_on(&self.conn, record)
    }

    /// Writes many records in one transaction. A cache rebuild rewrites every card, note,
    /// deck and preset record (thousands); committing each separately costs one fsync per
    /// record, which dominated cold rebuilds on device.
    pub fn rwkv_state_batch(&self) -> MataResult<RwkvStateBatch<'_>> {
        Ok(RwkvStateBatch {
            tx: self.conn.unchecked_transaction()?,
        })
    }

    pub fn get_rwkv_state(
        &self,
        scope_kind: i64,
        scope_id: i64,
    ) -> MataResult<Option<RwkvStateRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT scope_kind, scope_id, model_hash, last_revlog_id, state_blob
             FROM rwkv_states
             WHERE scope_kind = ?1 AND scope_id = ?2",
        )?;
        let mut rows = stmt.query((scope_kind, scope_id))?;
        match rows.next()? {
            Some(row) => Ok(Some(RwkvStateRecord {
                scope_kind: row.get(0)?,
                scope_id: row.get(1)?,
                model_hash: row.get(2)?,
                last_revlog_id: row.get(3)?,
                state_blob: row.get(4)?,
            })),
            None => Ok(None),
        }
    }

    pub fn delete_rwkv_state(&self, scope_kind: i64, scope_id: i64) -> MataResult<bool> {
        let deleted = self.conn.execute(
            "DELETE FROM rwkv_states WHERE scope_kind = ?1 AND scope_id = ?2",
            (scope_kind, scope_id),
        )?;
        Ok(deleted > 0)
    }

    pub fn push_undo_checkpoint(
        &self,
        revlog_id: i64,
        card_id: i64,
        snapshot_json: &str,
    ) -> MataResult<i64> {
        self.conn.execute(
            "INSERT INTO undo_checkpoints (revlog_id, card_id, snapshot_json)
             VALUES (?1, ?2, ?3)",
            (revlog_id, card_id, snapshot_json),
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn peek_undo_checkpoint(&self) -> MataResult<Option<UndoCheckpoint>> {
        self.conn
            .query_row(
                "SELECT checkpoint_id, revlog_id, card_id, snapshot_json
                 FROM undo_checkpoints
                 ORDER BY checkpoint_id DESC
                 LIMIT 1",
                [],
                |row| {
                    Ok(UndoCheckpoint {
                        checkpoint_id: row.get(0)?,
                        revlog_id: row.get(1)?,
                        card_id: row.get(2)?,
                        snapshot_json: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(MataError::Storage)
    }

    pub fn pop_undo_checkpoint(&self) -> MataResult<Option<UndoCheckpoint>> {
        let tx = self.conn.unchecked_transaction()?;
        let top = tx
            .query_row(
                "SELECT checkpoint_id, revlog_id, card_id, snapshot_json
                 FROM undo_checkpoints
                 ORDER BY checkpoint_id DESC
                 LIMIT 1",
                [],
                |row| {
                    Ok(UndoCheckpoint {
                        checkpoint_id: row.get(0)?,
                        revlog_id: row.get(1)?,
                        card_id: row.get(2)?,
                        snapshot_json: row.get(3)?,
                    })
                },
            )
            .optional()?;
        if let Some(ref cp) = top {
            tx.execute(
                "DELETE FROM undo_checkpoints WHERE checkpoint_id = ?1",
                [cp.checkpoint_id],
            )?;
        }
        tx.commit()?;
        Ok(top)
    }

    /// Marks (`true`) or unmarks a notetype as shown with its own HTML. Local to this device:
    /// Anki sync never sees it.
    pub fn set_notetype_html(&self, notetype_id: i64, html: bool) -> MataResult<()> {
        if html {
            self.conn.execute(
                "INSERT INTO html_notetypes (notetype_id) VALUES (?1) ON CONFLICT DO NOTHING",
                [notetype_id],
            )?;
        } else {
            self.conn.execute(
                "DELETE FROM html_notetypes WHERE notetype_id = ?1",
                [notetype_id],
            )?;
        }
        Ok(())
    }

    /// Pauses (`true`) or resumes a deck in the collection-wide daily study. Local to this
    /// device: Anki sync never sees it.
    pub fn set_deck_paused(&self, deck_id: i64, paused: bool) -> MataResult<()> {
        if paused {
            self.conn.execute(
                "INSERT INTO paused_decks (deck_id) VALUES (?1) ON CONFLICT DO NOTHING",
                [deck_id],
            )?;
        } else {
            self.conn
                .execute("DELETE FROM paused_decks WHERE deck_id = ?1", [deck_id])?;
        }
        Ok(())
    }

    /// Paused decks, ascending.
    pub fn paused_decks(&self) -> MataResult<Vec<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT deck_id FROM paused_decks ORDER BY deck_id")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Notetypes shown with their own HTML, ascending.
    pub fn html_notetypes(&self) -> MataResult<Vec<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT notetype_id FROM html_notetypes ORDER BY notetype_id")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Folds `update` into the stored study days: the earlier start, and per day the
    /// record that ranks first. Returns whether anything changed. All or nothing.
    pub fn merge_study_days(&self, update: &StudyDays) -> MataResult<bool> {
        update.validate()?;
        let tx = self.conn.unchecked_transaction()?;
        let since = tx
            .query_row(
                "SELECT val FROM mata_meta WHERE key = ?1",
                [STUDY_DAYS_SINCE_KEY],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|val| parse_study_day(&val))
            .transpose()?;
        let mut changed = false;
        if since.is_none_or(|since| update.since < since) {
            tx.execute(
                "INSERT INTO mata_meta (key, val) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET val = excluded.val",
                (STUDY_DAYS_SINCE_KEY, update.since.0.to_string()),
            )?;
            changed = true;
        }
        {
            // Must match StudyDayRecord::rank, which the merge invariant is stated in.
            let mut upsert = tx.prepare(
                "INSERT INTO study_days (day, cards_left, observed_at_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(day) DO UPDATE SET cards_left = excluded.cards_left,
                     observed_at_ms = excluded.observed_at_ms
                 WHERE (excluded.cards_left, excluded.observed_at_ms)
                     < (study_days.cards_left, study_days.observed_at_ms)",
            )?;
            for record in &update.records {
                changed |=
                    upsert.execute((record.day.0, record.cards_left, record.observed_at_ms))? > 0;
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// The server this device's study days belong to; `None` before any sync reached one
    /// or after [`Self::forget_study_days`].
    pub fn study_days_server(&self) -> MataResult<Option<StudyDaysServer>> {
        self.get_meta(STUDY_DAYS_SERVER_KEY)?
            .map(|raw| serde_json::from_str(&raw).map_err(MataError::from))
            .transpose()
    }

    /// Whether this device records study days: only while its server keeps them.
    pub fn records_study_days(&self) -> MataResult<bool> {
        Ok(self
            .study_days_server()?
            .is_some_and(|server| server.support == ServerSupport::Supported))
    }

    /// Records what the sync server's last answer showed. Days held for another server,
    /// or for one that turned out not to keep them, are dropped: they would otherwise be
    /// shown, and later sent, as this account's.
    pub fn set_study_days_server(&self, server: &StudyDaysServer) -> MataResult<()> {
        let keeps_days = server.support == ServerSupport::Supported
            && self.study_days_server()?.is_some_and(|held| {
                held.endpoint == server.endpoint && held.support == ServerSupport::Supported
            });
        let tx = self.conn.unchecked_transaction()?;
        if !keeps_days {
            clear_study_days_on(&tx)?;
            tx.execute("DELETE FROM replay_checkpoints", [])?;
        }
        tx.execute(
            "INSERT INTO mata_meta (key, val) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET val = excluded.val",
            (STUDY_DAYS_SERVER_KEY, serde_json::to_string(server)?),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Logging out: the days and the server they belong to go, so the next account starts
    /// from nothing.
    pub fn forget_study_days(&self) -> MataResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        clear_study_days_on(&tx)?;
        tx.execute("DELETE FROM replay_checkpoints", [])?;
        tx.execute(
            "DELETE FROM mata_meta WHERE key = ?1",
            [STUDY_DAYS_SERVER_KEY],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Keeps `checkpoints`, replacing any held for the same answers. All or nothing.
    pub fn put_replay_checkpoints(&self, checkpoints: &[ReplayCheckpoint]) -> MataResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        {
            let mut put = tx.prepare(
                "INSERT INTO replay_checkpoints (revlog_id, checkpoint_json) VALUES (?1, ?2)
                 ON CONFLICT(revlog_id) DO UPDATE SET checkpoint_json = excluded.checkpoint_json",
            )?;
            for checkpoint in checkpoints {
                checkpoint.validate()?;
                put.execute((checkpoint.revlog_id, serde_json::to_string(checkpoint)?))?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Every checkpoint held, oldest answer first.
    pub fn replay_checkpoints(&self) -> MataResult<Vec<ReplayCheckpoint>> {
        let mut stmt = self
            .conn
            .prepare("SELECT checkpoint_json FROM replay_checkpoints ORDER BY revlog_id")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    /// Drops the checkpoints of these answers; returns how many were held.
    pub fn delete_replay_checkpoints(&self, revlog_ids: &[i64]) -> MataResult<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let mut deleted = 0;
        {
            let mut delete = tx.prepare("DELETE FROM replay_checkpoints WHERE revlog_id = ?1")?;
            for id in revlog_ids {
                deleted += delete.execute([id])?;
            }
        }
        tx.commit()?;
        Ok(deleted)
    }

    /// `None` until some device has tracked a day.
    pub fn study_days(&self) -> MataResult<Option<StudyDays>> {
        let Some(since) = self.get_meta(STUDY_DAYS_SINCE_KEY)? else {
            return Ok(None);
        };
        let mut stmt = self
            .conn
            .prepare("SELECT day, cards_left, observed_at_ms FROM study_days ORDER BY day")?;
        let rows = stmt.query_map([], |row| {
            Ok(StudyDayRecord {
                day: StudyDay(row.get(0)?),
                cards_left: row.get(1)?,
                observed_at_ms: row.get(2)?,
            })
        })?;
        let mut records = Vec::new();
        for row in rows {
            records.push(row?);
        }
        let days = StudyDays {
            since: parse_study_day(&since)?,
            records,
        };
        days.validate()?;
        Ok(Some(days))
    }

    pub fn put_vocab_model(&self, record: &VocabModelRecord) -> MataResult<()> {
        self.conn.execute(
            "INSERT INTO vocab_models (note_id, notetype_id, parser_version, fields_hash, model_json)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(note_id) DO UPDATE SET notetype_id = excluded.notetype_id,
                 parser_version = excluded.parser_version, fields_hash = excluded.fields_hash,
                 model_json = excluded.model_json",
            (
                record.note_id,
                record.notetype_id,
                record.parser_version,
                record.fields_hash.as_slice(),
                &record.model_json,
            ),
        )?;
        Ok(())
    }

    pub fn get_vocab_model(&self, note_id: i64) -> MataResult<Option<VocabModelRecord>> {
        let row = self
            .conn
            .query_row(
                "SELECT notetype_id, parser_version, fields_hash, model_json FROM vocab_models WHERE note_id = ?1",
                [note_id],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, u32>(1)?, row.get::<_, Vec<u8>>(2)?, row.get::<_, String>(3)?)),
            )
            .optional()?;
        let Some((notetype_id, parser_version, hash, model_json)) = row else {
            return Ok(None);
        };
        let fields_hash = <[u8; 32]>::try_from(hash.as_slice()).map_err(|_| {
            MataError::InvalidInput(format!(
                "vocab model of note {note_id} has a {}-byte hash",
                hash.len()
            ))
        })?;
        Ok(Some(VocabModelRecord {
            note_id,
            notetype_id,
            parser_version,
            fields_hash,
            model_json,
        }))
    }

    /// Note ids with a stored model, ascending.
    pub fn vocab_model_note_ids(&self) -> MataResult<Vec<i64>> {
        let mut stmt = self
            .conn
            .prepare("SELECT note_id FROM vocab_models ORDER BY note_id")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn delete_vocab_model(&self, note_id: i64) -> MataResult<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM vocab_models WHERE note_id = ?1", [note_id])?
            > 0)
    }

    pub fn clear_undo_checkpoints(&self) -> MataResult<usize> {
        let deleted = self.conn.execute("DELETE FROM undo_checkpoints", [])?;
        Ok(deleted)
    }

    pub fn delete_undo_checkpoints_for_cards(&self, card_ids: &[i64]) -> MataResult<usize> {
        if card_ids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut deleted = 0usize;
        for &card_id in card_ids {
            deleted += tx.execute("DELETE FROM undo_checkpoints WHERE card_id = ?1", [card_id])?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn undo_checkpoint_count(&self) -> MataResult<usize> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM undo_checkpoints", [], |row| {
                    row.get(0)
                })?;
        Ok(count.max(0) as usize)
    }

    pub fn apply_review_checkpoint(
        &self,
        revlog_id: i64,
        card_id: i64,
        snapshot_json: &str,
        rwkv_state: Option<&RwkvStateRecord>,
    ) -> MataResult<i64> {
        if let Some(state) = rwkv_state {
            if state.state_blob.len() > RWKV_STATE_BYTES_MAX {
                return Err(MataError::BoundExceeded {
                    name: "rwkv_state_bytes",
                    limit: RWKV_STATE_BYTES_MAX,
                });
            }
            if state.last_revlog_id < 0 {
                return Err(MataError::InvalidInput(
                    "rwkv_state.last_revlog_id must be non-negative".to_string(),
                ));
            }
        }

        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO undo_checkpoints (revlog_id, card_id, snapshot_json)
             VALUES (?1, ?2, ?3)",
            (revlog_id, card_id, snapshot_json),
        )?;
        let checkpoint_id = tx.last_insert_rowid();

        if let Some(state) = rwkv_state {
            tx.execute(
                "INSERT INTO rwkv_states (scope_kind, scope_id, model_hash, last_revlog_id, state_blob)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(scope_kind, scope_id) DO UPDATE SET
                     model_hash = excluded.model_hash,
                     last_revlog_id = excluded.last_revlog_id,
                     state_blob = excluded.state_blob",
                (
                    state.scope_kind,
                    state.scope_id,
                    &state.model_hash,
                    state.last_revlog_id,
                    &state.state_blob,
                ),
            )?;
        }
        tx.commit()?;
        Ok(checkpoint_id)
    }

    pub fn restore_rwkv_checkpoint(
        &self,
        checkpoint_id: i64,
        rwkv_target: Option<(i64, i64)>,
        previous_state: Option<&RwkvStateRecord>,
    ) -> MataResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM undo_checkpoints WHERE checkpoint_id = ?1",
            [checkpoint_id],
        )?;
        if let Some((scope_kind, scope_id)) = rwkv_target {
            match previous_state {
                Some(prev) => {
                    tx.execute(
                        "INSERT INTO rwkv_states (scope_kind, scope_id, model_hash, last_revlog_id, state_blob)
                         VALUES (?1, ?2, ?3, ?4, ?5)
                         ON CONFLICT(scope_kind, scope_id) DO UPDATE SET
                             model_hash = excluded.model_hash,
                             last_revlog_id = excluded.last_revlog_id,
                             state_blob = excluded.state_blob",
                        (
                            prev.scope_kind,
                            prev.scope_id,
                            &prev.model_hash,
                            prev.last_revlog_id,
                            &prev.state_blob,
                        ),
                    )?;
                }
                None => {
                    tx.execute(
                        "DELETE FROM rwkv_states WHERE scope_kind = ?1 AND scope_id = ?2",
                        (scope_kind, scope_id),
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }
}

/// Pending RWKV state writes; nothing is visible until [`RwkvStateBatch::commit`], and
/// dropping the batch rolls it back.
pub struct RwkvStateBatch<'a> {
    tx: rusqlite::Transaction<'a>,
}

impl RwkvStateBatch<'_> {
    pub fn put(&self, record: &RwkvStateRecord) -> MataResult<()> {
        put_rwkv_state_on(&self.tx, record)
    }

    pub fn commit(self) -> MataResult<()> {
        self.tx.commit()?;
        Ok(())
    }
}

fn clear_study_days_on(conn: &Connection) -> MataResult<()> {
    conn.execute("DELETE FROM study_days", [])?;
    conn.execute(
        "DELETE FROM mata_meta WHERE key = ?1",
        [STUDY_DAYS_SINCE_KEY],
    )?;
    Ok(())
}

fn parse_study_day(val: &str) -> MataResult<StudyDay> {
    val.parse().map(StudyDay).map_err(|_| {
        MataError::InvalidInput(format!(
            "{STUDY_DAYS_SINCE_KEY} is not a day number: {val:?}"
        ))
    })
}

fn put_rwkv_state_on(conn: &Connection, record: &RwkvStateRecord) -> MataResult<()> {
    if record.state_blob.len() > RWKV_STATE_BYTES_MAX {
        return Err(MataError::BoundExceeded {
            name: "rwkv_state_bytes",
            limit: RWKV_STATE_BYTES_MAX,
        });
    }
    assert!(
        record.last_revlog_id >= 0,
        "last_revlog_id must be non-negative"
    );

    conn.execute(
        "INSERT INTO rwkv_states (scope_kind, scope_id, model_hash, last_revlog_id, state_blob)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(scope_kind, scope_id) DO UPDATE SET
             model_hash = excluded.model_hash,
             last_revlog_id = excluded.last_revlog_id,
             state_blob = excluded.state_blob",
        (
            record.scope_kind,
            record.scope_id,
            &record.model_hash,
            record.last_revlog_id,
            &record.state_blob,
        ),
    )?;
    Ok(())
}

#[cfg(test)]
mod batch_tests {
    use super::*;

    fn record(scope_id: i64) -> RwkvStateRecord {
        RwkvStateRecord {
            scope_kind: 1,
            scope_id,
            model_hash: "m".to_string(),
            last_revlog_id: 7,
            state_blob: vec![1, 2, 3],
        }
    }

    #[test]
    fn batch_writes_appear_only_on_commit() -> MataResult<()> {
        let sidecar = SidecarStore::open_in_memory()?;
        {
            let batch = sidecar.rwkv_state_batch()?;
            batch.put(&record(1))?;
            // Dropped without commit: rolled back.
        }
        assert_eq!(sidecar.get_rwkv_state(1, 1)?, None);
        let batch = sidecar.rwkv_state_batch()?;
        batch.put(&record(1))?;
        batch.put(&record(2))?;
        batch.commit()?;
        assert_eq!(sidecar.get_rwkv_state(1, 1)?, Some(record(1)));
        assert_eq!(sidecar.get_rwkv_state(1, 2)?, Some(record(2)));
        Ok(())
    }
}

#[cfg(test)]
mod html_notetype_tests {
    use super::*;

    #[test]
    fn marks_are_idempotent_and_listed_in_order() -> MataResult<()> {
        let store = SidecarStore::open_in_memory()?;
        store.set_notetype_html(2, true)?;
        store.set_notetype_html(1, true)?;
        store.set_notetype_html(2, true)?;
        assert_eq!(store.html_notetypes()?, vec![1, 2]);
        store.set_notetype_html(2, false)?;
        store.set_notetype_html(3, false)?;
        assert_eq!(store.html_notetypes()?, vec![1]);
        Ok(())
    }
}

#[cfg(test)]
mod replay_checkpoint_tests {
    use super::*;

    fn checkpoint(revlog_id: i64, new_count: u32) -> ReplayCheckpoint {
        ReplayCheckpoint {
            revlog_id,
            new_count,
            learn_count: 1,
            review_count: 9,
            borderline: 0,
            utc_offset_secs: 0,
            paused_decks: vec![],
            history_count: 3,
            history_hash: "aa".to_string(),
            inputs_hash: "bb".to_string(),
            model_hash: "cc".to_string(),
            backend: "cpu".to_string(),
        }
    }

    fn server(endpoint: &str) -> StudyDaysServer {
        StudyDaysServer {
            endpoint: endpoint.to_string(),
            support: ServerSupport::Supported,
            last_error: None,
        }
    }

    #[test]
    fn checkpoints_replace_delete_and_follow_the_server() -> MataResult<()> {
        let store = SidecarStore::open_in_memory()?;
        store.set_study_days_server(&server("https://a"))?;
        store.put_replay_checkpoints(&[checkpoint(2, 5), checkpoint(1, 4)])?;
        store.put_replay_checkpoints(&[checkpoint(2, 6)])?;
        assert_eq!(
            store.replay_checkpoints()?,
            vec![checkpoint(1, 4), checkpoint(2, 6)]
        );
        assert_eq!(store.delete_replay_checkpoints(&[2, 3])?, 1);
        assert_eq!(store.replay_checkpoints()?, vec![checkpoint(1, 4)]);

        store.set_study_days_server(&server("https://a"))?;
        assert_eq!(
            store.replay_checkpoints()?.len(),
            1,
            "same server keeps them"
        );
        store.set_study_days_server(&server("https://b"))?;
        assert!(
            store.replay_checkpoints()?.is_empty(),
            "another account's answers"
        );

        store.put_replay_checkpoints(&[checkpoint(4, 1)])?;
        store.forget_study_days()?;
        assert!(store.replay_checkpoints()?.is_empty());
        Ok(())
    }
}
