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
//! `media_files` is user data meant to travel between Mata devices: rows are keyed by
//! the Anki file name, which media sync already treats as the file's identity on every
//! device, carry `mod` for last-writer-wins and `lusn` (-1 after any local write) for
//! layer replication, and are tombstoned rather than deleted. `media_stamps` is
//! device-local (file stamps mean nothing on another disk) and only saves rehashing
//! files whose stamp has not moved; it must never be synced.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension};
use sha1::{Digest, Sha1};
use thiserror::Error;
use unicase::UniCase;
use unicode_normalization::{UnicodeNormalization, is_nfc};

use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::media::{MediaStamp, MediaStore, validate_media_filename};

pub const COMPONENT: Component = Component {
    name: "media",
    migrations: &[MIGRATION_1],
    triggers: "",
    // Not replicated yet: `reconcile` treats an entry whose file is not in this
    // device's folder as deleted, and a hash differing from the local file as a local
    // edit. A row replicated ahead of media sync would therefore tombstone the file on
    // every device or re-upload the stale copy. Replication needs reconcile to know
    // which rows this device has materialized first.
    synced: &[],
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

/// Length of a SHA-1 digest, the checksum Anki media sync carries for every file.
pub const MEDIA_SHA1_BYTES: usize = 20;

pub type MediaSha1 = [u8; MEDIA_SHA1_BYTES];

pub fn media_sha1(bytes: &[u8]) -> MediaSha1 {
    Sha1::digest(bytes).into()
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
    /// Files whose content changed under the same name.
    pub changed: Vec<String>,
    /// Indexed files no longer in the folder; now tombstoned.
    pub removed: Vec<String>,
    /// Names already present that collide with each other.
    pub collisions: Vec<MediaCollisionGroup>,
}

impl MediaReconcileReport {
    /// True when the folder matched the index (collisions are standing state, not news).
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.changed.is_empty() && self.removed.is_empty()
    }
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
/// collide on disk.
pub fn record(
    conn: &Connection,
    name: &str,
    bytes: &[u8],
    mod_secs: i64,
) -> Result<MediaRecorded, MediaIndexError> {
    check_name(conn, name)?;
    Ok(upsert(
        conn,
        name,
        &media_sha1(bytes),
        bytes_len(bytes)?,
        mod_secs,
    )?)
}

pub(crate) fn put_stamp(conn: &Connection, name: &str, stamp: MediaStamp) -> MataResult<()> {
    conn.execute(
        "INSERT OR REPLACE INTO mata.media_stamps (name, len, modified) VALUES (?1, ?2, ?3)",
        (name, size_to_sql(stamp.len)?, stamp.modified),
    )?;
    Ok(())
}

/// Tombstones `name`; false if no live entry had it.
pub fn mark_deleted(conn: &Connection, name: &str, mod_secs: i64) -> MataResult<bool> {
    conn.execute("DELETE FROM mata.media_stamps WHERE name = ?1", [name])?;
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

fn load_stamps(conn: &Connection) -> MataResult<BTreeMap<String, MediaStamp>> {
    let mut stmt = conn.prepare("SELECT name, len, modified FROM mata.media_stamps")?;
    let rows: Vec<(String, i64, i64)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    rows.into_iter()
        .map(|(name, len, modified)| {
            let len = size_from_sql(&name, len)?;
            Ok((name, MediaStamp { len, modified }))
        })
        .collect()
}

/// Brings the index in line with `store`: indexes unknown files, rehashes files whose
/// stamp moved, and tombstones entries whose file is gone. Names already on disk are
/// indexed even if they collide (the file exists either way) and reported instead.
/// Idempotent: a second run over an unchanged folder reports nothing.
pub fn reconcile(
    conn: &Connection,
    store: &dyn MediaStore,
    mod_secs: i64,
) -> MataResult<MediaReconcileReport> {
    let tx = conn.unchecked_transaction()?;
    let live: BTreeSet<String> = {
        let mut stmt = tx.prepare("SELECT name FROM mata.media_files WHERE deleted = 0")?;
        stmt.query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?
    };
    let stamps = load_stamps(&tx)?;
    let mut report = MediaReconcileReport::default();
    let mut present = BTreeSet::new();
    for (name, stamp) in store.list_media_stamped()? {
        if live.contains(&name) && stamps.get(&name) == Some(&stamp) {
            present.insert(name);
            continue;
        }
        // Deleted between listing and reading: the next reconcile sees it gone.
        let Some(bytes) = store.get_media(&name)? else {
            continue;
        };
        match upsert(
            &tx,
            &name,
            &media_sha1(&bytes),
            bytes_len(&bytes)?,
            mod_secs,
        )? {
            MediaRecorded::Added => report.added.push(name.clone()),
            MediaRecorded::ContentChanged { .. } => report.changed.push(name.clone()),
            MediaRecorded::Unchanged => {}
        }
        // Written during the read? Then the stamp moves again and the next run rehashes.
        put_stamp(&tx, &name, stamp)?;
        present.insert(name);
    }
    for name in live.difference(&present) {
        assert!(
            mark_deleted(&tx, name, mod_secs)?,
            "live entry {name:?} vanished mid-reconcile"
        );
        report.removed.push(name.clone());
    }
    report.collisions = collisions(&tx)?;
    tx.commit()?;
    Ok(report)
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
        let err = refused(col.record_media(NFC_NAME, b"y", &clock));
        assert!(
            matches!(err, MediaIndexError::NameCollision(ref c) if c.existing == NFD_NAME),
            "{err:?}"
        );

        let (clock, mut col, _) = setup()?;
        let err = refused(col.record_media(NFD_NAME, b"x", &clock));
        assert!(matches!(err, MediaIndexError::NotNfc { .. }), "{err:?}");
        let err = refused(col.record_media("../x.mp3", b"x", &clock));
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
}
