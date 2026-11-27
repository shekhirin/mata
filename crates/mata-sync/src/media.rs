//! Server half of Media Sync (`/msync/*`) plus the zip codecs both sides use.
//!
//! The server keeps a media index (`fname -> sha1, size, usn`) beside the media
//! folder. The folder is the source of truth: other writers (the AnkiConnect
//! daemon) touch it directly, so the index is reconciled against the store
//! before it is read.

use std::collections::BTreeMap;
use std::io::{Cursor, Read, Write};
use std::path::Path;

use mata_core::{MEDIA_FILE_BYTES_MAX, MediaStore, validate_media_filename};
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use sha1::{Digest, Sha1};
use unicode_normalization::is_nfc;
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

use crate::error::{SyncError, SyncResult};
use crate::protocol::MediaChange;

/// Upstream caps one upload/download zip at 25 files (`MAX_MEDIA_FILES_IN_ZIP`).
pub const MEDIA_FILES_PER_ZIP_MAX: usize = 25;

/// Upstream stops filling an upload or download zip once it holds more than this many
/// bytes (`MEDIA_SYNC_TARGET_ZIP_BYTES`): the server answers a download with only the
/// leading files that fit, and the client sends the rest in later requests.
pub const MEDIA_ZIP_TARGET_BYTES: usize = 2_621_440;

/// Upstream returns at most 1000 entries per `mediaChanges` call.
pub const MEDIA_CHANGES_PER_CALL_MAX: usize = 1000;

/// Upstream reads at most 50 KiB of a zip's `_meta` entry.
pub const MEDIA_ZIP_META_BYTES_MAX: usize = 50 * 1024;

/// Zip entry holding the filename mapping.
const META_ENTRY: &str = "_meta";

pub fn sha1_hex(data: &[u8]) -> String {
    let digest = Sha1::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// One change carried by an upload zip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadedChange {
    AddOrReplace { fname: String, data: Vec<u8> },
    Delete { fname: String },
}

impl UploadedChange {
    pub fn fname(&self) -> &str {
        match self {
            Self::AddOrReplace { fname, .. } | Self::Delete { fname } => fname,
        }
    }
}

/// Validates a media filename the way upstream's server does (NFC, no path
/// separators, length bound) on top of Mata's store rules.
pub fn validate_sync_media_filename(fname: &str) -> SyncResult<()> {
    validate_media_filename(fname).map_err(SyncError::from_peer_data)?;
    if !is_nfc(fname) {
        return Err(SyncError::BadRequest(format!(
            "media filename is not NFC-normalized: {fname}"
        )));
    }
    if fname.contains(['/', '\\']) {
        return Err(SyncError::BadRequest(format!(
            "media filename contains a path separator: {fname}"
        )));
    }
    Ok(())
}

/// Server-side media index stored in its own SQLite file (`media.db`), never
/// inside the Anki collection.
pub struct MediaIndex {
    conn: Connection,
}

