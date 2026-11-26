use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::error::{MataError, MataResult};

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

    // Paired boundary verification immediately after initializing schema.
    verify_schema_v18(conn)?;
    Ok(())
}

/// Verifies that the SQLite database contains the exact Anki Schema v18 table set
/// with zero Mata-specific table pollution and a valid single `col` row.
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
