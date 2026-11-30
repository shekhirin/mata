//! A content-addressed index of the collection's media folder.
//!
//! Anki knows media only as file names in a folder, which causes three long-standing
//! problems: a file edited in place under the same name never syncs (nothing records
//! that its content moved); names that differ only by letter case or Unicode
//! normalization are distinct to Anki but one file on APFS, HFS+, NTFS and
//! NFC-normalizing filesystems, so one silently overwrites the other; and the same file
//! stored under two names is kept twice. Mapping every name to the SHA-1 of its
//! content (the checksum Anki media sync already exchanges) answers all three.
//!
//! The index is two tables with different owners:
//!
//! - `media_files` is the shared view: what each name holds on the newest device to
//!   change it. Rows are keyed by the Anki file name, which media sync already treats as
//!   the file's identity on every device, merge last-writer-wins on `mod`, and are
//!   tombstoned rather than deleted, so it replicates through the layer.
//! - `media_disk` is device-local: what this device's folder held when last looked at
//!   (stamp and hash). A name present here was materialized on this device. It is what
//!   tells a local edit (the folder moved away from what was last seen) from a remote one
//!   (the shared row moved while the folder stayed), and a local deletion (a file seen
//!   before is gone) from a file this device simply has not downloaded yet (a shared
//!   row never seen on disk). Stamps mean nothing on another disk, so it never syncs.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension};
use sha1::{Digest, Sha1};
use thiserror::Error;
use unicase::UniCase;
use unicode_normalization::{UnicodeNormalization, is_nfc};

use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::format::replicate::{MergePolicy, SyncedTable};
use crate::media::{MediaStamp, MediaStore, validate_media_filename};

pub const COMPONENT: Component = Component {
    name: "media",
    migrations: &[MIGRATION_1, MIGRATION_2],
    triggers: "",
    synced: &[SyncedTable {
        table: "media_files",
        key: &["name"],
        columns: &["name", "fold", "sha1", "size", "mod", "deleted"],
        policy: MergePolicy::LastWriterWins,
    }],
    // The media folder is not in the database `adopt` sees; files that arrived without
    // passing through Mata are adopted by [`reconcile`] instead, which callers run
    // with the collection's `MediaStore` after opening, importing or a full download.
    adopt: |_| Ok(()),
};

const MIGRATION_1: &str = r#"
CREATE TABLE mata.media_files (
    name        TEXT NOT NULL PRIMARY KEY,
    -- `fold_key(name)`: a pure function of the name, so peers agree on it.
    fold        TEXT NOT NULL,
    sha1        BLOB NOT NULL CHECK (length(sha1) = 20),
    size        INTEGER NOT NULL CHECK (size >= 0),
    mod         INTEGER NOT NULL,
    deleted     INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
    lusn        INTEGER NOT NULL DEFAULT -1
) STRICT;
CREATE INDEX mata.ix_media_files_fold ON media_files (fold) WHERE deleted = 0;
CREATE INDEX mata.ix_media_files_sha1 ON media_files (sha1) WHERE deleted = 0;

CREATE TABLE mata.media_stamps (
    name        TEXT NOT NULL PRIMARY KEY,
    len         INTEGER NOT NULL,
    modified    INTEGER NOT NULL
) STRICT;
"#;

// 2: what the folder held when last seen gets its own hash, so a shared row moved by
// another device no longer reads as this folder's content. Until now every stamp was
// written together with its entry, so the entry's hash is what the stamp saw; a stamp
// whose entry is tombstoned or gone described a file reconcile was about to forget.
const MIGRATION_2: &str = r#"
CREATE TABLE mata.media_disk (
    name        TEXT NOT NULL PRIMARY KEY,
    len         INTEGER NOT NULL CHECK (len >= 0),
    modified    INTEGER NOT NULL,
    sha1        BLOB NOT NULL CHECK (length(sha1) = 20)
) STRICT;
INSERT INTO mata.media_disk (name, len, modified, sha1)
    SELECT s.name, s.len, s.modified, f.sha1
    FROM mata.media_stamps s JOIN mata.media_files f ON f.name = s.name AND f.deleted = 0;
DROP TABLE mata.media_stamps;
"#;

/// Length of a SHA-1 digest, the checksum Anki media sync carries for every file.
pub const MEDIA_SHA1_BYTES: usize = 20;

pub type MediaSha1 = [u8; MEDIA_SHA1_BYTES];

pub fn media_sha1(bytes: &[u8]) -> MediaSha1 {
    Sha1::digest(bytes).into()
}

/// Lowercase hex, as Anki media sync spells checksums.
pub fn media_sha1_hex(sha1: &MediaSha1) -> String {
    sha1.iter().map(|b| format!("{b:02x}")).collect()
}

/// The digest Anki media sync spelled as hex; `None` if it is not one.
pub fn media_sha1_from_hex(hex: &str) -> Option<MediaSha1> {
    if hex.len() != MEDIA_SHA1_BYTES * 2 || !hex.is_ascii() {
        return None;
    }
    let mut sha1 = [0; MEDIA_SHA1_BYTES];
    for (i, byte) in sha1.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(sha1)
}