impl MediaIndex {
    pub fn open(path: &Path) -> SyncResult<Self> {
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> SyncResult<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> SyncResult<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS media (
                 fname TEXT NOT NULL PRIMARY KEY,
                 sha1 TEXT NOT NULL,
                 size INTEGER NOT NULL,
                 usn INTEGER NOT NULL
             ) STRICT;
             CREATE INDEX IF NOT EXISTS ix_media_usn ON media (usn);
             CREATE TABLE IF NOT EXISTS meta (
                 id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
                 last_usn INTEGER NOT NULL
             ) STRICT;
             INSERT OR IGNORE INTO meta (id, last_usn) VALUES (1, 0);",
        )?;
        Ok(Self { conn })
    }

    pub fn last_usn(&self) -> SyncResult<i64> {
        Ok(self
            .conn
            .query_row("SELECT last_usn FROM meta WHERE id = 1", [], |r| r.get(0))?)
    }

    pub fn nonempty_count(&self) -> SyncResult<u64> {
        let count: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM media WHERE size > 0", [], |r| {
                    r.get(0)
                })?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    fn entry_sha1(tx: &rusqlite::Transaction<'_>, fname: &str) -> SyncResult<Option<String>> {
        Ok(tx
            .query_row(
                "SELECT sha1 FROM media WHERE fname = ?1 AND size > 0",
                [fname],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn bump_usn(tx: &rusqlite::Transaction<'_>) -> SyncResult<i64> {
        tx.execute("UPDATE meta SET last_usn = last_usn + 1 WHERE id = 1", [])?;
        Ok(tx.query_row("SELECT last_usn FROM meta WHERE id = 1", [], |r| r.get(0))?)
    }

    fn set_entry(
        tx: &rusqlite::Transaction<'_>,
        fname: &str,
        sha1: &str,
        size: usize,
    ) -> SyncResult<()> {
        let usn = Self::bump_usn(tx)?;
        let size = i64::try_from(size).map_err(|e| SyncError::Internal(e.to_string()))?;
        tx.execute(
            "INSERT OR REPLACE INTO media (fname, sha1, size, usn) VALUES (?1, ?2, ?3, ?4)",
            (fname, sha1, size, usn),
        )?;
        Ok(())
    }

    fn mark_deleted(tx: &rusqlite::Transaction<'_>, fname: &str) -> SyncResult<()> {
        let usn = Self::bump_usn(tx)?;
        tx.execute(
            "UPDATE media SET sha1 = '', size = 0, usn = ?2 WHERE fname = ?1",
            (fname, usn),
        )?;
        Ok(())
    }

    /// Brings the index in line with the media store: new or modified files get
    /// a fresh usn, files that disappeared become deletions.
    pub fn reconcile(&mut self, store: &dyn MediaStore) -> SyncResult<()> {
        let mut on_disk = BTreeMap::new();
        for fname in store.list_media()? {
            if let Some(bytes) = store.get_media(&fname)? {
                on_disk.insert(fname, (sha1_hex(&bytes), bytes.len()));
            }
        }
        let tx = self.conn.transaction()?;
        let indexed: BTreeMap<String, String> = {
            let mut stmt = tx.prepare("SELECT fname, sha1 FROM media WHERE size > 0")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        for (fname, (sha1, size)) in &on_disk {
            if indexed.get(fname) != Some(sha1) {
                Self::set_entry(&tx, fname, sha1, *size)?;
            }
        }
        for fname in indexed.keys() {
            if !on_disk.contains_key(fname) {
                Self::mark_deleted(&tx, fname)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn changes_since(&self, last_usn: i64) -> SyncResult<Vec<MediaChange>> {
        let mut stmt = self.conn.prepare(
            "SELECT fname, usn, sha1 FROM media WHERE usn > ?1 ORDER BY usn ASC LIMIT ?2",
        )?;
        let limit = i64::try_from(MEDIA_CHANGES_PER_CALL_MAX).unwrap_or(i64::MAX);
        let rows = stmt.query_map((last_usn, limit), |r| {
            Ok(MediaChange(r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Applies uploaded changes to the store and the index. Returns the number
    /// of processed entries and the resulting usn.
    pub fn apply_upload(
        &mut self,
        store: &mut dyn MediaStore,
        changes: &[UploadedChange],
    ) -> SyncResult<(u64, i64)> {
        let tx = self.conn.transaction()?;
        let mut processed = 0u64;
        for change in changes {
            match change {
                UploadedChange::AddOrReplace { fname, data } => {
                    let sha1 = sha1_hex(data);
                    if Self::entry_sha1(&tx, fname)?.as_deref() != Some(sha1.as_str()) {
                        store
                            .put_media(fname, data)
                            .map_err(SyncError::from_peer_data)?;
                        Self::set_entry(&tx, fname, &sha1, data.len())?;
                    }
                }
                UploadedChange::Delete { fname } => {
                    if Self::entry_sha1(&tx, fname)?.is_some() {
                        store.delete_media(fname)?;
                        Self::mark_deleted(&tx, fname)?;
                    }
                }
            }
            processed += 1;
        }
        let usn = tx.query_row("SELECT last_usn FROM meta WHERE id = 1", [], |r| r.get(0))?;
        tx.commit()?;
        Ok((processed, usn))
    }
}

/// Builds an upstream-format download zip: entries `0..n` plus a `_meta` map of
/// `{"<entry>": "<fname>"}`.
pub fn zip_files_for_download(files: &[(String, Vec<u8>)]) -> SyncResult<Vec<u8>> {
    let mut meta = serde_json::Map::new();
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (idx, (fname, data)) in files.iter().enumerate() {
        let entry = idx.to_string();
        zip.start_file(entry.as_str(), options).map_err(zip_err)?;
        zip.write_all(data)
            .map_err(|e| SyncError::Internal(e.to_string()))?;
        meta.insert(entry, Value::String(fname.clone()));
    }
    zip.start_file(META_ENTRY, options).map_err(zip_err)?;
    zip.write_all(&serde_json::to_vec(&meta).map_err(|e| SyncError::Internal(e.to_string()))?)
        .map_err(|e| SyncError::Internal(e.to_string()))?;
    Ok(zip.finish().map_err(zip_err)?.into_inner())
}

/// Builds an upstream-format upload zip: `_meta` is `[[fname, entry|null], ...]`.
pub fn zip_files_for_upload(changes: &[UploadedChange]) -> SyncResult<Vec<u8>> {
    let mut meta = Vec::with_capacity(changes.len());
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    for (idx, change) in changes.iter().enumerate() {
        match change {
            UploadedChange::AddOrReplace { fname, data } => {
                let entry = idx.to_string();
                zip.start_file(entry.as_str(), options).map_err(zip_err)?;
                zip.write_all(data)
                    .map_err(|e| SyncError::Internal(e.to_string()))?;
                meta.push(Value::Array(vec![
                    Value::String(fname.clone()),
                    Value::String(entry),
                ]));
            }
            UploadedChange::Delete { fname } => {
                meta.push(Value::Array(vec![
                    Value::String(fname.clone()),
                    Value::Null,
                ]));
            }
        }
    }
    zip.start_file(META_ENTRY, options).map_err(zip_err)?;
    zip.write_all(&serde_json::to_vec(&meta).map_err(|e| SyncError::Internal(e.to_string()))?)
        .map_err(|e| SyncError::Internal(e.to_string()))?;
    Ok(zip.finish().map_err(zip_err)?.into_inner())
}

fn zip_err(err: zip::result::ZipError) -> SyncError {
    SyncError::BadRequest(format!("zip: {err}"))
}

fn read_entry(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    limit: usize,
) -> SyncResult<Vec<u8>> {
    let file = archive.by_name(name).map_err(zip_err)?;
    let mut data = Vec::new();
    // Never trust the size declared in the zip header.
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    file.take(cap)
        .read_to_end(&mut data)
        .map_err(|e| SyncError::BadRequest(format!("zip entry {name}: {e}")))?;
    if data.len() > limit {
        return Err(SyncError::PayloadTooLarge { limit });
    }
    Ok(data)
}

/// `(fname, Some(entry))` for additions, `(fname, None)` for deletions.
type MetaEntry = (String, Option<String>);

/// Accepts every `_meta` spelling seen in the wild: upstream's
/// `[[fname, entry|null]]`, `{"entry": "fname"}`, and object lists naming
/// the entry as `zip_name`, `idx`, `key` or `zip_index`.
fn parse_upload_meta(meta: &Value) -> SyncResult<Vec<MetaEntry>> {
    let bad = |what: &str| SyncError::BadRequest(format!("malformed _meta: {what}"));
    let entry_name = |v: &Value| -> Option<Option<String>> {
        match v {
            Value::Null => Some(None),
            // Older clients and AnkiDroid send "" instead of null for deletions.
            Value::String(s) if s.is_empty() => Some(None),
            Value::String(s) => Some(Some(s.clone())),
            Value::Number(n) => n.as_u64().map(|n| Some(n.to_string())),
            _ => None,
        }
    };
    match meta {
        Value::Object(map) => map
            .iter()
            .map(|(entry, fname)| {
                let fname = fname
                    .as_str()
                    .ok_or_else(|| bad("filename must be a string"))?;
                Ok((fname.to_string(), Some(entry.clone())))
            })
            .collect(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Array(pair) if !pair.is_empty() => {
                    let fname = pair[0]
                        .as_str()
                        .ok_or_else(|| bad("filename must be a string"))?;
                    let entry = match pair.get(1) {
                        None => None,
                        Some(v) => entry_name(v).ok_or_else(|| bad("bad zip entry name"))?,
                    };
                    Ok((fname.to_string(), entry))
                }
                Value::Object(obj) => {
                    let fname = obj
                        .get("name")
                        .or_else(|| obj.get("fname"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad("entry without filename"))?;
                    let entry = ["zip_name", "idx", "key", "zip_index"]
                        .iter()
                        .find_map(|k| obj.get(*k))
                        .map_or(Some(None), entry_name)
                        .ok_or_else(|| bad("bad zip entry name"))?;
                    Ok((fname.to_string(), entry))
                }
                _ => Err(bad("entries must be arrays or objects")),
            })
            .collect(),
        _ => Err(bad("must be an array or object")),
    }
}

/// Parses and validates an upload zip (upstream `unzip_and_validate_files`).
pub fn unzip_uploaded_changes(zip_bytes: &[u8]) -> SyncResult<Vec<UploadedChange>> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).map_err(zip_err)?;
    let meta_bytes = read_entry(&mut archive, META_ENTRY, MEDIA_ZIP_META_BYTES_MAX)?;
    let meta: Value = serde_json::from_slice(&meta_bytes)?;
    let entries = parse_upload_meta(&meta)?;
    if entries.len() > MEDIA_FILES_PER_ZIP_MAX {
        return Err(SyncError::BadRequest(format!(
            "zip lists {} files; at most {MEDIA_FILES_PER_ZIP_MAX} are allowed",
            entries.len()
        )));
    }
    let mut changes = Vec::with_capacity(entries.len());
    for (fname, entry) in entries {
        validate_sync_media_filename(&fname)?;
        changes.push(match entry {
            None => UploadedChange::Delete { fname },
            Some(entry) => {
                let data = read_entry(&mut archive, &entry, MEDIA_FILE_BYTES_MAX)?;
                if data.is_empty() {
                    return Err(SyncError::BadRequest(format!(
                        "zip entry for {fname} is empty"
                    )));
                }
                UploadedChange::AddOrReplace { fname, data }
            }
        });
    }
    Ok(changes)
}

/// Parses a download zip into `fname -> bytes`.
pub fn unzip_downloaded_files(zip_bytes: &[u8]) -> SyncResult<Vec<(String, Vec<u8>)>> {
    let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).map_err(zip_err)?;
    let meta_bytes = read_entry(&mut archive, META_ENTRY, MEDIA_ZIP_META_BYTES_MAX)?;
    let meta: BTreeMap<String, String> = serde_json::from_slice(&meta_bytes)?;
    let mut out = Vec::with_capacity(meta.len());
    for (entry, fname) in meta {
        validate_sync_media_filename(&fname)?;
        let data = read_entry(&mut archive, &entry, MEDIA_FILE_BYTES_MAX)?;
        out.push((fname, data));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use mata_core::InMemoryMediaStore;

    use super::*;

    #[test]
    fn upload_roundtrip_reconcile_and_delete() -> SyncResult<()> {
        let mut index = MediaIndex::open_in_memory()?;
        let mut store = InMemoryMediaStore::new();
        let zip = zip_files_for_upload(&[UploadedChange::AddOrReplace {
            fname: "a.mp3".to_string(),
            data: b"aaa".to_vec(),
        }])?;
        let changes = unzip_uploaded_changes(&zip)?;
        assert_eq!(index.apply_upload(&mut store, &changes)?, (1, 1));
        // Identical re-upload does not bump the usn.
        assert_eq!(index.apply_upload(&mut store, &changes)?, (1, 1));

        store.put_media("b.png", b"bbb")?;
        index.reconcile(&store)?;
        assert_eq!(index.last_usn()?, 2);
        assert_eq!(index.nonempty_count()?, 2);

        store.delete_media("a.mp3")?;
        index.reconcile(&store)?;
        let changes = index.changes_since(2)?;
        assert_eq!(
            changes,
            vec![MediaChange("a.mp3".to_string(), 3, String::new())]
        );
        Ok(())
    }

    #[test]
    fn rejects_traversal_and_missing_meta() {
        let zip = zip_files_for_upload(&[UploadedChange::AddOrReplace {
            fname: "../../x.mp3".to_string(),
            data: b"x".to_vec(),
        }]);
        assert!(zip.is_ok_and(|z| unzip_uploaded_changes(&z).is_err()));
        assert!(unzip_uploaded_changes(b"not a zip").is_err());
    }

    #[test]
    fn download_zip_roundtrip() -> SyncResult<()> {
        let files = vec![
            ("a.mp3".to_string(), b"1".to_vec()),
            ("b.png".to_string(), b"22".to_vec()),
        ];
        let zip = zip_files_for_download(&files)?;
        let mut back = unzip_downloaded_files(&zip)?;
        back.sort();
        assert_eq!(back, files);
        Ok(())
    }
}
