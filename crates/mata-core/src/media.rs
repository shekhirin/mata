use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::error::{MataError, MataResult};

/// Maximum byte size permitted for a single media asset (100 MiB AnkiWeb limit).
pub const MEDIA_FILE_BYTES_MAX: usize = 100 * 1024 * 1024;

/// Maximum UTF-8 byte length permitted for a media filename.
pub const MEDIA_FILENAME_BYTES_MAX: usize = 255;

const TEMP_STAGING_PREFIX: &str = ".mata_tmp.";

/// Validates that a media filename is safe, non-empty, and free of path traversal.
pub fn validate_media_filename(filename: &str) -> MataResult<()> {
    if filename.trim().is_empty() {
        return Err(MataError::InvalidInput(
            "media filename cannot be empty".to_string(),
        ));
    }
    if filename.len() > MEDIA_FILENAME_BYTES_MAX {
        return Err(MataError::BoundExceeded {
            name: "media_filename_bytes",
            limit: MEDIA_FILENAME_BYTES_MAX,
        });
    }
    if filename == "." || filename == ".." {
        return Err(MataError::InvalidInput(format!(
            "invalid media filename '{filename}'"
        )));
    }
    if filename.starts_with(TEMP_STAGING_PREFIX) {
        return Err(MataError::InvalidInput(format!(
            "reserved staging prefix in media filename '{filename}'"
        )));
    }
    if filename.contains('\0')
        || filename.contains('/')
        || filename.contains('\\')
        || filename.chars().any(char::is_control)
    {
        return Err(MataError::InvalidInput(format!(
            "unsafe characters or path separators in media filename '{filename}'"
        )));
    }
    Ok(())
}

/// What identifies a media file's contents without reading it: its size and last
/// modification (nanoseconds since the epoch on disk, a write counter in memory). Any
/// write changes it, so media sync rehashes only files whose stamp moved — upstream
/// Anki likewise finds local media changes by modification time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MediaStamp {
    pub len: u64,
    pub modified: i64,
}

/// Abstract media storage backend enabling deterministic in-memory simulation
/// alongside filesystem-backed Anki `collection.media` directories.
pub trait MediaStore {
    fn put_media(&mut self, filename: &str, bytes: &[u8]) -> MataResult<()>;
    fn get_media(&self, filename: &str) -> MataResult<Option<Vec<u8>>>;
    fn list_media(&self) -> MataResult<Vec<String>>;
    fn delete_media(&mut self, filename: &str) -> MataResult<bool>;

    /// Every file with its stamp, sorted by name; reads directory metadata only.
    fn list_media_stamped(&self) -> MataResult<Vec<(String, MediaStamp)>>;

    /// One file's stamp, or `None` if it is absent.
    fn media_stamp(&self, filename: &str) -> MataResult<Option<MediaStamp>>;
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InMemoryMediaStore {
    files: BTreeMap<String, Vec<u8>>,
    /// Write counter per file: the in-memory stand-in for a modification time.
    versions: BTreeMap<String, i64>,
    writes: i64,
}

impl InMemoryMediaStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Replaces a file's bytes with as many others without moving its stamp, as a copy
    /// that preserves modification times does. Simulations use it to prove that a scan
    /// which trusts stamps is caught when it misses an edit.
    pub fn overwrite_keeping_stamp(&mut self, filename: &str, bytes: &[u8]) -> MataResult<()> {
        validate_media_filename(filename)?;
        let Some(file) = self.files.get_mut(filename) else {
            return Err(MataError::NotFound(format!("media file '{filename}'")));
        };
        if file.len() != bytes.len() {
            return Err(MataError::InvalidInput(format!(
                "overwriting '{filename}' in place needs {} bytes, got {}",
                file.len(),
                bytes.len()
            )));
        }
        file.copy_from_slice(bytes);
        Ok(())
    }

    fn stamp_of(&self, name: &str) -> MataResult<MediaStamp> {
        let (Some(bytes), Some(&modified)) = (self.files.get(name), self.versions.get(name)) else {
            unreachable!("every stored file has a version");
        };
        let len = u64::try_from(bytes.len()).map_err(|_| MataError::BoundExceeded {
            name: "media_file_bytes",
            limit: MEDIA_FILE_BYTES_MAX,
        })?;
        Ok(MediaStamp { len, modified })
    }
}

