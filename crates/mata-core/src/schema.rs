use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::error::{MataError, MataResult};
use crate::schema_proto::{
    default_deck_common_bytes, default_deck_config_bytes, default_deck_kind_bytes,
};

/// Official Anki SQLite schema version used by modern AnkiWeb & Sync v11.
pub const ANKI_SCHEMA_VERSION: i64 = 18;

/// Exact set of tables permitted inside an Anki Schema v18 SQLite database.
/// Mata-only state MUST live in `mata_state.db`, never in this database.
pub const ANKI_SCHEMA_V18_TABLES: &[&str] = &[
    "cards",
    "col",
    "config",
    "deck_config",
    "decks",
    "fields",
    "graves",
    "notes",
    "notetypes",
    "revlog",
    "tags",
    "templates",
];

/// Exact set of explicit non-autoindex indexes permitted in Anki Schema v18.
pub const ANKI_SCHEMA_V18_INDEXES: &[&str] = &[
    "ix_cards_nid",
    "ix_cards_sched",
    "ix_cards_usn",
    "ix_notes_csum",
    "ix_notes_usn",
    "ix_revlog_cid",
    "ix_revlog_usn",
];

fn expected_columns_for_table(table: &str) -> Option<&'static [&'static str]> {
    match table {
        "col" => Some(&[
            "id", "crt", "mod", "scm", "ver", "dty", "usn", "ls", "conf", "models", "decks",
            "dconf", "tags",
        ]),
        "notes" => Some(&[
            "id", "guid", "mid", "mod", "usn", "tags", "flds", "sfld", "csum", "flags", "data",
        ]),
        "cards" => Some(&[
            "id", "nid", "did", "ord", "mod", "usn", "type", "queue", "due", "ivl", "factor",
            "reps", "lapses", "left", "odue", "odid", "flags", "data",
        ]),
        "revlog" => Some(&[
            "id", "cid", "usn", "ease", "ivl", "lastIvl", "factor", "time", "type",
        ]),
        "graves" => Some(&["oid", "type", "usn"]),
        "config" => Some(&["key", "usn", "mtime_secs", "val"]),
        "deck_config" => Some(&["id", "name", "mtime_secs", "usn", "config"]),
        "decks" => Some(&["id", "name", "mtime_secs", "usn", "common", "kind"]),
        "notetypes" => Some(&["id", "name", "mtime_secs", "usn", "config"]),
        "fields" => Some(&["ntid", "ord", "name", "config"]),
        "templates" => Some(&["ntid", "ord", "name", "mtime_secs", "usn", "config"]),
        "tags" => Some(&["tag", "usn", "collapsed", "config"]),
        _ => None,
    }
}