/// The key under which case-insensitive and normalization-insensitive filesystems
/// treat two names as one file: NFC, Unicode case-folded, NFC again because folding
/// can denormalize (e.g. `İ` folds to `i` + combining dot).
pub fn fold_key(name: &str) -> String {
    let composed: String = name.nfc().collect();
    UniCase::new(composed).to_folded_case().nfc().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaIndexEntry {
    pub name: String,
    pub sha1: MediaSha1,
    pub size_bytes: u64,
    pub mod_secs: i64,
    pub deleted: bool,
}

/// A file as this device's folder held it when last looked at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskFile {
    pub stamp: MediaStamp,
    pub sha1: MediaSha1,
}

/// What recording a write did to the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRecorded {
    /// No live entry had this name (a tombstoned one is revived).
    Added,
    Unchanged,
    /// Same name, new content: media sync must upload it again.
    ContentChanged {
        previous_sha1: MediaSha1,
    },
}

/// A new name that a case- or normalization-insensitive filesystem would store as an
/// existing file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaNameCollision {
    pub name: String,
    pub existing: String,
}

#[derive(Debug, Error)]
pub enum MediaIndexError {
    #[error(
        "media file name {:?} differs from existing {:?} only by letter case or Unicode normalization",
        .0.name, .0.existing
    )]
    NameCollision(MediaNameCollision),
    /// Upstream's sync server refuses such names, so a file stored under one would
    /// never sync.
    #[error("media file name {name:?} is not NFC-normalized")]
    NotNfc { name: String },
    #[error(transparent)]
    Core(#[from] MataError),
}

impl From<rusqlite::Error> for MediaIndexError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Core(MataError::Storage(err))
    }
}

/// Live names that one filesystem would store as a single file, sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaCollisionGroup {
    pub names: Vec<String>,
}

/// Live names holding identical content, sorted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaDuplicate {
    pub sha1: MediaSha1,
    pub size_bytes: u64,
    pub names: Vec<String>,
}

/// What [`reconcile`] found in the media folder; every list is sorted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaReconcileReport {
    /// Files the index did not know.
    pub added: Vec<String>,
    /// Files whose content changed under the same name on this device.
    pub changed: Vec<String>,
    /// Files this device had that are gone from its folder; now tombstoned.
    pub removed: Vec<String>,
    /// Files whose shared entry another device moved (new content, or deleted) while
    /// this folder kept what it had: media sync has yet to bring the change.
    pub stale: Vec<String>,
    /// Live entries this device never had on disk: not downloaded yet, never deleted.
    pub missing: Vec<String>,
    /// Names already present that collide with each other.
    pub collisions: Vec<MediaCollisionGroup>,
}

impl MediaReconcileReport {
    /// True when the folder had no local change. Stale, missing and colliding names are
    /// standing state, not news.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }
}

/// The folder as listed and hashed, against what the index last saw of it. Taking it
/// needs no database, so a large folder can be hashed off the thread that owns the
/// collection; [`apply_scan`] then records it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaScan {
    /// [`disk_state`] as the scan started from.
    pub base: BTreeMap<String, DiskFile>,
    /// Every file in the folder now.
    pub on_disk: BTreeMap<String, DiskFile>,
}

/// A change media sync made to the folder, for the index to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaApplied {
    /// Downloaded (or copied from identical local content); `stamp` is the file's right
    /// after the write, `None` if it was deleted again before it could be read.
    Written {
        name: String,
        sha1: MediaSha1,
        size_bytes: u64,
        stamp: Option<MediaStamp>,
    },
    /// Deleted because the server deleted it.
    Removed { name: String },
}

fn size_to_sql(size_bytes: u64) -> MataResult<i64> {
    i64::try_from(size_bytes)
        .map_err(|_| MataError::InvalidInput(format!("media size {size_bytes} exceeds i64")))
}

fn bytes_len(bytes: &[u8]) -> MataResult<u64> {
    u64::try_from(bytes.len())
        .map_err(|_| MataError::InvalidInput("media size exceeds u64".to_string()))
}

fn sha1_from_sql(name: &str, raw: Vec<u8>) -> MataResult<MediaSha1> {
    raw.try_into().map_err(|raw: Vec<u8>| {
        MataError::SchemaViolation(format!(
            "media index sha1 for {name:?} has {} bytes, expected {MEDIA_SHA1_BYTES}",
            raw.len()
        ))
    })
}

fn size_from_sql(name: &str, size: i64) -> MataResult<u64> {
    u64::try_from(size)
        .map_err(|_| MataError::SchemaViolation(format!("media index size for {name:?} is {size}")))
}