impl MediaStore for InMemoryMediaStore {
    fn put_media(&mut self, filename: &str, bytes: &[u8]) -> MataResult<()> {
        validate_media_filename(filename)?;
        if bytes.len() > MEDIA_FILE_BYTES_MAX {
            return Err(MataError::BoundExceeded {
                name: "media_file_bytes",
                limit: MEDIA_FILE_BYTES_MAX,
            });
        }
        self.files.insert(filename.to_string(), bytes.to_vec());
        self.writes += 1;
        self.versions.insert(filename.to_string(), self.writes);
        Ok(())
    }

    fn get_media(&self, filename: &str) -> MataResult<Option<Vec<u8>>> {
        validate_media_filename(filename)?;
        Ok(self.files.get(filename).cloned())
    }

    fn list_media(&self) -> MataResult<Vec<String>> {
        Ok(self.files.keys().cloned().collect())
    }

    fn delete_media(&mut self, filename: &str) -> MataResult<bool> {
        validate_media_filename(filename)?;
        self.versions.remove(filename);
        Ok(self.files.remove(filename).is_some())
    }

    fn list_media_stamped(&self) -> MataResult<Vec<(String, MediaStamp)>> {
        self.files
            .keys()
            .map(|name| Ok((name.clone(), self.stamp_of(name)?)))
            .collect()
    }

    fn media_stamp(&self, filename: &str) -> MataResult<Option<MediaStamp>> {
        validate_media_filename(filename)?;
        if !self.files.contains_key(filename) {
            return Ok(None);
        }
        Ok(Some(self.stamp_of(filename)?))
    }
}

#[derive(Debug, Clone)]
pub struct FsMediaStore {
    root: PathBuf,
    /// Distinguishes this handle's staging files from other handles on the same folder
    /// (e.g. a background media sync next to the collection's own store); `write_seq`
    /// alone is only unique per handle.
    staging_tag: String,
    write_seq: u64,
}

impl FsMediaStore {
    pub fn open_dir(root: impl AsRef<Path>) -> MataResult<Self> {
        Self::open_dir_tagged(root, "")
    }

