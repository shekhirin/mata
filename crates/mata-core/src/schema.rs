use std::collections::BTreeSet;

use rusqlite::Connection;
use unicase::UniCase;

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

/// Exact set of explicit (non-autoindex) indexes in an upstream Anki Schema v18 database:
/// schema 11's seven `ix_*` indexes plus the `idx_*` indexes added by the 15 and 18
/// upgrades. A real Anki collection has all sixteen, so anything else is pollution.
pub const ANKI_SCHEMA_V18_INDEXES: &[&str] = &[
    "idx_cards_odid",
    "idx_decks_name",
    "idx_fields_name_ntid",
    "idx_graves_pending",
    "idx_notes_mid",
    "idx_notetypes_name",
    "idx_notetypes_usn",
    "idx_templates_name_ntid",
    "idx_templates_usn",
    "ix_cards_nid",
    "ix_cards_sched",
    "ix_cards_usn",
    "ix_notes_csum",
    "ix_notes_usn",
    "ix_revlog_cid",
    "ix_revlog_usn",
];

/// Upstream's collation for deck, notetype, field, template and tag names. Anki
/// declares those columns `COLLATE unicase`, so SQLite refuses to touch their
/// indexes on any connection that has not registered it.
pub const UNICASE_COLLATION: &str = "unicase";

/// Registers the SQL collations an upstream Anki database requires. Every
/// connection that opens or receives Anki Schema v18 bytes must call this first.
pub fn register_anki_collations(conn: &Connection) -> MataResult<()> {
    conn.create_collation(UNICASE_COLLATION, |a: &str, b: &str| {
        UniCase::new(a).cmp(&UniCase::new(b))
    })?;
    Ok(())
}

/// Opens an in-memory SQLite connection ready for Anki Schema v18 data.
pub fn open_anki_in_memory() -> MataResult<Connection> {
    let conn = Connection::open_in_memory()?;
    register_anki_collations(&conn)?;
    Ok(conn)
}

/// Loads a complete SQLite database image (from a package or a full-sync upload)
/// into an in-memory connection ready for Anki Schema v18 data.
///
/// Upstream keeps collections in WAL mode and ships the checkpointed file as-is, so
/// the header's write/read format versions (bytes 18-19) say WAL, which an in-memory
/// database cannot open ("unable to open database file"). With no -wal file alongside,
/// the pages are complete; the legacy rollback-journal values make the image openable.
pub fn open_anki_image(sqlite_bytes: &[u8]) -> MataResult<Connection> {
    let mut owned;
    let image = if sqlite_bytes.get(18..20) == Some(&[2, 2]) {
        owned = sqlite_bytes.to_vec();
        owned[18] = 1;
        owned[19] = 1;
        owned.as_slice()
    } else {
        sqlite_bytes
    };
    let mut conn = open_anki_in_memory()?;
    conn.deserialize_read_exact(
        rusqlite::MAIN_DB,
        std::io::Cursor::new(image),
        image.len(),
        true,
    )?;
    Ok(conn)
}

/// Opens (or creates) an on-disk SQLite connection ready for Anki Schema v18 data.
pub fn open_anki_file(path: &std::path::Path) -> MataResult<Connection> {
    let conn = Connection::open(path)?;
    register_anki_collations(&conn)?;
    Ok(conn)
}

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