pub fn entry(conn: &Connection, name: &str) -> MataResult<Option<MediaIndexEntry>> {
    let row: Option<(Vec<u8>, i64, i64, i64)> = conn
        .query_row(
            "SELECT sha1, size, mod, deleted FROM mata.media_files WHERE name = ?1",
            [name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((sha1, size, mod_secs, deleted)) = row else {
        return Ok(None);
    };
    Ok(Some(MediaIndexEntry {
        name: name.to_string(),
        sha1: sha1_from_sql(name, sha1)?,
        size_bytes: size_from_sql(name, size)?,
        mod_secs,
        deleted: deleted != 0,
    }))
}

/// Refuses a name that would land on another live entry's file, or that media sync
/// would refuse. Collision is checked first: for an NFD spelling of an existing name it
/// is the more useful answer.
pub fn check_name(conn: &Connection, name: &str) -> Result<(), MediaIndexError> {
    validate_media_filename(name)?;
    let existing: Option<String> = conn
        .query_row(
            "SELECT name FROM mata.media_files
             WHERE fold = ?1 AND name != ?2 AND deleted = 0
             ORDER BY name LIMIT 1",
            (fold_key(name), name),
            |r| r.get(0),
        )
        .optional()?;
    if let Some(existing) = existing {
        return Err(MediaIndexError::NameCollision(MediaNameCollision {
            name: name.to_string(),
            existing,
        }));
    }
    if !is_nfc(name) {
        return Err(MediaIndexError::NotNfc {
            name: name.to_string(),
        });
    }
    Ok(())
}

/// Records that `name` now holds content with `sha1`, without name checks: for files
/// already in the folder. `mod` and `lusn` move only when the entry does, so an
/// unchanged file never looks like a local change to replication.
fn upsert(
    conn: &Connection,
    name: &str,
    sha1: &MediaSha1,
    size_bytes: u64,
    mod_secs: i64,
) -> MataResult<MediaRecorded> {
    let outcome = match entry(conn, name)? {
        Some(current) if !current.deleted && current.sha1 == *sha1 => {
            assert_eq!(
                current.size_bytes, size_bytes,
                "equal SHA-1 with unequal sizes for {name:?}"
            );
            return Ok(MediaRecorded::Unchanged);
        }
        Some(current) if !current.deleted => MediaRecorded::ContentChanged {
            previous_sha1: current.sha1,
        },
        _ => MediaRecorded::Added,
    };
    let mod_secs = superseding_mod(conn, name, mod_secs)?;
    conn.execute(
        "INSERT INTO mata.media_files (name, fold, sha1, size, mod, deleted, lusn)
         VALUES (?1, ?2, ?3, ?4, ?5, 0, -1)
         ON CONFLICT (name) DO UPDATE SET
             fold = excluded.fold, sha1 = excluded.sha1, size = excluded.size,
             mod = excluded.mod, deleted = 0, lusn = -1",
        (
            name,
            fold_key(name),
            sha1.as_slice(),
            size_to_sql(size_bytes)?,
            mod_secs,
        ),
    )?;
    Ok(outcome)
}

/// Records a write of `bytes` under `name` made through Mata, refusing names that would
/// collide on disk. `stamp` is the file's right after the write; `None` means it was
/// deleted again before it could be read, which leaves it tombstoned.
pub fn record_write(
    conn: &Connection,
    name: &str,
    bytes: &[u8],
    stamp: Option<MediaStamp>,
    mod_secs: i64,
) -> Result<MediaRecorded, MediaIndexError> {
    check_name(conn, name)?;
    let sha1 = media_sha1(bytes);
    let recorded = upsert(conn, name, &sha1, bytes_len(bytes)?, mod_secs)?;
    match stamp {
        Some(stamp) => put_disk(conn, name, DiskFile { stamp, sha1 })?,
        None => {
            mark_deleted(conn, name, mod_secs)?;
        }
    }
    Ok(recorded)
}

/// The `mod` for a write replacing `name`'s entry: later than the entry it replaces even
/// within one second (`mod` has Anki's second resolution), so last-writer-wins on peers
/// keeps the replacement. Otherwise a download recorded in the same second as the edit
/// it overwrote could lose to that edit everywhere, leaving every index describing a file
/// no folder holds.
fn superseding_mod(conn: &Connection, name: &str, mod_secs: i64) -> MataResult<i64> {
    let current: Option<i64> = conn
        .query_row(
            "SELECT mod FROM mata.media_files WHERE name = ?1",
            [name],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match current {
        Some(current) if current >= mod_secs => current.checked_add(1).ok_or_else(|| {
            MataError::InvalidInput(format!("media index mod for {name:?} is at i64::MAX"))
        })?,
        _ => mod_secs,
    })
}

fn put_disk(conn: &Connection, name: &str, file: DiskFile) -> MataResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO mata.media_disk (name, len, modified, sha1) VALUES (?1, ?2, ?3, ?4)",
        (
            name,
            size_to_sql(file.stamp.len)?,
            file.stamp.modified,
            file.sha1.as_slice(),
        ),
    )?;
    Ok(())
}

fn forget_disk(conn: &Connection, name: &str) -> MataResult<()> {
    conn.execute("DELETE FROM mata.media_disk WHERE name = ?1", [name])?;
    Ok(())
}

