use std::path::Path;

use rusqlite::Connection;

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
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RwkvStateRecord {
    pub scope_kind: i64,
    pub scope_id: i64,
    pub model_hash: String,
    pub last_revlog_id: i64,
    pub state_blob: Vec<u8>,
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

    pub fn put_rwkv_state(&self, record: &RwkvStateRecord) -> MataResult<()> {
        if record.state_blob.len() > RWKV_STATE_BYTES_MAX {
            return Err(MataError::BoundExceeded {
                name: "rwkv_state_bytes",
                limit: RWKV_STATE_BYTES_MAX,
            });
        }
        assert!(record.last_revlog_id >= 0, "last_revlog_id must be non-negative");

        self.conn.execute(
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
}