    /// Opens a second handle on a folder another handle may be writing concurrently;
    /// `tag` must differ between handles that write at the same time.
    pub fn open_dir_tagged(root: impl AsRef<Path>, tag: &str) -> MataResult<Self> {
        assert!(
            tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
            "staging tag must be a plain file-name fragment"
        );
        let root_ref = root.as_ref();
        fs::create_dir_all(root_ref)?;
        let canonical = fs::canonicalize(root_ref)?;
        Ok(Self {
            root: canonical,
            staging_tag: tag.to_string(),
            write_seq: 0,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn resolve_entry_path(&self, filename: &str) -> MataResult<PathBuf> {
        validate_media_filename(filename)?;
        let path = self.root.join(filename);
        assert_eq!(
            path.parent(),
            Some(self.root.as_path()),
            "resolved media path must remain directly inside media root"
        );
        Ok(path)
    }
}

impl MediaStore for FsMediaStore {
    fn put_media(&mut self, filename: &str, bytes: &[u8]) -> MataResult<()> {
        let target_path = self.resolve_entry_path(filename)?;
        if bytes.len() > MEDIA_FILE_BYTES_MAX {
            return Err(MataError::BoundExceeded {
                name: "media_file_bytes",
                limit: MEDIA_FILE_BYTES_MAX,
            });
        }

        self.write_seq = self.write_seq.wrapping_add(1);
        let staging_name = format!(
            "{TEMP_STAGING_PREFIX}{}{}",
            self.staging_tag, self.write_seq
        );
        let staging_path = self.root.join(staging_name);

        let write_result = (|| -> MataResult<()> {
            let mut file = fs::File::create(&staging_path)?;
            file.write_all(bytes)?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _cleanup = fs::remove_file(&staging_path);
            return Err(err);
        }

        if let Err(err) = fs::rename(&staging_path, &target_path) {
            let _cleanup = fs::remove_file(&staging_path);
            return Err(MataError::Io(err));
        }

        Ok(())
    }

    fn get_media(&self, filename: &str) -> MataResult<Option<Vec<u8>>> {
        let target_path = self.resolve_entry_path(filename)?;
        match fs::read(&target_path) {
            Ok(bytes) => {
                if bytes.len() > MEDIA_FILE_BYTES_MAX {
                    return Err(MataError::BoundExceeded {
                        name: "media_file_bytes",
                        limit: MEDIA_FILE_BYTES_MAX,
                    });
                }
                Ok(Some(bytes))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(MataError::Io(err)),
        }
    }

    fn list_media(&self) -> MataResult<Vec<String>> {
        let mut names = Vec::new();
        for entry_res in fs::read_dir(&self.root)? {
            let entry = entry_res?;
            let file_type = entry.file_type()?;
            if !file_type.is_file() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with(TEMP_STAGING_PREFIX) {
                continue;
            }
            names.push(name);
        }
        names.sort();
        Ok(names)
    }

    fn delete_media(&mut self, filename: &str) -> MataResult<bool> {
        let target_path = self.resolve_entry_path(filename)?;
        match fs::remove_file(&target_path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(MataError::Io(err)),
        }
    }

    fn list_media_stamped(&self) -> MataResult<Vec<(String, MediaStamp)>> {
        let mut out = Vec::new();
        for entry_res in fs::read_dir(&self.root)? {
            let entry = entry_res?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with(TEMP_STAGING_PREFIX) {
                continue;
            }
            out.push((name, stamp_of(&entry.metadata()?)?));
        }
        out.sort();
        Ok(out)
    }

    fn media_stamp(&self, filename: &str) -> MataResult<Option<MediaStamp>> {
        let target_path = self.resolve_entry_path(filename)?;
        match fs::metadata(&target_path) {
            Ok(meta) if meta.is_file() => Ok(Some(stamp_of(&meta)?)),
            Ok(_) => Ok(None),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(MataError::Io(err)),
        }
    }
}

fn stamp_of(meta: &fs::Metadata) -> MataResult<MediaStamp> {
    let modified = meta.modified()?;
    // Nanoseconds either side of the epoch; i64 spans years 1678..2262.
    let nanos = match modified.duration_since(std::time::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_nanos()),
        Err(before) => i64::try_from(before.duration().as_nanos()).map(|n| -n),
    }
    .map_err(|_| MataError::InvalidInput("media file time outside 1678..2262".to_string()))?;
    Ok(MediaStamp {
        len: meta.len(),
        modified: nanos,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_media_store_roundtrip_and_sorted_listing() -> MataResult<()> {
        let mut store = InMemoryMediaStore::new();
        store.put_media("z.png", b"png-bytes")?;
        store.put_media("a.mp3", b"mp3-bytes")?;

        assert_eq!(store.list_media()?, vec!["a.mp3", "z.png"]);
        assert_eq!(store.get_media("a.mp3")?, Some(b"mp3-bytes".to_vec()));
        assert_eq!(store.get_media("missing.jpg")?, None);
        assert!(store.delete_media("a.mp3")?);
        assert!(!store.delete_media("a.mp3")?);
        assert_eq!(store.list_media()?, vec!["z.png"]);
        Ok(())
    }

    #[test]
    fn rejects_path_traversal_and_unsafe_filenames() {
        let mut store = InMemoryMediaStore::new();
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../evil.png",
            "dir/file.png",
            "dir\\file.png",
            "a\0b",
        ] {
            let res = store.put_media(bad, b"data");
            assert!(
                matches!(res, Err(MataError::InvalidInput(_))),
                "expected InvalidInput for {bad:?}, got {res:?}"
            );
        }
    }

    #[test]
    fn fs_media_store_atomic_roundtrip() -> MataResult<()> {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test_tmp_fs_media");
        let _ = fs::remove_dir_all(&dir);
        let mut store = FsMediaStore::open_dir(&dir)?;

        store.put_media("b.jpg", b"jpeg")?;
        store.put_media("a.mp3", b"audio")?;
        store.put_media("b.jpg", b"jpeg-updated")?;

        assert_eq!(store.list_media()?, vec!["a.mp3", "b.jpg"]);
        assert_eq!(store.get_media("b.jpg")?, Some(b"jpeg-updated".to_vec()));
        assert!(store.delete_media("a.mp3")?);
        assert!(!store.delete_media("a.mp3")?);
        assert_eq!(store.list_media()?, vec!["b.jpg"]);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn fs_media_stamps_move_on_every_write() -> MataResult<()> {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test_tmp_fs_media_stamps");
        let _ = fs::remove_dir_all(&dir);
        let mut store = FsMediaStore::open_dir(&dir)?;
        store.put_media("a.mp3", b"aaaa")?;
        store.put_media("b.mp3", b"bb")?;
        let listed = store.list_media_stamped()?;
        assert_eq!(
            listed.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            ["a.mp3", "b.mp3"]
        );
        let before = store.media_stamp("a.mp3")?;
        assert_eq!(before, Some(listed[0].1));
        assert_eq!(before.map(|s| s.len), Some(4));
        // Same size, new contents: the stamp must still change.
        store.put_media("a.mp3", b"AAAA")?;
        assert_ne!(store.media_stamp("a.mp3")?, before);
        store.delete_media("a.mp3")?;
        assert_eq!(store.media_stamp("a.mp3")?, None);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