/// Tombstones `name` and forgets it was on disk; false if no live entry had it.
pub fn mark_deleted(conn: &Connection, name: &str, mod_secs: i64) -> MataResult<bool> {
    forget_disk(conn, name)?;
    let mod_secs = superseding_mod(conn, name, mod_secs)?;
    let changed = conn.execute(
        "UPDATE mata.media_files SET deleted = 1, mod = ?2, lusn = -1
         WHERE name = ?1 AND deleted = 0",
        (name, mod_secs),
    )?;
    Ok(changed == 1)
}

pub fn collisions(conn: &Connection) -> MataResult<Vec<MediaCollisionGroup>> {
    let mut stmt = conn
        .prepare("SELECT fold, name FROM mata.media_files WHERE deleted = 0 ORDER BY fold, name")?;
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (fold, name) in rows {
        groups.entry(fold).or_default().push(name);
    }
    Ok(groups
        .into_values()
        .filter(|names| names.len() > 1)
        .map(|names| MediaCollisionGroup { names })
        .collect())
}

pub fn duplicates(conn: &Connection) -> MataResult<Vec<MediaDuplicate>> {
    let mut stmt = conn.prepare(
        "SELECT sha1, size, name FROM mata.media_files WHERE deleted = 0 ORDER BY sha1, name",
    )?;
    let rows: Vec<(Vec<u8>, i64, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mut groups: BTreeMap<MediaSha1, MediaDuplicate> = BTreeMap::new();
    for (sha1, size, name) in rows {
        let sha1 = sha1_from_sql(&name, sha1)?;
        let size_bytes = size_from_sql(&name, size)?;
        let group = groups.entry(sha1).or_insert_with(|| MediaDuplicate {
            sha1,
            size_bytes,
            names: Vec::new(),
        });
        assert_eq!(
            group.size_bytes, size_bytes,
            "equal SHA-1 with unequal sizes for {name:?}"
        );
        group.names.push(name);
    }
    Ok(groups
        .into_values()
        .filter(|group| group.names.len() > 1)
        .collect())
}

/// What this device's folder held when last looked at, by name.
pub fn disk_state(conn: &Connection) -> MataResult<BTreeMap<String, DiskFile>> {
    let mut stmt =
        conn.prepare("SELECT name, len, modified, sha1 FROM mata.media_disk ORDER BY name")?;
    let rows: Vec<(String, i64, i64, Vec<u8>)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<Result<_, _>>()?;
    rows.into_iter()
        .map(|(name, len, modified, sha1)| {
            let len = size_from_sql(&name, len)?;
            let sha1 = sha1_from_sql(&name, sha1)?;
            Ok((
                name,
                DiskFile {
                    stamp: MediaStamp { len, modified },
                    sha1,
                },
            ))
        })
        .collect()
}

/// Lists `store` and hashes every file whose stamp moved since `base`.
pub fn scan(base: BTreeMap<String, DiskFile>, store: &dyn MediaStore) -> MataResult<MediaScan> {
    let mut on_disk = BTreeMap::new();
    for (name, stamp) in store.list_media_stamped()? {
        if let Some(known) = base.get(&name)
            && known.stamp == stamp
        {
            on_disk.insert(name, *known);
            continue;
        }
        // Deleted between listing and reading: the next scan sees it gone.
        let Some(bytes) = store.get_media(&name)? else {
            continue;
        };
        // Written during the read? Then the stamp moves again and the next scan rehashes.
        on_disk.insert(
            name,
            DiskFile {
                stamp,
                sha1: media_sha1(&bytes),
            },
        );
    }
    Ok(MediaScan { base, on_disk })
}

/// Records `scan`: indexes unknown files, records files edited on this device, and
/// tombstones files this device had that are gone. A live entry this device never had
/// on disk is left alone: it is waiting for media sync, not deleted. Names already on
/// disk are indexed even if they collide (the file exists either way) and reported.
///
/// A name whose disk record moved since the scan started (written or deleted through
/// Mata meanwhile) is skipped: the scan is older news than that write.
pub fn apply_scan(
    conn: &Connection,
    scan: &MediaScan,
    mod_secs: i64,
) -> MataResult<MediaReconcileReport> {
    let tx = conn.unchecked_transaction()?;
    let current = disk_state(&tx)?;
    let mut report = MediaReconcileReport::default();
    for (name, file) in &scan.on_disk {
        let seen = scan.base.get(name);
        if current.get(name) != seen {
            continue;
        }
        let entry = entry(&tx, name)?;
        if seen.map(|s| s.sha1) == Some(file.sha1) {
            if seen.map(|s| s.stamp) != Some(file.stamp) {
                put_disk(&tx, name, *file)?;
            }
            if entry.is_none_or(|e| e.deleted || e.sha1 != file.sha1) {
                report.stale.push(name.clone());
            }
            continue;
        }
        // The folder moved away from what this device last saw: a local change, newer
        // than whatever the shared entry says.
        match upsert(&tx, name, &file.sha1, file.stamp.len, mod_secs)? {
            MediaRecorded::Added => report.added.push(name.clone()),
            MediaRecorded::ContentChanged { .. } => report.changed.push(name.clone()),
            MediaRecorded::Unchanged => {}
        }
        put_disk(&tx, name, *file)?;
    }
    for name in scan.base.keys() {
        if scan.on_disk.contains_key(name) || current.get(name) != scan.base.get(name) {
            continue;
        }
        forget_disk(&tx, name)?;
        if mark_deleted(&tx, name, mod_secs)? {
            report.removed.push(name.clone());
        }
    }
    let mut stmt = tx.prepare(
        "SELECT f.name FROM mata.media_files f
         WHERE f.deleted = 0 AND NOT EXISTS (SELECT 1 FROM mata.media_disk d WHERE d.name = f.name)
         ORDER BY f.name",
    )?;
    let unmaterialized: BTreeSet<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    report.missing = unmaterialized
        .into_iter()
        .filter(|name| !scan.on_disk.contains_key(name))
        .collect();
    report.collisions = collisions(&tx)?;
    tx.commit()?;
    Ok(report)
}

/// Brings the index in line with `store`: [`scan`] and [`apply_scan`] in one go.
/// Idempotent: a second run over an unchanged folder reports nothing new.
pub fn reconcile(
    conn: &Connection,
    store: &dyn MediaStore,
    mod_secs: i64,
) -> MataResult<MediaReconcileReport> {
    let scan = scan(disk_state(conn)?, store)?;
    apply_scan(conn, &scan, mod_secs)
}

/// Records what media sync did to the folder. A download is the server's content, so
/// it moves the shared entry only if that does not already say so; a shared entry a
/// Mata peer moved ahead of media sync stays as it is.
pub fn apply_media_sync(
    conn: &Connection,
    applied: &[MediaApplied],
    mod_secs: i64,
) -> MataResult<()> {
    let tx = conn.unchecked_transaction()?;
    for change in applied {
        match change {
            MediaApplied::Written {
                name,
                sha1,
                size_bytes,
                stamp,
            } => {
                upsert(&tx, name, sha1, *size_bytes, mod_secs)?;
                match stamp {
                    Some(stamp) => put_disk(
                        &tx,
                        name,
                        DiskFile {
                            stamp: *stamp,
                            sha1: *sha1,
                        },
                    )?,
                    None => {
                        mark_deleted(&tx, name, mod_secs)?;
                    }
                }
            }
            MediaApplied::Removed { name } => {
                mark_deleted(&tx, name, mod_secs)?;
            }
        }
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::Collection;
    use crate::format;
    use crate::media::InMemoryMediaStore;
    use crate::platform::{Clock, DeterministicClock};

    const NFC_NAME: &str = "caf\u{e9}.mp3";
    const NFD_NAME: &str = "cafe\u{301}.mp3";

    fn setup() -> MataResult<(DeterministicClock, Collection, InMemoryMediaStore)> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let col = Collection::open_in_memory(&clock)?;
        Ok((clock, col, InMemoryMediaStore::new()))
    }

    fn names(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    fn lusn(col: &Collection, name: &str) -> MataResult<i64> {
        Ok(col.anki_connection().query_row(
            "SELECT lusn FROM mata.media_files WHERE name = ?1",
            [name],
            |r| r.get(0),
        )?)
    }

    fn entry_of(col: &Collection, name: &str) -> MataResult<MediaIndexEntry> {
        col.media_entry(name)?
            .ok_or_else(|| MataError::NotFound(format!("media entry {name:?}")))
    }

    fn refused<T: std::fmt::Debug>(result: Result<T, MediaIndexError>) -> MediaIndexError {
        match result {
            Ok(value) => panic!("expected a refusal, got {value:?}"),
            Err(err) => err,
        }
    }

    #[test]
    fn fold_key_merges_case_and_normalization() {
        assert_eq!(fold_key("Dog.MP3"), fold_key("dog.mp3"));
        assert_eq!(fold_key(NFC_NAME), fold_key(NFD_NAME));
        assert_eq!(fold_key("Stra\u{df}e.png"), fold_key("STRASSE.png"));
        assert_ne!(fold_key("dog.mp3"), fold_key("dog.mp4"));
    }

    #[test]
    fn records_add_unchanged_and_content_change() -> Result<(), MediaIndexError> {
        let (mut clock, mut col, mut store) = setup()?;
        assert_eq!(
            col.store_media(&mut store, "a.mp3", b"one", &clock)?,
            MediaRecorded::Added
        );
        let first = entry_of(&col, "a.mp3")?;
        assert_eq!(first.sha1, media_sha1(b"one"));
        assert_eq!(first.size_bytes, 3);
        assert_eq!(first.mod_secs, clock.now_epoch_secs());
        assert!(!first.deleted);
        assert_eq!(lusn(&col, "a.mp3")?, -1);

        // As replication will after pushing the row.
        col.anki_connection()
            .execute("UPDATE mata.media_files SET lusn = 7", [])
            .map_err(MataError::from)?;
        clock.advance_ms(5_000);
        assert_eq!(
            col.store_media(&mut store, "a.mp3", b"one", &clock)?,
            MediaRecorded::Unchanged
        );
        assert_eq!(
            col.media_entry("a.mp3")?.map(|e| e.mod_secs),
            Some(first.mod_secs)
        );
        assert_eq!(
            lusn(&col, "a.mp3")?,
            7,
            "an unchanged file is not a local change"
        );

        clock.advance_ms(5_000);
        assert_eq!(
            col.store_media(&mut store, "a.mp3", b"two", &clock)?,
            MediaRecorded::ContentChanged {
                previous_sha1: media_sha1(b"one")
            }
        );
        let second = entry_of(&col, "a.mp3")?;
        assert_eq!(second.sha1, media_sha1(b"two"));
        assert_eq!(second.mod_secs, clock.now_epoch_secs());
        assert_eq!(lusn(&col, "a.mp3")?, -1);
        assert_eq!(store.get_media("a.mp3")?, Some(b"two".to_vec()));
        // The store write was stamped, so reconcile has nothing to rehash or report.
        assert!(col.reconcile_media_index(&store, &clock)?.is_empty());
        Ok(())
    }

    #[test]
    fn refuses_case_only_collision_without_writing() -> Result<(), MediaIndexError> {
        let (clock, mut col, mut store) = setup()?;
        col.store_media(&mut store, "Dog.mp3", b"woof", &clock)?;
        let err = refused(col.store_media(&mut store, "dog.mp3", b"other", &clock));
        let MediaIndexError::NameCollision(collision) = err else {
            panic!("expected a collision, got {err:?}");
        };
        assert_eq!(
            collision,
            MediaNameCollision {
                name: "dog.mp3".into(),
                existing: "Dog.mp3".into()
            }
        );
        assert_eq!(store.list_media()?, names(&["Dog.mp3"]));
        assert!(col.media_entry("dog.mp3")?.is_none());
        // The exact same name is a rewrite, never a collision.
        col.check_media_name("Dog.mp3")?;
        Ok(())
    }

    #[test]
    fn refuses_normalization_only_collision_and_non_nfc_names() -> Result<(), MediaIndexError> {
        let (clock, mut col, mut store) = setup()?;
        // A folder written by another app may hold the NFD spelling.
        store.put_media(NFD_NAME, b"x")?;
        let report = col.reconcile_media_index(&store, &clock)?;
        assert_eq!(report.added, names(&[NFD_NAME]));
        let err = refused(col.record_media(&store, NFC_NAME, b"y", &clock));
        assert!(
            matches!(err, MediaIndexError::NameCollision(ref c) if c.existing == NFD_NAME),
            "{err:?}"
        );

        let (clock, mut col, store) = setup()?;
        let err = refused(col.record_media(&store, NFD_NAME, b"x", &clock));
        assert!(matches!(err, MediaIndexError::NotNfc { .. }), "{err:?}");
        let err = refused(col.record_media(&store, "../x.mp3", b"x", &clock));
        assert!(
            matches!(err, MediaIndexError::Core(MataError::InvalidInput(_))),
            "{err:?}"
        );
        Ok(())
    }

    #[test]
    fn tombstones_free_the_name_and_revive_as_added() -> Result<(), MediaIndexError> {
        let (mut clock, mut col, mut store) = setup()?;
        col.store_media(&mut store, "Dog.mp3", b"woof", &clock)?;
        clock.advance_ms(1_000);
        assert!(col.remove_media(&mut store, "Dog.mp3", &clock)?);
        assert!(!col.remove_media(&mut store, "Dog.mp3", &clock)?);
        let tombstone = entry_of(&col, "Dog.mp3")?;
        assert!(tombstone.deleted);
        assert_eq!(tombstone.mod_secs, clock.now_epoch_secs());
        assert!(store.list_media()?.is_empty());

        assert_eq!(
            col.store_media(&mut store, "dog.mp3", b"woof", &clock)?,
            MediaRecorded::Added
        );
        assert_eq!(
            refused(col.store_media(&mut store, "Dog.mp3", b"w", &clock)).to_string(),
            "media file name \"Dog.mp3\" differs from existing \"dog.mp3\" only by letter case or Unicode normalization"
        );
        // Reviving a tombstone under its own name is an add, too.
        col.remove_media(&mut store, "dog.mp3", &clock)?;
        assert_eq!(
            col.store_media(&mut store, "dog.mp3", b"woof", &clock)?,
            MediaRecorded::Added
        );
        Ok(())
    }

    #[test]
    fn lists_duplicates_by_content() -> Result<(), MediaIndexError> {
        let (clock, mut col, mut store) = setup()?;
        col.store_media(&mut store, "b.png", b"same", &clock)?;
        col.store_media(&mut store, "a.png", b"same", &clock)?;
        col.store_media(&mut store, "c.png", b"different", &clock)?;
        assert_eq!(
            col.media_duplicates()?,
            vec![MediaDuplicate {
                sha1: media_sha1(b"same"),
                size_bytes: 4,
                names: names(&["a.png", "b.png"])
            }]
        );
        col.remove_media(&mut store, "a.png", &clock)?;
        assert!(col.media_duplicates()?.is_empty());
        Ok(())
    }

    #[test]
    fn reconcile_adopts_detects_edits_and_removals_idempotently() -> MataResult<()> {
        let (mut clock, mut col, mut store) = setup()?;
        store.put_media("a.mp3", b"aaaa")?;
        store.put_media("b.mp3", b"bb")?;
        let first = col.reconcile_media_index(&store, &clock)?;
        assert_eq!(first.added, names(&["a.mp3", "b.mp3"]));
        assert!(first.changed.is_empty());
        assert!(first.removed.is_empty());
        assert!(first.collisions.is_empty());
        assert!(col.reconcile_media_index(&store, &clock)?.is_empty());

        // Edited in place by another app, same size: the edit Anki never syncs.
        clock.advance_ms(1_000);
        store.put_media("a.mp3", b"AAAA")?;
        store.delete_media("b.mp3")?;
        let second = col.reconcile_media_index(&store, &clock)?;
        assert_eq!(second.changed, names(&["a.mp3"]));
        assert_eq!(second.removed, names(&["b.mp3"]));
        assert!(second.added.is_empty());
        assert_eq!(
            col.media_entry("a.mp3")?.map(|e| e.sha1),
            Some(media_sha1(b"AAAA"))
        );
        assert_eq!(col.media_entry("b.mp3")?.map(|e| e.deleted), Some(true));
        assert!(col.reconcile_media_index(&store, &clock)?.is_empty());

        // Rewriting identical bytes moves the stamp but is not a content change.
        store.put_media("a.mp3", b"AAAA")?;
        assert!(col.reconcile_media_index(&store, &clock)?.is_empty());
        Ok(())
    }

    #[test]
    fn reconcile_reports_existing_collisions() -> MataResult<()> {
        let (clock, mut col, mut store) = setup()?;
        store.put_media("Dog.mp3", b"1")?;
        store.put_media("dog.mp3", b"2")?;
        store.put_media("cat.mp3", b"3")?;
        let report = col.reconcile_media_index(&store, &clock)?;
        assert_eq!(report.added.len(), 3);
        assert_eq!(
            report.collisions,
            vec![MediaCollisionGroup {
                names: names(&["Dog.mp3", "dog.mp3"])
            }]
        );
        assert_eq!(col.media_name_collisions()?, report.collisions);
        Ok(())
    }

    #[test]
    fn index_survives_conversion_and_reopen() -> Result<(), MediaIndexError> {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test_tmp_media_index");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(MataError::from)?;
        let anki = dir.join("collection.anki2");
        let sidecar = dir.join("mata_state.db");
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut store = InMemoryMediaStore::new();
        {
            let mut col = Collection::open_files(&anki, &sidecar, &clock)?;
            col.store_media(&mut store, "a.mp3", b"a", &clock)?;
            format::convert(col.anki_connection())?;
            format::convert(col.anki_connection())?;
        }
        let mut col = Collection::open_files(&anki, &sidecar, &clock)?;
        assert_eq!(
            col.media_entry("a.mp3")?.map(|e| e.sha1),
            Some(media_sha1(b"a"))
        );
        assert!(col.reconcile_media_index(&store, &clock)?.is_empty());
        drop(col);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// A row as layer replication stores it: another device's write, not yet on this disk.
    fn replicate_row(
        col: &Collection,
        name: &str,
        bytes: &[u8],
        mod_secs: i64,
        deleted: bool,
    ) -> MataResult<()> {
        col.anki_connection().execute(
            "INSERT INTO mata.media_files (name, fold, sha1, size, mod, deleted, lusn)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 3)
             ON CONFLICT (name) DO UPDATE SET sha1 = excluded.sha1, size = excluded.size,
                 mod = excluded.mod, deleted = excluded.deleted, lusn = 3",
            (
                name,
                fold_key(name),
                media_sha1(bytes).as_slice(),
                size_to_sql(bytes_len(bytes)?)?,
                mod_secs,
                deleted,
            ),
        )?;
        Ok(())
    }

    #[test]
    fn sha1_hex_round_trips() {
        let sha1 = media_sha1(b"abc");
        let hex = media_sha1_hex(&sha1);
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(media_sha1_from_hex(&hex), Some(sha1));
        assert_eq!(media_sha1_from_hex(&hex.to_uppercase()), Some(sha1));
        assert_eq!(media_sha1_from_hex(&hex[1..]), None);
        assert_eq!(media_sha1_from_hex(&format!("{}g", &hex[1..])), None);
        assert_eq!(media_sha1_from_hex("\u{e9}"), None);
    }

    #[test]
    fn reconcile_leaves_entries_this_device_never_downloaded() -> MataResult<()> {
        let (clock, mut col, mut store) = setup()?;
        replicate_row(&col, "remote.mp3", b"r", 1, false)?;
        store.put_media("local.mp3", b"l")?;
        let report = col.reconcile_media_index(&store, &clock)?;
        assert_eq!(report.added, names(&["local.mp3"]));
        assert!(report.removed.is_empty(), "{report:?}");
        assert_eq!(report.missing, names(&["remote.mp3"]));
        let remote = entry_of(&col, "remote.mp3")?;
        assert!(!remote.deleted);
        assert_eq!(
            lusn(&col, "remote.mp3")?,
            3,
            "an undownloaded file is not a local change"
        );

        // Once downloaded and then deleted here, it is a local deletion.
        let mut applied = Vec::new();
        store.put_media("remote.mp3", b"r")?;
        applied.push(MediaApplied::Written {
            name: "remote.mp3".into(),
            sha1: media_sha1(b"r"),
            size_bytes: 1,
            stamp: store.media_stamp("remote.mp3")?,
        });
        col.apply_media_sync(&applied, &clock)?;
        assert_eq!(
            lusn(&col, "remote.mp3")?,
            3,
            "the download matched the shared entry"
        );
        let report = col.reconcile_media_index(&store, &clock)?;
        assert!(report.is_empty() && report.missing.is_empty(), "{report:?}");
        store.delete_media("remote.mp3")?;
        let report = col.reconcile_media_index(&store, &clock)?;
        assert_eq!(report.removed, names(&["remote.mp3"]));
        assert!(entry_of(&col, "remote.mp3")?.deleted);
        Ok(())
    }

    #[test]
    fn remote_edit_is_stale_until_downloaded_and_never_reverted() -> MataResult<()> {
        let (mut clock, mut col, mut store) = setup()?;
        store.put_media("a.mp3", b"old")?;
        col.reconcile_media_index(&store, &clock)?;
        // Another device edited it under the same name; this folder still has the old bytes.
        replicate_row(&col, "a.mp3", b"new", clock.now_epoch_secs() + 1, false)?;
        let report = col.reconcile_media_index(&store, &clock)?;
        assert!(report.is_empty(), "{report:?}");
        assert_eq!(report.stale, names(&["a.mp3"]));
        assert_eq!(entry_of(&col, "a.mp3")?.sha1, media_sha1(b"new"));
        assert_eq!(lusn(&col, "a.mp3")?, 3);

        // A peer's deletion is stale too: the file stays until media sync removes it.
        replicate_row(&col, "a.mp3", b"new", clock.now_epoch_secs() + 2, true)?;
        let report = col.reconcile_media_index(&store, &clock)?;
        assert_eq!(report.stale, names(&["a.mp3"]));
        assert!(entry_of(&col, "a.mp3")?.deleted);

        // Editing it here after both is the newest change.
        clock.advance_ms(10_000);
        store.put_media("a.mp3", b"mine")?;
        let report = col.reconcile_media_index(&store, &clock)?;
        assert_eq!(report.added, names(&["a.mp3"]));
        let mine = entry_of(&col, "a.mp3")?;
        assert_eq!((mine.sha1, mine.deleted), (media_sha1(b"mine"), false));
        assert_eq!(lusn(&col, "a.mp3")?, -1);
        Ok(())
    }

    #[test]
    fn scan_racing_a_write_keeps_the_write() -> Result<(), MediaIndexError> {
        let (clock, mut col, mut store) = setup()?;
        store.put_media("a.mp3", b"one")?;
        let scan = scan(col.media_disk_state()?, &store)?;
        col.store_media(&mut store, "a.mp3", b"two", &clock)?;
        col.remove_media(&mut store, "gone.mp3", &clock)?;
        let report = col.apply_media_scan(&scan, &clock)?;
        assert!(report.is_empty(), "{report:?}");
        assert_eq!(entry_of(&col, "a.mp3")?.sha1, media_sha1(b"two"));
        assert!(col.reconcile_media_index(&store, &clock)?.is_empty());
        Ok(())
    }

    #[test]
    fn a_replacement_within_the_same_second_still_supersedes() -> Result<(), MediaIndexError> {
        let (clock, mut col, mut store) = setup()?;
        let now = clock.now_epoch_secs();
        col.store_media(&mut store, "a.mp3", b"one", &clock)?;
        col.store_media(&mut store, "a.mp3", b"two", &clock)?;
        assert_eq!(entry_of(&col, "a.mp3")?.mod_secs, now + 1);
        col.remove_media(&mut store, "a.mp3", &clock)?;
        assert_eq!(entry_of(&col, "a.mp3")?.mod_secs, now + 2);
        // A peer's row from the future is superseded too.
        replicate_row(&col, "b.mp3", b"b", now + 10, false)?;
        store.put_media("b.mp3", b"mine")?;
        col.reconcile_media_index(&store, &clock)?;
        assert_eq!(entry_of(&col, "b.mp3")?.mod_secs, now + 11);
        Ok(())
    }

    #[test]
    fn media_sync_removal_tombstones_and_forgets_the_disk() -> MataResult<()> {
        let (clock, mut col, mut store) = setup()?;
        store.put_media("a.mp3", b"a")?;
        col.reconcile_media_index(&store, &clock)?;
        store.delete_media("a.mp3")?;
        col.apply_media_sync(
            &[MediaApplied::Removed {
                name: "a.mp3".into(),
            }],
            &clock,
        )?;
        assert!(entry_of(&col, "a.mp3")?.deleted);
        assert!(col.media_disk_state()?.is_empty());
        let report = col.reconcile_media_index(&store, &clock)?;
        assert!(report.is_empty() && report.missing.is_empty(), "{report:?}");
        Ok(())
    }
}