/// Upstream's Schema v18 layout, statement for statement: `schema11.sql` followed by
/// the 14, 15, 17 and 18 upgrade scripts, which is how Anki itself creates a new
/// collection. Official clients open these bytes directly after a full sync.
const SCHEMA_V18_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS col (
  id integer PRIMARY KEY,
  crt integer NOT NULL,
  mod integer NOT NULL,
  scm integer NOT NULL,
  ver integer NOT NULL,
  dty integer NOT NULL,
  usn integer NOT NULL,
  ls integer NOT NULL,
  conf text NOT NULL,
  models text NOT NULL,
  decks text NOT NULL,
  dconf text NOT NULL,
  tags text NOT NULL
);
CREATE TABLE IF NOT EXISTS notes (
  id integer PRIMARY KEY,
  guid text NOT NULL,
  mid integer NOT NULL,
  mod integer NOT NULL,
  usn integer NOT NULL,
  tags text NOT NULL,
  flds text NOT NULL,
  -- The use of type integer for sfld is deliberate, because it means that integer values in this
  -- field will sort numerically.
  sfld integer NOT NULL,
  csum integer NOT NULL,
  flags integer NOT NULL,
  data text NOT NULL
);
CREATE TABLE IF NOT EXISTS cards (
  id integer PRIMARY KEY,
  nid integer NOT NULL,
  did integer NOT NULL,
  ord integer NOT NULL,
  mod integer NOT NULL,
  usn integer NOT NULL,
  type integer NOT NULL,
  queue integer NOT NULL,
  due integer NOT NULL,
  ivl integer NOT NULL,
  factor integer NOT NULL,
  reps integer NOT NULL,
  lapses integer NOT NULL,
  left integer NOT NULL,
  odue integer NOT NULL,
  odid integer NOT NULL,
  flags integer NOT NULL,
  data text NOT NULL
);
CREATE TABLE IF NOT EXISTS revlog (
  id integer PRIMARY KEY,
  cid integer NOT NULL,
  usn integer NOT NULL,
  ease integer NOT NULL,
  ivl integer NOT NULL,
  lastIvl integer NOT NULL,
  factor integer NOT NULL,
  time integer NOT NULL,
  type integer NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_notes_usn ON notes (usn);
CREATE INDEX IF NOT EXISTS ix_cards_usn ON cards (usn);
CREATE INDEX IF NOT EXISTS ix_revlog_usn ON revlog (usn);
CREATE INDEX IF NOT EXISTS ix_cards_nid ON cards (nid);
CREATE INDEX IF NOT EXISTS ix_cards_sched ON cards (did, queue, due);
CREATE INDEX IF NOT EXISTS ix_revlog_cid ON revlog (cid);
CREATE INDEX IF NOT EXISTS ix_notes_csum ON notes (csum);
CREATE TABLE IF NOT EXISTS deck_config (
  id integer PRIMARY KEY NOT NULL,
  name text NOT NULL COLLATE unicase,
  mtime_secs integer NOT NULL,
  usn integer NOT NULL,
  config blob NOT NULL
);
CREATE TABLE IF NOT EXISTS config (
  KEY text NOT NULL PRIMARY KEY,
  usn integer NOT NULL,
  mtime_secs integer NOT NULL,
  val blob NOT NULL
) without rowid;
CREATE TABLE IF NOT EXISTS fields (
  ntid integer NOT NULL,
  ord integer NOT NULL,
  name text NOT NULL COLLATE unicase,
  config blob NOT NULL,
  PRIMARY KEY (ntid, ord)
) without rowid;
CREATE UNIQUE INDEX IF NOT EXISTS idx_fields_name_ntid ON fields (name, ntid);
CREATE TABLE IF NOT EXISTS templates (
  ntid integer NOT NULL,
  ord integer NOT NULL,
  name text NOT NULL COLLATE unicase,
  mtime_secs integer NOT NULL,
  usn integer NOT NULL,
  config blob NOT NULL,
  PRIMARY KEY (ntid, ord)
) without rowid;
CREATE UNIQUE INDEX IF NOT EXISTS idx_templates_name_ntid ON templates (name, ntid);
CREATE INDEX IF NOT EXISTS idx_templates_usn ON templates (usn);
CREATE TABLE IF NOT EXISTS notetypes (
  id integer NOT NULL PRIMARY KEY,
  name text NOT NULL COLLATE unicase,
  mtime_secs integer NOT NULL,
  usn integer NOT NULL,
  config blob NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_notetypes_name ON notetypes (name);
CREATE INDEX IF NOT EXISTS idx_notetypes_usn ON notetypes (usn);
CREATE TABLE IF NOT EXISTS decks (
  id integer PRIMARY KEY NOT NULL,
  name text NOT NULL COLLATE unicase,
  mtime_secs integer NOT NULL,
  usn integer NOT NULL,
  common blob NOT NULL,
  kind blob NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_decks_name ON decks (name);
CREATE INDEX IF NOT EXISTS idx_notes_mid ON notes (mid);
CREATE INDEX IF NOT EXISTS idx_cards_odid ON cards (odid)
WHERE odid != 0;
CREATE TABLE IF NOT EXISTS tags (
  tag text NOT NULL PRIMARY KEY COLLATE unicase,
  usn integer NOT NULL,
  collapsed boolean NOT NULL,
  config blob NULL
) without rowid;
CREATE TABLE IF NOT EXISTS graves (
  oid integer NOT NULL,
  type integer NOT NULL,
  usn integer NOT NULL,
  PRIMARY KEY (oid, type)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_graves_pending ON graves (usn);
"#;

/// Upstream `schema11_config_as_string()` as it lands in the config table: one JSON
/// value per key. `creationOffset` is null, as upstream writes for server-side
/// collections, because Mata has no wall-clock timezone in deterministic code.
const DEFAULT_CONFIG: &[(&str, &str)] = &[
    ("activeDecks", "[1]"),
    ("addToCur", "true"),
    ("collapseTime", "1200"),
    ("creationOffset", "null"),
    ("curDeck", "1"),
    ("curModel", "null"),
    ("dayLearnFirst", "false"),
    ("dueCounts", "true"),
    ("estTimes", "true"),
    ("newSpread", "0"),
    ("nextPos", "1"),
    ("sched2021", "true"),
    ("schedVer", "2"),
    ("sortBackwards", "false"),
    ("sortType", "\"noteFld\""),
    ("timeLim", "0"),
];

pub fn init_schema_v18(
    conn: &Connection,
    created_epoch_secs: i64,
    now_epoch_ms: i64,
) -> MataResult<()> {
    assert!(
        created_epoch_secs >= 0,
        "created_epoch_secs must be non-negative"
    );
    assert!(now_epoch_ms >= 0, "now_epoch_ms must be non-negative");

    conn.execute_batch(SCHEMA_V18_DDL)?;

    let existing_col_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM col", [], |row| row.get(0))?;
    if existing_col_rows == 0 {
        conn.execute(
            "INSERT INTO col (id, crt, mod, scm, ver, dty, usn, ls, conf, models, decks, dconf, tags)
             VALUES (1, ?1, ?2, ?3, ?4, 0, 0, 0, '', '', '', '', '')",
            (created_epoch_secs, now_epoch_ms, now_epoch_ms, ANKI_SCHEMA_VERSION),
        )?;
        // Upstream moves `col.conf` into the config table during the schema 14
        // upgrade (usn 0, mtime 0) and blanks the legacy JSON columns.
        for (key, val) in DEFAULT_CONFIG {
            conn.execute(
                "INSERT INTO config (KEY, usn, mtime_secs, val) VALUES (?1, 0, 0, ?2)",
                (key, val.as_bytes()),
            )?;
        }
    }

    let existing_dconf_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM deck_config", [], |row| row.get(0))?;
    if existing_dconf_rows == 0 {
        conn.execute(
            "INSERT INTO deck_config (id, name, mtime_secs, usn, config)
             VALUES (1, 'Default', 0, 0, ?1)",
            [default_deck_config_bytes()],
        )?;
    }

    let existing_deck_rows: i64 =
        conn.query_row("SELECT COUNT(*) FROM decks", [], |row| row.get(0))?;
    if existing_deck_rows == 0 {
        conn.execute(
            "INSERT INTO decks (id, name, mtime_secs, usn, common, kind)
             VALUES (1, 'Default', 0, 0, ?1, ?2)",
            (default_deck_common_bytes(), default_deck_kind_bytes(1)),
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
        let extra: Vec<&str> = actual.difference(&expected).map(String::as_str).collect();
        let missing: Vec<&str> = expected.difference(&actual).map(String::as_str).collect();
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
        // SQLite identifiers are case-insensitive and upstream declares `config.KEY`.
        let same_columns = actual_refs.len() == expected_cols.len()
            && actual_refs
                .iter()
                .zip(expected_cols)
                .all(|(actual, expected)| actual.eq_ignore_ascii_case(expected));
        if !same_columns {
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

    let (col_count, version): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(MAX(ver), 0) FROM col",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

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
    fn open_anki_image_accepts_wal_mode_images_from_upstream() -> MataResult<()> {
        let conn = open_anki_in_memory()?;
        init_schema_v18(&conn, 1_700_000_000, 1_700_000_000_000)?;
        let mut image = conn.serialize(rusqlite::MAIN_DB)?.to_vec();
        // Upstream Anki ships collections in WAL mode (header bytes 18-19 = 2), e.g.
        // inside every .colpkg it exports.
        image[18] = 2;
        image[19] = 2;

        // The bug this guards against: a plain in-memory deserialize of a WAL image
        // fails on first read with "unable to open database file".
        let mut naive = open_anki_in_memory()?;
        naive.deserialize_read_exact(
            rusqlite::MAIN_DB,
            std::io::Cursor::new(&image),
            image.len(),
            true,
        )?;
        let naive_read = naive.query_row("SELECT count(*) FROM col", [], |r| r.get::<_, i64>(0));
        assert!(
            naive_read.is_err(),
            "WAL image unexpectedly readable without the fix"
        );

        let fixed = open_anki_image(&image)?;
        verify_schema_v18(&fixed)?;
        assert_eq!(
            fixed.query_row("SELECT count(*) FROM col", [], |r| r.get::<_, i64>(0))?,
            1
        );
        Ok(())
    }

    #[test]
    fn verify_schema_v18_validates_columns_and_all_upstream_indexes() -> MataResult<()> {
        let conn = open_anki_in_memory()?;
        init_schema_v18(&conn, 1_700_000_000, 1_700_000_000_000)?;
        verify_schema_v18(&conn)?;

        // Extra column on an Anki table must fail Schema v18 check
        let extra_col_conn = open_anki_in_memory()?;
        init_schema_v18(&extra_col_conn, 1_700_000_000, 1_700_000_000_000)?;
        extra_col_conn
            .execute_batch("ALTER TABLE notes ADD COLUMN mata_extra TEXT NOT NULL DEFAULT '';")?;
        assert!(matches!(
            verify_schema_v18(&extra_col_conn),
            Err(MataError::SchemaViolation(msg)) if msg.contains("column mismatch")
        ));

        // Missing column on an Anki table must fail Schema v18 check
        let missing_col_conn = open_anki_in_memory()?;
        init_schema_v18(&missing_col_conn, 1_700_000_000, 1_700_000_000_000)?;
        missing_col_conn.execute_batch(
            "DROP TABLE graves;
             CREATE TABLE graves (oid INTEGER NOT NULL, type INTEGER NOT NULL, PRIMARY KEY (oid, type)) WITHOUT ROWID;
             CREATE INDEX idx_graves_pending ON graves (oid);",
        )?;
        assert!(matches!(
            verify_schema_v18(&missing_col_conn),
            Err(MataError::SchemaViolation(msg)) if msg.contains("column mismatch")
        ));

        // Missing any upstream Schema v18 index must fail the check
        for idx in ANKI_SCHEMA_V18_INDEXES {
            let missing_idx_conn = open_anki_in_memory()?;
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
        let extra_idx_conn = open_anki_in_memory()?;
        init_schema_v18(&extra_idx_conn, 1_700_000_000, 1_700_000_000_000)?;
        extra_idx_conn.execute_batch("CREATE INDEX ix_mata_illegal ON notes (mid);")?;
        assert!(matches!(
            verify_schema_v18(&extra_idx_conn),
            Err(MataError::SchemaViolation(msg)) if msg.contains("index mismatch") && msg.contains("ix_mata_illegal")
        ));

        Ok(())
    }
}