const SCHEMA_V18_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS col (
    id              INTEGER PRIMARY KEY,
    crt             INTEGER NOT NULL,
    mod             INTEGER NOT NULL,
    scm             INTEGER NOT NULL,
    ver             INTEGER NOT NULL,
    dty             INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    ls              INTEGER NOT NULL,
    conf            TEXT NOT NULL,
    models          TEXT NOT NULL,
    decks           TEXT NOT NULL,
    dconf           TEXT NOT NULL,
    tags            TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS notes (
    id              INTEGER PRIMARY KEY,
    guid            TEXT NOT NULL,
    mid             INTEGER NOT NULL,
    mod             INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    tags            TEXT NOT NULL,
    flds            TEXT NOT NULL,
    sfld            TEXT NOT NULL,
    csum            INTEGER NOT NULL,
    flags           INTEGER NOT NULL,
    data            TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS cards (
    id              INTEGER PRIMARY KEY,
    nid             INTEGER NOT NULL,
    did             INTEGER NOT NULL,
    ord             INTEGER NOT NULL,
    mod             INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    type            INTEGER NOT NULL,
    queue           INTEGER NOT NULL,
    due             INTEGER NOT NULL,
    ivl             INTEGER NOT NULL,
    factor          INTEGER NOT NULL,
    reps            INTEGER NOT NULL,
    lapses          INTEGER NOT NULL,
    left            INTEGER NOT NULL,
    odue            INTEGER NOT NULL,
    odid            INTEGER NOT NULL,
    flags           INTEGER NOT NULL,
    data            TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS revlog (
    id              INTEGER PRIMARY KEY,
    cid             INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    ease            INTEGER NOT NULL,
    ivl             INTEGER NOT NULL,
    lastIvl         INTEGER NOT NULL,
    factor          INTEGER NOT NULL,
    time            INTEGER NOT NULL,
    type            INTEGER NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS graves (
    oid             INTEGER NOT NULL,
    type            INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    PRIMARY KEY (oid, type)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS config (
    key             TEXT NOT NULL PRIMARY KEY,
    usn             INTEGER NOT NULL,
    mtime_secs      INTEGER NOT NULL,
    val             BLOB NOT NULL
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS deck_config (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL,
    mtime_secs      INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    config          BLOB NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS decks (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL,
    mtime_secs      INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    common          BLOB NOT NULL,
    kind            BLOB NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS notetypes (
    id              INTEGER PRIMARY KEY,
    name            TEXT NOT NULL,
    mtime_secs      INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    config          BLOB NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS fields (
    ntid            INTEGER NOT NULL,
    ord             INTEGER NOT NULL,
    name            TEXT NOT NULL,
    config          BLOB NOT NULL,
    PRIMARY KEY (ntid, ord)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS templates (
    ntid            INTEGER NOT NULL,
    ord             INTEGER NOT NULL,
    name            TEXT NOT NULL,
    mtime_secs      INTEGER NOT NULL,
    usn             INTEGER NOT NULL,
    config          BLOB NOT NULL,
    PRIMARY KEY (ntid, ord)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS tags (
    tag             TEXT NOT NULL PRIMARY KEY,
    usn             INTEGER NOT NULL,
    collapsed       INTEGER NOT NULL,
    config          BLOB
) WITHOUT ROWID, STRICT;

CREATE INDEX IF NOT EXISTS ix_notes_usn ON notes (usn);
CREATE INDEX IF NOT EXISTS ix_cards_usn ON cards (usn);
CREATE INDEX IF NOT EXISTS ix_revlog_usn ON revlog (usn);
CREATE INDEX IF NOT EXISTS ix_cards_nid ON cards (nid);
CREATE INDEX IF NOT EXISTS ix_cards_sched ON cards (did, queue, due);
CREATE INDEX IF NOT EXISTS ix_revlog_cid ON revlog (cid);
CREATE INDEX IF NOT EXISTS ix_notes_csum ON notes (csum);
"#;

pub fn init_schema_v18(conn: &Connection, created_epoch_secs: i64, now_epoch_ms: i64) -> MataResult<()> {
    assert!(created_epoch_secs >= 0, "created_epoch_secs must be non-negative");
    assert!(now_epoch_ms >= 0, "now_epoch_ms must be non-negative");

    conn.execute_batch(SCHEMA_V18_DDL)?;

    let existing_col_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM col", [], |row| row.get(0))?;
    if existing_col_rows == 0 {
        conn.execute(
            "INSERT INTO col (id, crt, mod, scm, ver, dty, usn, ls, conf, models, decks, dconf, tags)
             VALUES (1, ?1, ?2, ?3, ?4, 0, 0, 0, '{}', '{}', '{}', '{}', '{}')",
            (created_epoch_secs, now_epoch_ms, now_epoch_ms, ANKI_SCHEMA_VERSION),
        )?;
    }

    let existing_dconf_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM deck_config", [], |row| row.get(0))?;
    if existing_dconf_rows == 0 {
        conn.execute(
            "INSERT INTO deck_config (id, name, mtime_secs, usn, config)
             VALUES (1, 'Default', ?1, 0, ?2)",
            (created_epoch_secs, default_deck_config_bytes()),
        )?;
    }

    let existing_deck_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM decks", [], |row| row.get(0))?;
    if existing_deck_rows == 0 {
        conn.execute(
            "INSERT INTO decks (id, name, mtime_secs, usn, common, kind)
             VALUES (1, 'Default', ?1, 0, ?2, ?3)",
            (
                created_epoch_secs,
                default_deck_common_bytes(),
                default_deck_kind_bytes(1),
            ),
        )?;
    }

    // Paired boundary verification immediately after initializing schema.
    verify_schema_v18(conn)?;
    Ok(())
}

/// Verifies that the SQLite database contains the exact Anki Schema v18 table set,
/// exact column definitions, exact 7 Schema v18 indexes, zero Mata-specific pollution,
/// and a valid single `col` row.
pub fn verify_schema_v18(conn: &Connection) -> MataResult<()> {
    let mut stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;

    let mut actual = BTreeSet::new();
    for row in rows {
        actual.insert(row?);
    }

    let expected: BTreeSet<String> = ANKI_SCHEMA_V18_TABLES
        .iter()
        .map(|name| (*name).to_string())
        .collect();

    if actual != expected {
        let extra: Vec<&str> = actual
            .difference(&expected)
            .map(String::as_str)
            .collect();
        let missing: Vec<&str> = expected
            .difference(&actual)
            .map(String::as_str)
            .collect();
        return Err(MataError::SchemaViolation(format!(
            "Anki Schema v18 mismatch: extra={extra:?}, missing={missing:?}"
        )));
    }

    for &table in ANKI_SCHEMA_V18_TABLES {
        let expected_cols = expected_columns_for_table(table).ok_or_else(|| {
            MataError::SchemaViolation(format!("missing column spec for table '{table}'"))
        })?;
        let mut col_stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let col_rows = col_stmt.query_map([], |row| row.get::<_, String>(1))?;
        let mut actual_cols = Vec::new();
        for col_name in col_rows {
            actual_cols.push(col_name?);
        }
        let actual_refs: Vec<&str> = actual_cols.iter().map(String::as_str).collect();
        if actual_refs.as_slice() != expected_cols {
            return Err(MataError::SchemaViolation(format!(
                "Anki Schema v18 column mismatch for table '{table}': actual={actual_refs:?}, expected={expected_cols:?}"
            )));
        }
    }

    let mut idx_stmt = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let idx_rows = idx_stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut actual_indexes = BTreeSet::new();
    for idx in idx_rows {
        actual_indexes.insert(idx?);
    }
    let expected_indexes: BTreeSet<String> = ANKI_SCHEMA_V18_INDEXES
        .iter()
        .map(|name| (*name).to_string())
        .collect();
    if actual_indexes != expected_indexes {
        let extra: Vec<&str> = actual_indexes
            .difference(&expected_indexes)
            .map(String::as_str)
            .collect();
        let missing: Vec<&str> = expected_indexes
            .difference(&actual_indexes)
            .map(String::as_str)
            .collect();
        return Err(MataError::SchemaViolation(format!(
            "Anki Schema v18 index mismatch: extra={extra:?}, missing={missing:?}"
        )));
    }

    let (col_count, version): (i64, i64) =
        conn.query_row("SELECT COUNT(*), COALESCE(MAX(ver), 0) FROM col", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;

    if col_count != 1 {
        return Err(MataError::SchemaViolation(format!(
            "col table must contain exactly 1 row, found {col_count}"
        )));
    }
    if version != ANKI_SCHEMA_VERSION {
        return Err(MataError::SchemaViolation(format!(
            "expected col.ver == {ANKI_SCHEMA_VERSION}, found {version}"
        )));
    }

    Ok(())
}

/// Validates Schema v18 structure and full referential integrity on any SQLite connection
/// or uncommitted transaction (`&tx`).
pub fn sanity_check_conn(conn: &Connection) -> MataResult<()> {
    verify_schema_v18(conn)?;

    let orphan_cards: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cards WHERE nid NOT IN (SELECT id FROM notes)",
        [],
        |row| row.get(0),
    )?;
    if orphan_cards > 0 {
        return Err(MataError::SchemaViolation(format!(
            "found {orphan_cards} cards referencing missing notes"
        )));
    }

    let missing_deck_cards: i64 = conn.query_row(
        "SELECT COUNT(*) FROM cards WHERE did NOT IN (SELECT id FROM decks)",
        [],
        |row| row.get(0),
    )?;
    if missing_deck_cards > 0 {
        return Err(MataError::SchemaViolation(format!(
            "found {missing_deck_cards} cards referencing missing decks"
        )));
    }

    let orphan_notes: i64 = conn.query_row(
        "SELECT COUNT(*) FROM notes WHERE mid NOT IN (SELECT id FROM notetypes)",
        [],
        |row| row.get(0),
    )?;
    if orphan_notes > 0 {
        return Err(MataError::SchemaViolation(format!(
            "found {orphan_notes} notes referencing missing notetypes"
        )));
    }

    let orphan_fields: i64 = conn.query_row(
        "SELECT COUNT(*) FROM fields WHERE ntid NOT IN (SELECT id FROM notetypes)",
        [],
        |row| row.get(0),
    )?;
    if orphan_fields > 0 {
        return Err(MataError::SchemaViolation(format!(
            "found {orphan_fields} fields referencing missing notetypes"
        )));
    }

    let orphan_templates: i64 = conn.query_row(
        "SELECT COUNT(*) FROM templates WHERE ntid NOT IN (SELECT id FROM notetypes)",
        [],
        |row| row.get(0),
    )?;
    if orphan_templates > 0 {
        return Err(MataError::SchemaViolation(format!(
            "found {orphan_templates} templates referencing missing notetypes"
        )));
    }

    let notetypes_missing_fields: i64 = conn.query_row(
        "SELECT COUNT(*) FROM notetypes WHERE id NOT IN (SELECT DISTINCT ntid FROM fields)",
        [],
        |row| row.get(0),
    )?;
    if notetypes_missing_fields > 0 {
        return Err(MataError::SchemaViolation(format!(
            "found {notetypes_missing_fields} notetypes missing fields"
        )));
    }

    let notetypes_missing_templates: i64 = conn.query_row(
        "SELECT COUNT(*) FROM notetypes WHERE id NOT IN (SELECT DISTINCT ntid FROM templates)",
        [],
        |row| row.get(0),
    )?;
    if notetypes_missing_templates > 0 {
        return Err(MataError::SchemaViolation(format!(
            "found {notetypes_missing_templates} notetypes missing templates"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_schema_v18_validates_columns_and_all_seven_indexes() -> MataResult<()> {
        let conn = Connection::open_in_memory()?;
        init_schema_v18(&conn, 1_700_000_000, 1_700_000_000_000)?;
        verify_schema_v18(&conn)?;

        // Extra column on an Anki table must fail Schema v18 check
        let extra_col_conn = Connection::open_in_memory()?;
        init_schema_v18(&extra_col_conn, 1_700_000_000, 1_700_000_000_000)?;
        extra_col_conn.execute_batch("ALTER TABLE notes ADD COLUMN mata_extra TEXT NOT NULL DEFAULT '';")?;
        assert!(matches!(
            verify_schema_v18(&extra_col_conn),
            Err(MataError::SchemaViolation(msg)) if msg.contains("column mismatch")
        ));

        // Missing column on an Anki table must fail Schema v18 check
        let missing_col_conn = Connection::open_in_memory()?;
        init_schema_v18(&missing_col_conn, 1_700_000_000, 1_700_000_000_000)?;
        missing_col_conn.execute_batch(
            "DROP TABLE graves;
             CREATE TABLE graves (oid INTEGER NOT NULL, type INTEGER NOT NULL, PRIMARY KEY (oid, type)) WITHOUT ROWID, STRICT;",
        )?;
        assert!(matches!(
            verify_schema_v18(&missing_col_conn),
            Err(MataError::SchemaViolation(msg)) if msg.contains("column mismatch")
        ));

        // Missing any of the 7 Schema v18 indexes must fail Schema v18 check
        for idx in ANKI_SCHEMA_V18_INDEXES {
            let missing_idx_conn = Connection::open_in_memory()?;
            init_schema_v18(&missing_idx_conn, 1_700_000_000, 1_700_000_000_000)?;
            missing_idx_conn.execute_batch(&format!("DROP INDEX {idx};"))?;
            assert!(
                matches!(
                    verify_schema_v18(&missing_idx_conn),
                    Err(MataError::SchemaViolation(msg)) if msg.contains("index mismatch") && msg.contains(idx)
                ),
                "expected index mismatch when dropping {idx}"
            );
        }

        // Extra custom index must also fail Schema v18 check
        let extra_idx_conn = Connection::open_in_memory()?;
        init_schema_v18(&extra_idx_conn, 1_700_000_000, 1_700_000_000_000)?;
        extra_idx_conn.execute_batch("CREATE INDEX ix_mata_illegal ON notes (mid);")?;
        assert!(matches!(
            verify_schema_v18(&extra_idx_conn),
            Err(MataError::SchemaViolation(msg)) if msg.contains("index mismatch") && msg.contains("ix_mata_illegal")
        ));

        Ok(())
    }
}
