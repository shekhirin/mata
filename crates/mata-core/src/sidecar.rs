use std::path::Path;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{MataError, MataResult};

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

CREATE TABLE IF NOT EXISTS template_renderings (
    notetype_id     INTEGER NOT NULL,
    template_ord    INTEGER NOT NULL,
    rendering_json  TEXT NOT NULL,
    PRIMARY KEY (notetype_id, template_ord)
) WITHOUT ROWID, STRICT;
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

/// How the apps render one card template, as JSON the apps own (renderer choice and native
/// layout). Local to this device: Anki sync never sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateRenderingRecord {
    pub notetype_id: i64,
    pub template_ord: i64,
    pub rendering_json: String,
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

    pub fn get_rwkv_state(&self, scope_kind: i64, scope_id: i64) -> MataResult<Option<RwkvStateRecord>> {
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

    /// Rejects JSON that does not parse so a corrupt write fails here, not when the apps
    /// next read it.
    pub fn put_template_rendering(&self, record: &TemplateRenderingRecord) -> MataResult<()> {
        if record.template_ord < 0 {
            return Err(MataError::InvalidInput(format!(
                "template ordinal {} is negative",
                record.template_ord
            )));
        }
        serde_json::from_str::<serde_json::Value>(&record.rendering_json).map_err(|e| {
            MataError::InvalidInput(format!("template rendering is not JSON: {e}"))
        })?;
        self.conn.execute(
            "INSERT INTO template_renderings (notetype_id, template_ord, rendering_json)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(notetype_id, template_ord) DO UPDATE SET rendering_json = excluded.rendering_json",
            (record.notetype_id, record.template_ord, &record.rendering_json),
        )?;
        Ok(())
    }

    /// Whether a rendering was stored.
    pub fn delete_template_rendering(&self, notetype_id: i64, template_ord: i64) -> MataResult<bool> {
        let deleted = self.conn.execute(
            "DELETE FROM template_renderings WHERE notetype_id = ?1 AND template_ord = ?2",
            (notetype_id, template_ord),
        )?;
        Ok(deleted > 0)
    }

    /// Every stored rendering, ordered by notetype then template.
    pub fn template_renderings(&self) -> MataResult<Vec<TemplateRenderingRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT notetype_id, template_ord, rendering_json FROM template_renderings
             ORDER BY notetype_id, template_ord",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(TemplateRenderingRecord {
                notetype_id: row.get(0)?,
                template_ord: row.get(1)?,
                rendering_json: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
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
            deleted += tx.execute(
                "DELETE FROM undo_checkpoints WHERE card_id = ?1",
                [card_id],
            )?;
        }
        tx.commit()?;
        Ok(deleted)
    }

    pub fn undo_checkpoint_count(&self) -> MataResult<usize> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM undo_checkpoints", [], |row| row.get(0))?;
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

fn put_rwkv_state_on(conn: &Connection, record: &RwkvStateRecord) -> MataResult<()> {
    if record.state_blob.len() > RWKV_STATE_BYTES_MAX {
        return Err(MataError::BoundExceeded {
            name: "rwkv_state_bytes",
            limit: RWKV_STATE_BYTES_MAX,
        });
    }
    assert!(record.last_revlog_id >= 0, "last_revlog_id must be non-negative");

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
    ))?;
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
mod template_rendering_tests {
    use super::*;

    fn record(notetype_id: i64, template_ord: i64, json: &str) -> TemplateRenderingRecord {
        TemplateRenderingRecord {
            notetype_id,
            template_ord,
            rendering_json: json.to_string(),
        }
    }

    #[test]
    fn upserts_lists_in_key_order_and_deletes() -> MataResult<()> {
        let store = SidecarStore::open_in_memory()?;
        store.put_template_rendering(&record(2, 0, r#"{"a":1}"#))?;
        store.put_template_rendering(&record(1, 1, r#"{"b":2}"#))?;
        store.put_template_rendering(&record(2, 0, r#"{"a":3}"#))?;
        assert_eq!(
            store.template_renderings()?,
            vec![record(1, 1, r#"{"b":2}"#), record(2, 0, r#"{"a":3}"#)]
        );
        assert!(store.delete_template_rendering(2, 0)?);
        assert!(!store.delete_template_rendering(2, 0)?);
        assert_eq!(store.template_renderings()?, vec![record(1, 1, r#"{"b":2}"#)]);
        Ok(())
    }

    #[test]
    fn rejects_non_json_and_negative_ordinals() -> MataResult<()> {
        let store = SidecarStore::open_in_memory()?;
        assert!(matches!(
            store.put_template_rendering(&record(1, 0, "{")),
            Err(MataError::InvalidInput(_))
        ));
        assert!(matches!(
            store.put_template_rendering(&record(1, -1, "{}")),
            Err(MataError::InvalidInput(_))
        ));
        assert!(store.template_renderings()?.is_empty());
        Ok(())
    }
}
