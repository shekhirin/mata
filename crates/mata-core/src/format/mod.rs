//! The Mata collection format: the Anki Schema v18 database (`collection.anki2`) plus the
//! Mata layer (`collection.mata`, see [`mata_db_path`]), attached to the same SQLite connection as schema `mata`.
//!
//! `collection.anki2` stays byte-compatible Schema v18: it is what Anki Sync v11, full
//! uploads/downloads and `.colpkg` exports carry. the Mata layer holds what Anki's format
//! cannot express (note revisions, sync bases, ...) and travels only between Mata
//! devices and `mata-server`. Attaching rather than opening a second connection makes a
//! write to both one transaction: rollback-journal commits across attached files are
//! atomic, which is why [`attach`] pins both files to `journal_mode = DELETE`.
//!
//! Capture is done by TEMP triggers. They live in the connection's `temp` schema, never
//! in `collection.anki2`, and see every write path (local edits, sync, import,
//! AnkiConnect) without each call site having to remember them.

pub mod conflicts;
pub mod entropy;
pub mod exchange;
pub mod field_types;
pub mod history;
pub mod identity;
pub mod links;
pub mod media;
pub mod merge;
pub mod replicate;
pub mod schema;
pub mod search;
pub mod step_counts;
pub mod upstream;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

use crate::error::{MataError, MataResult};

/// Extension of the Mata layer database, which sits next to the Anki database it extends
/// (`collection.anki2` → `collection.mata`), so collections sharing a directory each
/// keep their own.
pub const MATA_DB_EXTENSION: &str = "mata";

pub fn mata_db_path(anki_db_path: &Path) -> PathBuf {
    anki_db_path.with_extension(MATA_DB_EXTENSION)
}

/// A part of the Mata layer with its own tables. Components migrate independently, so
/// adding one never renumbers another's schema; [`Component::migrations`]`[n]` moves it
/// from version `n` to `n + 1`, recorded in `mata.components`.
pub struct Component {
    pub name: &'static str,
    pub migrations: &'static [&'static str],
    /// TEMP triggers (re)installed on every open; empty if none.
    pub triggers: &'static str,
    /// Tables that sync between Mata devices ([`replicate`]); device-local ones are not
    /// listed.
    pub synced: &'static [replicate::SyncedTable],
    /// Brings rows that entered `collection.anki2` without passing through Mata (a
    /// fresh collection, an Anki import, a full download) into this component. Must be
    /// idempotent: it runs on every conversion.
    pub adopt: fn(&Connection) -> MataResult<()>,
}

/// Every component, in dependency order.
pub const COMPONENTS: &[&Component] = &[
    &identity::COMPONENT,
    &history::COMPONENT,
    &conflicts::COMPONENT,
    &schema::COMPONENT,
    &search::COMPONENT,
    &media::COMPONENT,
    &upstream::COMPONENT,
    &field_types::COMPONENT,
    &links::COMPONENT,
    &step_counts::COMPONENT,
];

/// Sum of all component versions: changes whenever any component's schema does, for
/// peers to tell whether they read the same layer.
pub const MATA_FORMAT_VERSION: i64 = {
    let mut total = 0;
    let mut i = 0;
    while i < COMPONENTS.len() {
        total += COMPONENTS[i].migrations.len() as i64;
        i += 1;
    }
    total
};

/// Where the Mata layer lives.
#[derive(Debug, Clone, Copy)]
pub enum MataDbLocation<'a> {
    File(&'a Path),
    /// For in-memory collections (tests, simulation): private to the connection.
    Memory,
}

/// Attaches the Mata layer to `conn` as schema `mata`, migrates every component, and
/// installs their triggers.
pub fn attach(conn: &Connection, location: MataDbLocation<'_>) -> MataResult<()> {
    let target = match location {
        MataDbLocation::File(path) => path
            .to_str()
            .ok_or_else(|| {
                MataError::InvalidInput(format!("Mata layer path is not UTF-8: {}", path.display()))
            })?
            .to_string(),
        MataDbLocation::Memory => ":memory:".to_string(),
    };
    conn.execute("ATTACH DATABASE ?1 AS mata", [&target])?;
    pin_rollback_journal(conn)?;
    history::register_functions(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS mata.components (
             name TEXT NOT NULL PRIMARY KEY,
             version INTEGER NOT NULL
         ) STRICT",
    )?;
    // The search index triggers call Rust functions, which SQLite keeps per connection.
    search::register_functions(conn)?;
    for component in COMPONENTS {
        migrate(conn, component)?;
        if !component.triggers.is_empty() {
            conn.execute_batch(component.triggers)?;
        }
    }
    Ok(())
}

/// Converts whatever `collection.anki2` holds into the Mata format: every component
/// adopts the rows it has not seen. Run after creating, importing into, or replacing
/// the collection.
pub fn convert(conn: &Connection) -> MataResult<()> {
    let tx = conn.unchecked_transaction()?;
    for component in COMPONENTS {
        (component.adopt)(&tx)?;
    }
    tx.commit()?;
    Ok(())
}

/// Re-pins the journal mode after the main database was replaced wholesale (a full
/// download copies the uploader's header, which may say WAL).
pub fn pin_rollback_journal(conn: &Connection) -> MataResult<()> {
    for schema in ["main", "mata"] {
        // Returns the resulting mode; in-memory databases report "memory".
        let mode: String =
            conn.query_row(&format!("PRAGMA {schema}.journal_mode = DELETE"), [], |r| {
                r.get(0)
            })?;
        if mode != "delete" && mode != "memory" {
            return Err(MataError::SchemaViolation(format!(
                "{schema} database refused journal_mode = DELETE (is {mode})"
            )));
        }
    }
    Ok(())
}

fn migrate(conn: &Connection, component: &Component) -> MataResult<()> {
    let version: i64 = conn
        .query_row(
            "SELECT version FROM mata.components WHERE name = ?1",
            [component.name],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0);
    let known = component.migrations.len() as i64;
    if version > known {
        return Err(MataError::InvalidInput(format!(
            "Mata layer component {} is version {version}; this build reads up to {known}",
            component.name
        )));
    }
    let start = usize::try_from(version).map_err(|_| {
        MataError::InvalidInput(format!(
            "component {} has version {version}",
            component.name
        ))
    })?;
    for (index, step) in component.migrations.iter().enumerate().skip(start) {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(step)?;
        tx.execute(
            "INSERT OR REPLACE INTO mata.components (name, version) VALUES (?1, ?2)",
            (component.name, index as i64 + 1),
        )?;
        tx.commit()?;
    }
    Ok(())
}

/// The Mata layer as SQLite bytes: with [`crate::export_sqlite_bytes`], a snapshot of the
/// whole collection that [`restore_layer_bytes`] can roll back to.
pub fn export_layer_bytes(conn: &Connection) -> MataResult<Vec<u8>> {
    Ok(conn.serialize(c"mata")?.to_vec())
}

/// Puts back a layer snapshot taken by [`export_layer_bytes`].
pub fn restore_layer_bytes(conn: &mut Connection, bytes: &[u8]) -> MataResult<()> {
    let mut src = Connection::open_in_memory()?;
    src.deserialize_read_exact(
        rusqlite::MAIN_DB,
        std::io::Cursor::new(bytes),
        bytes.len(),
        true,
    )?;
    let backup = rusqlite::backup::Backup::new_with_names(&src, rusqlite::MAIN_DB, conn, c"mata")?;
    backup.run_to_completion(1024, std::time::Duration::ZERO, None)?;
    Ok(())
}

/// Called once everything pending has been synced: bases describe the synced state of
/// pending rows, and none is pending any more.
pub fn clear_card_bases(conn: &Connection) -> MataResult<()> {
    conn.execute("DELETE FROM mata.card_bases", [])?;
    Ok(())
}
