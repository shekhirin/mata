use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Write};

use prost::Message;
use rusqlite::Connection;
use serde_json::{Map, Value};
use sha1::{Digest, Sha1};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::collection::{CardRecord, Collection, read_sort_field, validate_card_state};
use crate::error::{MataError, MataResult};
use crate::format::upstream::{
    IncomingNote, PackageFields, UpstreamCollision, UpstreamFieldReport, UpstreamImport,
    import_note, package_source,
};
use crate::import_merge::merge_package_objects;
use crate::media::{MediaStore, validate_media_filename};
use crate::platform::Clock;
use crate::schema::sanity_check_conn;
use crate::schema11::{
    NotetypeRows, deck_config_from_schema11, deck_config_to_schema11, deck_from_schema11,
    deck_to_schema11, notetype_from_schema11, notetype_to_schema11,
};
use crate::sync_support::export_sqlite_bytes;
use crate::sync_support::extract_changes_since_usn;
use crate::sync_support::{
    SyncDeckConfigRow, SyncDeckRow, SyncFieldRow, SyncNotetypeRow, SyncTemplateRow,
};

pub const PACKAGE_SQLITE_BYTES_MAX: usize = 256 * 1024 * 1024;
pub const PACKAGE_PROTO_BYTES_MAX: usize = 16 * 1024 * 1024;
pub const PACKAGE_MEDIA_ENTRIES_MAX: usize = 100_000;
pub const PACKAGE_MEDIA_FILE_BYTES_MAX: usize = 64 * 1024 * 1024;
pub const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageFormat {
    LegacyAnki21,
    Anki21b,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportReport {
    pub format: PackageFormat,
    pub notes_imported: usize,
    pub cards_imported: usize,
    pub revlog_imported: usize,
    pub decks_imported: usize,
    pub notetypes_imported: usize,
    pub media_imported: usize,
    /// Notes merged with the package version they were last imported at (included in
    /// `notes_imported`); see [`crate::format::upstream`].
    pub notes_merged: usize,
    /// Fields of merged notes that did not merge cleanly.
    pub upstream_conflicts: Vec<UpstreamFieldReport>,
}

/// Caller policy for an import.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportOptions {
    pub upstream_collision: UpstreamCollision,
}

#[derive(Clone, PartialEq, Message)]
pub struct PackageMetadata {
    #[prost(int32, tag = "1")]
    pub version: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MediaEntry {
    #[prost(string, tag = "1")]
    pub name: String,
    #[prost(uint32, tag = "2")]
    pub size: u32,
    #[prost(bytes = "vec", tag = "3")]
    pub sha1: Vec<u8>,
    #[prost(uint32, optional, tag = "255")]
    pub legacy_zip_filename: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MediaEntries {
    #[prost(message, repeated, tag = "1")]
    pub entries: Vec<MediaEntry>,
}

pub fn import_apkg_bytes(
    bytes: &[u8],
    dst: &mut Collection,
    media: &mut dyn MediaStore,
    clock: &dyn Clock,
) -> MataResult<ImportReport> {
    import_apkg_bytes_with_options(bytes, dst, media, clock, ImportOptions::default())
}

pub fn import_apkg_bytes_with_options(
    bytes: &[u8],
    dst: &mut Collection,
    media: &mut dyn MediaStore,
    clock: &dyn Clock,
    options: ImportOptions,
) -> MataResult<ImportReport> {
    let mut archive = ZipArchive::new(Cursor::new(bytes))
        .map_err(|err| MataError::InvalidInput(format!("invalid apkg zip archive: {err}")))?;

    if archive.len() > PACKAGE_MEDIA_ENTRIES_MAX + 32 {
        return Err(MataError::BoundExceeded {
            name: "package_zip_entries",
            limit: PACKAGE_MEDIA_ENTRIES_MAX + 32,
        });
    }

    let mut entry_names = BTreeSet::new();
    for idx in 0..archive.len() {
        let file = archive
            .by_index(idx)
            .map_err(|err| MataError::InvalidInput(format!("corrupt zip entry {idx}: {err}")))?;
        let name = file.name().map_err(|err| {
            MataError::InvalidInput(format!("non-utf8 zip entry name at {idx}: {err}"))
        })?;
        entry_names.insert(name.to_string());
    }

    let (format, db_entry_name) = detect_package_container(&mut archive, &entry_names)?;
    let raw_db = read_zip_entry_bounded(
        &mut archive,
        db_entry_name,
        PACKAGE_SQLITE_BYTES_MAX,
        "package_sqlite_bytes",
    )?;
    let sqlite_bytes = match format {
        PackageFormat::Anki21b => {
            zstd_decompress_bounded(&raw_db, PACKAGE_SQLITE_BYTES_MAX, "package_sqlite_bytes")?
        }
        PackageFormat::LegacyAnki21 => raw_db,
    };

    if sqlite_bytes.len() > PACKAGE_SQLITE_BYTES_MAX {
        return Err(MataError::BoundExceeded {
            name: "package_sqlite_bytes",
            limit: PACKAGE_SQLITE_BYTES_MAX,
        });
    }
    if !sqlite_bytes.starts_with(b"SQLite format 3\0") {
        return Err(MataError::InvalidInput(
            "package database is not a valid SQLite 3 file".to_string(),
        ));
    }

    let src_conn = crate::schema::open_anki_image(&sqlite_bytes)?;

    let validated_media = match format {
        PackageFormat::Anki21b => extract_modern_media(&mut archive, &entry_names)?,
        PackageFormat::LegacyAnki21 => extract_legacy_media(&mut archive, &entry_names)?,
    };

    let mut report = merge_source_database(
        &src_conn,
        dst,
        format,
        clock,
        options,
        &validated_media,
        media,
    )?;
    report.media_imported = validated_media.len();
    crate::format::convert(dst.anki_connection())?;

    dst.refresh_id_floor()?;
    dst.sanity_check()?;
    Ok(report)
}

pub fn export_apkg_bytes(
    col: &Collection,
    media: &dyn MediaStore,
    format: PackageFormat,
) -> MataResult<Vec<u8>> {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut buffer);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(DateTime::default());

        let media_names = media.list_media()?;
        if media_names.len() > PACKAGE_MEDIA_ENTRIES_MAX {
            return Err(MataError::BoundExceeded {
                name: "package_media_entries",
                limit: PACKAGE_MEDIA_ENTRIES_MAX,
            });
        }

        match format {
            PackageFormat::Anki21b => {
                let meta_bytes = PackageMetadata { version: 3 }.encode_to_vec();
                writer
                    .start_file("meta", opts)
                    .map_err(|e| MataError::InvalidInput(format!("zip write error: {e}")))?;
                writer.write_all(&meta_bytes)?;

                let sqlite_bytes = export_sqlite_bytes(col)?;
                let compressed_db = zstd::bulk::compress(&sqlite_bytes, 3)
                    .map_err(|e| MataError::InvalidInput(format!("zstd compress error: {e}")))?;
                writer
                    .start_file("collection.anki21b", opts)
                    .map_err(|e| MataError::InvalidInput(format!("zip write error: {e}")))?;
                writer.write_all(&compressed_db)?;

                let mut entries = Vec::with_capacity(media_names.len());
                for (idx, name) in media_names.iter().enumerate() {
                    validate_media_filename(name)?;
                    let raw = media.get_media(name)?.ok_or_else(|| {
                        MataError::NotFound(format!("media file '{name}' not found during export"))
                    })?;
                    let sha1 = Sha1::digest(&raw).to_vec();
                    let size = u32::try_from(raw.len()).map_err(|_| MataError::BoundExceeded {
                        name: "package_media_file_bytes",
                        limit: u32::MAX as usize,
                    })?;
                    let compressed_blob = zstd::bulk::compress(&raw, 3).map_err(|e| {
                        MataError::InvalidInput(format!("zstd media compress error: {e}"))
                    })?;
                    writer
                        .start_file(idx.to_string(), opts)
                        .map_err(|e| MataError::InvalidInput(format!("zip write error: {e}")))?;
                    writer.write_all(&compressed_blob)?;
                    entries.push(MediaEntry {
                        name: name.clone(),
                        size,
                        sha1,
                        legacy_zip_filename: None,
                    });
                }

                let media_proto = MediaEntries { entries }.encode_to_vec();
                let compressed_media = zstd::bulk::compress(&media_proto, 3)
                    .map_err(|e| MataError::InvalidInput(format!("zstd compress error: {e}")))?;
                writer
                    .start_file("media", opts)
                    .map_err(|e| MataError::InvalidInput(format!("zip write error: {e}")))?;
                writer.write_all(&compressed_media)?;
            }
            PackageFormat::LegacyAnki21 => {
                let v11_bytes = build_v11_sqlite_bytes(col)?;
                writer
                    .start_file("collection.anki21", opts)
                    .map_err(|e| MataError::InvalidInput(format!("zip write error: {e}")))?;
                writer.write_all(&v11_bytes)?;

                let mut media_map = BTreeMap::new();
                for (idx, name) in media_names.iter().enumerate() {
                    validate_media_filename(name)?;
                    let raw = media.get_media(name)?.ok_or_else(|| {
                        MataError::NotFound(format!("media file '{name}' not found during export"))
                    })?;
                    let key = idx.to_string();
                    writer
                        .start_file(&key, opts)
                        .map_err(|e| MataError::InvalidInput(format!("zip write error: {e}")))?;
                    writer.write_all(&raw)?;
                    media_map.insert(key, name.clone());
                }

                let media_json = serde_json::to_vec(&media_map)?;
                writer
                    .start_file("media", opts)
                    .map_err(|e| MataError::InvalidInput(format!("zip write error: {e}")))?;
                writer.write_all(&media_json)?;
            }
        }

        writer
            .finish()
            .map_err(|e| MataError::InvalidInput(format!("zip finish error: {e}")))?;
    }

    Ok(buffer.into_inner())
}

fn detect_package_container(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    entry_names: &BTreeSet<String>,
) -> MataResult<(PackageFormat, &'static str)> {
    if entry_names.contains("meta") {
        let meta_bytes = read_zip_entry_bounded(
            archive,
            "meta",
            PACKAGE_PROTO_BYTES_MAX,
            "package_proto_bytes",
        )?;
        let meta = PackageMetadata::decode(meta_bytes.as_slice()).map_err(|err| {
            MataError::InvalidInput(format!("invalid package meta protobuf: {err}"))
        })?;
        return match meta.version {
            3 => {
                if !entry_names.contains("collection.anki21b") {
                    return Err(MataError::InvalidInput(
                        "anki21b v3 package missing collection.anki21b".to_string(),
                    ));
                }
                Ok((PackageFormat::Anki21b, "collection.anki21b"))
            }
            2 => {
                if entry_names.contains("collection.anki21") {
                    Ok((PackageFormat::LegacyAnki21, "collection.anki21"))
                } else if entry_names.contains("collection.anki2") {
                    Ok((PackageFormat::LegacyAnki21, "collection.anki2"))
                } else {
                    Err(MataError::InvalidInput(
                        "legacy v2 package missing collection database".to_string(),
                    ))
                }
            }
            1 => {
                if entry_names.contains("collection.anki2") {
                    Ok((PackageFormat::LegacyAnki21, "collection.anki2"))
                } else {
                    Err(MataError::InvalidInput(
                        "legacy v1 package missing collection.anki2".to_string(),
                    ))
                }
            }
            other => Err(MataError::InvalidInput(format!(
                "unsupported package metadata version {other}"
            ))),
        };
    }

    if entry_names.contains("collection.anki21b") {
        Ok((PackageFormat::Anki21b, "collection.anki21b"))
    } else if entry_names.contains("collection.anki21") {
        Ok((PackageFormat::LegacyAnki21, "collection.anki21"))
    } else if entry_names.contains("collection.anki2") {
        Ok((PackageFormat::LegacyAnki21, "collection.anki2"))
    } else {
        Err(MataError::InvalidInput(
            "package archive contains no Anki collection database".to_string(),
        ))
    }
}

fn read_zip_entry_bounded(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    name: &str,
    max_bytes: usize,
    bound_name: &'static str,
) -> MataResult<Vec<u8>> {
    let entry = archive.by_name(name).map_err(|err| {
        MataError::InvalidInput(format!("missing/invalid zip entry '{name}': {err}"))
    })?;
    if entry.size() > max_bytes as u64 {
        return Err(MataError::BoundExceeded {
            name: bound_name,
            limit: max_bytes,
        });
    }

    let mut out = Vec::with_capacity((entry.size() as usize).min(1024 * 1024));
    entry
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|err| {
            MataError::InvalidInput(format!("failed reading zip entry '{name}': {err}"))
        })?;
    if out.len() > max_bytes {
        return Err(MataError::BoundExceeded {
            name: bound_name,
            limit: max_bytes,
        });
    }
    Ok(out)
}

fn zstd_decompress_bounded(
    compressed: &[u8],
    max_bytes: usize,
    bound_name: &'static str,
) -> MataResult<Vec<u8>> {
    if !compressed.starts_with(&ZSTD_MAGIC) {
        return Err(MataError::InvalidInput(
            "expected zstd magic header".to_string(),
        ));
    }
    let decoder = zstd::stream::read::Decoder::new(Cursor::new(compressed))
        .map_err(|err| MataError::InvalidInput(format!("invalid zstd stream: {err}")))?;
    let mut out = Vec::new();
    decoder
        .take((max_bytes + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|err| MataError::InvalidInput(format!("zstd decompression failed: {err}")))?;
    if out.len() > max_bytes {
        return Err(MataError::BoundExceeded {
            name: bound_name,
            limit: max_bytes,
        });
    }
    Ok(out)
}

fn extract_legacy_media(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    entry_names: &BTreeSet<String>,
) -> MataResult<Vec<(String, Vec<u8>)>> {
    if !entry_names.contains("media") {
        return Ok(Vec::new());
    }
    let media_bytes = read_zip_entry_bounded(
        archive,
        "media",
        PACKAGE_PROTO_BYTES_MAX,
        "package_proto_bytes",
    )?;
    if media_bytes.is_empty() {
        return Ok(Vec::new());
    }
    let map: BTreeMap<String, String> = serde_json::from_slice(&media_bytes)
        .map_err(|err| MataError::InvalidInput(format!("invalid legacy media JSON: {err}")))?;
    if map.len() > PACKAGE_MEDIA_ENTRIES_MAX {
        return Err(MataError::BoundExceeded {
            name: "package_media_entries",
            limit: PACKAGE_MEDIA_ENTRIES_MAX,
        });
    }

    let mut validated = Vec::with_capacity(map.len());
    for (zip_key, filename) in map {
        validate_media_filename(&filename)?;
        let raw = read_zip_entry_bounded(
            archive,
            &zip_key,
            PACKAGE_MEDIA_FILE_BYTES_MAX,
            "package_media_file_bytes",
        )?;
        validated.push((filename, raw));
    }
    Ok(validated)
}

fn extract_modern_media(
    archive: &mut ZipArchive<Cursor<&[u8]>>,
    entry_names: &BTreeSet<String>,
) -> MataResult<Vec<(String, Vec<u8>)>> {
    if !entry_names.contains("media") {
        return Ok(Vec::new());
    }
    let raw_meta = read_zip_entry_bounded(
        archive,
        "media",
        PACKAGE_PROTO_BYTES_MAX,
        "package_proto_bytes",
    )?;
    if raw_meta.is_empty() {
        return Ok(Vec::new());
    }
    let proto_bytes = if raw_meta.starts_with(&ZSTD_MAGIC) {
        zstd_decompress_bounded(&raw_meta, PACKAGE_PROTO_BYTES_MAX, "package_proto_bytes")?
    } else {
        raw_meta
    };
    let entries = MediaEntries::decode(proto_bytes.as_slice())
        .map_err(|err| MataError::InvalidInput(format!("invalid MediaEntries protobuf: {err}")))?;
    if entries.entries.len() > PACKAGE_MEDIA_ENTRIES_MAX {
        return Err(MataError::BoundExceeded {
            name: "package_media_entries",
            limit: PACKAGE_MEDIA_ENTRIES_MAX,
        });
    }

    let mut validated = Vec::with_capacity(entries.entries.len());
    for (idx, entry) in entries.entries.iter().enumerate() {
        validate_media_filename(&entry.name)?;
        if entry.sha1.len() != 20 {
            return Err(MataError::InvalidInput(format!(
                "media entry '{}' has invalid SHA-1 length {} (expected 20)",
                entry.name,
                entry.sha1.len()
            )));
        }

        let zip_key = entry
            .legacy_zip_filename
            .map(|n| n.to_string())
            .unwrap_or_else(|| idx.to_string());
        let raw = read_zip_entry_bounded(
            archive,
            &zip_key,
            PACKAGE_MEDIA_FILE_BYTES_MAX,
            "package_media_file_bytes",
        )?;

        let final_bytes = if raw.len() == entry.size as usize
            && Sha1::digest(&raw).as_slice() == entry.sha1.as_slice()
        {
            raw
        } else if raw.starts_with(&ZSTD_MAGIC) {
            let decoded = zstd_decompress_bounded(
                &raw,
                PACKAGE_MEDIA_FILE_BYTES_MAX,
                "package_media_file_bytes",
            )?;
            if decoded.len() != entry.size as usize
                || Sha1::digest(&decoded).as_slice() != entry.sha1.as_slice()
            {
                return Err(MataError::InvalidInput(format!(
                    "media entry '{}' failed SHA-1/size verification",
                    entry.name
                )));
            }
            decoded
        } else {
            return Err(MataError::InvalidInput(format!(
                "media entry '{}' failed SHA-1/size verification",
                entry.name
            )));
        };

        validated.push((entry.name.clone(), final_bytes));
    }
    Ok(validated)
}

fn merge_source_database(
    src: &Connection,
    dst: &mut Collection,
    format: PackageFormat,
    clock: &dyn Clock,
    options: ImportOptions,
    validated_media: &[(String, Vec<u8>)],
    media: &mut dyn MediaStore,
) -> MataResult<ImportReport> {
    let has_v18_tables: i64 = src.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'notetypes'",
        [],
        |r| r.get(0),
    )?;
    let col_ver: i64 = src
        .query_row("SELECT ver FROM col LIMIT 1", [], |r| r.get(0))
        .map_err(|err| MataError::InvalidInput(format!("source col table invalid: {err}")))?;

    // Upstream `collection_delta`: review due dates count days since each collection's
    // creation, so they move by how far apart the two collections' day counts are.
    let now_secs = clock.now_epoch_secs();
    let due_shift = i64::from(crate::timing::sched_days_elapsed(src, now_secs)?)
        - i64::from(crate::timing::sched_days_elapsed(
            dst.anki_connection(),
            now_secs,
        )?);
    if has_v18_tables > 0 && col_ver >= 18 {
        merge_v18_database(
            src,
            dst,
            format,
            clock,
            options,
            due_shift,
            validated_media,
            media,
        )
    } else {
        merge_v11_database(
            src,
            dst,
            format,
            clock,
            options,
            due_shift,
            validated_media,
            media,
        )
    }
}

/// Writes a package's media and indexes it in the import's transaction. Every name is
/// checked before anything is written, so a refused import leaves the folder as it was:
/// a name that collides with an indexed file, or with another name in the same package,
/// would land on one file on case- or normalization-insensitive filesystems.
fn write_imported_media(
    tx: &Connection,
    media: &mut dyn MediaStore,
    validated_media: &[(String, Vec<u8>)],
    clock: &dyn Clock,
) -> MataResult<()> {
    let mut folds: BTreeMap<String, &str> = BTreeMap::new();
    for (name, _) in validated_media {
        crate::format::media::check_name(tx, name)?;
        if let Some(existing) = folds.insert(crate::format::media::fold_key(name), name)
            && existing != name
        {
            return Err(MataError::MediaNameCollision(
                crate::format::media::MediaNameCollision {
                    name: name.clone(),
                    existing: existing.to_string(),
                },
            ));
        }
    }
    let mod_secs = clock.now_epoch_secs();
    for (name, bytes) in validated_media {
        media.put_media(name, bytes)?;
        let stamp = media.media_stamp(name)?;
        crate::format::media::record_write(tx, name, bytes, stamp, mod_secs)?;
    }
    Ok(())
}

/// Upstream `Card::shift_collection_relative_dates`.
fn shift_collection_relative_dates(card: &mut CardRecord, delta: i64) {
    const QUEUE_REVIEW: i64 = 2;
    const QUEUE_DAY_LEARN: i64 = 3;
    const TYPE_REVIEW: i64 = 2;
    if matches!(card.queue, QUEUE_REVIEW | QUEUE_DAY_LEARN) || card.card_type == TYPE_REVIEW {
        card.due -= delta;
    }
    if card.card_type == TYPE_REVIEW && card.odue != 0 {
        card.odue -= delta;
    }
}

#[allow(clippy::too_many_arguments)]
fn merge_v18_database(
    src: &Connection,
    dst: &mut Collection,
    format: PackageFormat,
    clock: &dyn Clock,
    options: ImportOptions,
    due_shift: i64,
    validated_media: &[(String, Vec<u8>)],
    media: &mut dyn MediaStore,
) -> MataResult<ImportReport> {
    let mut decks_imported = 0usize;
    let mut notetypes_imported = 0usize;
    let mut notes_imported = 0usize;
    let mut cards_imported = 0usize;
    let mut revlog_imported = 0usize;
    let mut upstream = UpstreamImport::default();

    let mod_ms = clock.now_epoch_ms();
    let tx = dst.anki_connection_mut().unchecked_transaction()?;

    let (remap, merged, package_fields) = {
        let deck_configs = src
            .prepare("SELECT id, name, mtime_secs, usn, config FROM deck_config")?
            .query_map([], |r| {
                Ok(SyncDeckConfigRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    mtime_secs: r.get(2)?,
                    usn: r.get(3)?,
                    config: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let decks = src
            .prepare("SELECT id, name, mtime_secs, usn, common, kind FROM decks")?
            .query_map([], |r| {
                Ok(SyncDeckRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    mtime_secs: r.get(2)?,
                    usn: r.get(3)?,
                    common: r.get(4)?,
                    kind: r.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut fields: BTreeMap<i64, Vec<SyncFieldRow>> = BTreeMap::new();
        for row in src
            .prepare("SELECT ntid, ord, name, config FROM fields ORDER BY ntid, ord")?
            .query_map([], |r| {
                Ok(SyncFieldRow {
                    ntid: r.get(0)?,
                    ord: r.get(1)?,
                    name: r.get(2)?,
                    config: r.get(3)?,
                })
            })?
        {
            let row = row?;
            fields.entry(row.ntid).or_default().push(row);
        }
        let mut templates: BTreeMap<i64, Vec<SyncTemplateRow>> = BTreeMap::new();
        for row in src
            .prepare(
                "SELECT ntid, ord, name, mtime_secs, usn, config FROM templates ORDER BY ntid, ord",
            )?
            .query_map([], |r| {
                Ok(SyncTemplateRow {
                    ntid: r.get(0)?,
                    ord: r.get(1)?,
                    name: r.get(2)?,
                    mtime_secs: r.get(3)?,
                    usn: r.get(4)?,
                    config: r.get(5)?,
                })
            })?
        {
            let row = row?;
            templates.entry(row.ntid).or_default().push(row);
        }
        let notetypes = src
            .prepare("SELECT id, name, mtime_secs, usn, config FROM notetypes")?
            .query_map([], |r| {
                Ok(SyncNotetypeRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    mtime_secs: r.get(2)?,
                    usn: r.get(3)?,
                    config: r.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .map(|notetype| NotetypeRows {
                fields: fields.remove(&notetype.id).unwrap_or_default(),
                templates: templates.remove(&notetype.id).unwrap_or_default(),
                notetype,
            })
            .collect::<Vec<_>>();
        let package_fields = PackageFields::of(&notetypes)?;
        let (remap, merged) = merge_package_objects(&tx, &deck_configs, decks, notetypes, clock)?;
        (remap, merged, package_fields)
    };
    decks_imported += merged.decks;
    notetypes_imported += merged.notetypes;

    {
        let mut stmt = src.prepare("SELECT key, mtime_secs, val FROM config")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Vec<u8>>(2)?,
            ))
        })?;
        for row in rows {
            let (key, mtime_secs, val) = row?;
            tx.execute(
                "INSERT OR REPLACE INTO config (key, usn, mtime_secs, val) VALUES (?1, -1, ?2, ?3)",
                (key, mtime_secs, val),
            )?;
        }
    }

    {
        let mut stmt = src.prepare("SELECT tag, collapsed, config FROM tags")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<Vec<u8>>>(2)?,
            ))
        })?;
        for row in rows {
            let (tag, collapsed, config) = row?;
            tx.execute(
                "INSERT OR REPLACE INTO tags (tag, usn, collapsed, config)
                 VALUES (?1, -1, ?2, ?3)",
                (tag, collapsed, config),
            )?;
        }
    }

    {
        let mut stmt = src
            .prepare("SELECT id, guid, mid, mod, tags, flds, sfld, csum, flags, data FROM notes")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                read_sort_field(r, 6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, String>(9)?,
            ))
        })?;
        for row in rows {
            let (id, guid, mid, mod_secs, tags, flds, _sfld, _csum, flags, data) = row?;
            let note = IncomingNote {
                id,
                guid: &guid,
                notetype_id: remap.notetype(mid),
                field_keys: package_fields.of_notetype(&tx, mid, remap.notetype(mid))?,
                source: package_source(src, &tx, &remap, id, mid)?,
                mod_secs,
                tags: &tags,
                flds: &flds,
                flags,
                data: &data,
            };
            import_note(&tx, &note, options.upstream_collision, clock, &mut upstream)?;
            notes_imported += 1;
        }
    }

    {
        let mut stmt = src.prepare(
            "SELECT id, nid, did, ord, mod, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data
             FROM cards",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CardRecord {
                id: r.get(0)?,
                note_id: r.get(1)?,
                deck_id: r.get(2)?,
                ord: r.get(3)?,
                mod_secs: r.get(4)?,
                usn: -1,
                card_type: r.get(5)?,
                queue: r.get(6)?,
                due: r.get(7)?,
                ivl: r.get(8)?,
                factor: r.get(9)?,
                reps: r.get(10)?,
                lapses: r.get(11)?,
                left: r.get(12)?,
                odue: r.get(13)?,
                odid: r.get(14)?,
                flags: r.get(15)?,
                data: r.get(16)?,
            })
        })?;
        for row in rows {
            let mut card = row?;
            card.deck_id = remap.deck(card.deck_id);
            if card.odid != 0 {
                card.odid = remap.deck(card.odid);
            }
            if !upstream.accepts_card(&tx, card.id, card.note_id, card.ord)? {
                continue;
            }
            shift_collection_relative_dates(&mut card, due_shift);
            validate_card_state(&card)?;
            tx.execute(
                "INSERT OR REPLACE INTO cards
                 (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, -1, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                rusqlite::params![
                    card.id,
                    card.note_id,
                    card.deck_id,
                    card.ord,
                    card.mod_secs,
                    card.card_type,
                    card.queue,
                    card.due,
                    card.ivl,
                    card.factor,
                    card.reps,
                    card.lapses,
                    card.left,
                    card.odue,
                    card.odid,
                    card.flags,
                    &card.data,
                ],
            )?;
            cards_imported += 1;
        }
    }

    {
        let mut stmt =
            src.prepare("SELECT id, cid, ease, ivl, lastIvl, factor, time, type FROM revlog")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })?;
        for row in rows {
            let (id, cid, ease, ivl, last_ivl, factor, time_ms, rev_type) = row?;
            tx.execute(
                "INSERT OR IGNORE INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
                 VALUES (?1, ?2, -1, ?3, ?4, ?5, ?6, ?7, ?8)",
                (id, cid, ease, ivl, last_ivl, factor, time_ms, rev_type),
            )?;
            revlog_imported += 1;
        }
    }

    tx.execute("UPDATE col SET mod = ?1, scm = ?1 WHERE id = 1", [mod_ms])?;
    sanity_check_conn(&tx)?;
    write_imported_media(&tx, media, validated_media, clock)?;
    tx.commit()?;

    Ok(ImportReport {
        format,
        notes_imported,
        cards_imported,
        revlog_imported,
        decks_imported,
        notetypes_imported,
        media_imported: 0,
        notes_merged: upstream.notes_merged(),
        upstream_conflicts: upstream.reports,
    })
}

#[allow(clippy::too_many_arguments)]
fn merge_v11_database(
    src: &Connection,
    dst: &mut Collection,
    format: PackageFormat,
    clock: &dyn Clock,
    options: ImportOptions,
    due_shift: i64,
    validated_media: &[(String, Vec<u8>)],
    media: &mut dyn MediaStore,
) -> MataResult<ImportReport> {
    let (models_raw, decks_raw, dconf_raw, tags_raw): (String, String, String, String) = src
        .query_row(
            "SELECT models, decks, dconf, tags FROM col LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|err| MataError::InvalidInput(format!("invalid v11 col row: {err}")))?;

    let models_json: Map<String, Value> = serde_json::from_str(&models_raw)
        .map_err(|err| MataError::InvalidInput(format!("invalid v11 col.models JSON: {err}")))?;
    let decks_json: Map<String, Value> = serde_json::from_str(&decks_raw)
        .map_err(|err| MataError::InvalidInput(format!("invalid v11 col.decks JSON: {err}")))?;
    let dconf_json: Map<String, Value> = serde_json::from_str(&dconf_raw)
        .map_err(|err| MataError::InvalidInput(format!("invalid v11 col.dconf JSON: {err}")))?;
    let tags_json: Value =
        serde_json::from_str(&tags_raw).unwrap_or_else(|_| Value::Object(Map::new()));

    let mut decks_imported = 0usize;
    let mut notetypes_imported = 0usize;
    let mut notes_imported = 0usize;
    let mut cards_imported = 0usize;
    let mut revlog_imported = 0usize;
    let mut upstream = UpstreamImport::default();

    let mod_ms = clock.now_epoch_ms();
    let tx = dst.anki_connection_mut().unchecked_transaction()?;

    let deck_configs = dconf_json
        .values()
        .map(deck_config_from_schema11)
        .collect::<MataResult<Vec<_>>>()?;
    let decks = decks_json
        .values()
        .map(deck_from_schema11)
        .collect::<MataResult<Vec<_>>>()?;
    let notetypes = models_json
        .values()
        .map(notetype_from_schema11)
        .collect::<MataResult<Vec<_>>>()?;
    let package_fields = PackageFields::of(&notetypes)?;
    let (remap, merged) = merge_package_objects(&tx, &deck_configs, decks, notetypes, clock)?;
    decks_imported += merged.decks;
    notetypes_imported += merged.notetypes;

    if let Some(tags_map) = tags_json.as_object() {
        for tag in tags_map.keys() {
            if !tag.is_empty() {
                tx.execute(
                    "INSERT OR IGNORE INTO tags (tag, usn, collapsed, config) VALUES (?1, -1, 1, NULL)",
                    [tag],
                )?;
            }
        }
    }

    {
        let mut stmt =
            src.prepare("SELECT id, guid, mid, mod, tags, flds, sfld, flags, data FROM notes")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, rusqlite::types::Value>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, String>(8)?,
            ))
        })?;
        for row in rows {
            let (id, guid, mid, mod_secs, tags, flds, _raw_sfld, flags, data) = row?;
            let note = IncomingNote {
                id,
                guid: &guid,
                notetype_id: remap.notetype(mid),
                field_keys: package_fields.of_notetype(&tx, mid, remap.notetype(mid))?,
                source: package_source(src, &tx, &remap, id, mid)?,
                mod_secs,
                tags: &tags,
                flds: &flds,
                flags,
                data: &data,
            };
            import_note(&tx, &note, options.upstream_collision, clock, &mut upstream)?;
            notes_imported += 1;
        }
    }

    {
        let mut stmt = src.prepare(
            "SELECT id, nid, did, ord, mod, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data
             FROM cards",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CardRecord {
                id: r.get(0)?,
                note_id: r.get(1)?,
                deck_id: r.get(2)?,
                ord: r.get(3)?,
                mod_secs: r.get(4)?,
                usn: -1,
                card_type: r.get(5)?,
                queue: r.get(6)?,
                due: r.get(7)?,
                ivl: r.get(8)?,
                factor: r.get(9)?,
                reps: r.get(10)?,
                lapses: r.get(11)?,
                left: r.get(12)?,
                odue: r.get(13)?,
                odid: r.get(14)?,
                flags: r.get(15)?,
                data: r.get(16)?,
            })
        })?;
        for row in rows {
            let mut card = row?;
            card.deck_id = remap.deck(card.deck_id);
            if card.odid != 0 {
                card.odid = remap.deck(card.odid);
            }
            if !upstream.accepts_card(&tx, card.id, card.note_id, card.ord)? {
                continue;
            }
            shift_collection_relative_dates(&mut card, due_shift);
            validate_card_state(&card)?;
            tx.execute(
                "INSERT OR REPLACE INTO cards
                 (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, -1, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                rusqlite::params![
                    card.id,
                    card.note_id,
                    card.deck_id,
                    card.ord,
                    card.mod_secs,
                    card.card_type,
                    card.queue,
                    card.due,
                    card.ivl,
                    card.factor,
                    card.reps,
                    card.lapses,
                    card.left,
                    card.odue,
                    card.odid,
                    card.flags,
                    &card.data,
                ],
            )?;
            cards_imported += 1;
        }
    }

    {
        let mut stmt =
            src.prepare("SELECT id, cid, ease, ivl, lastIvl, factor, time, type FROM revlog")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })?;
        for row in rows {
            let (id, cid, ease, ivl, last_ivl, factor, time_ms, rev_type) = row?;
            tx.execute(
                "INSERT OR IGNORE INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
                 VALUES (?1, ?2, -1, ?3, ?4, ?5, ?6, ?7, ?8)",
                (id, cid, ease, ivl, last_ivl, factor, time_ms, rev_type),
            )?;
            revlog_imported += 1;
        }
    }

    tx.execute("UPDATE col SET mod = ?1, scm = ?1 WHERE id = 1", [mod_ms])?;
    sanity_check_conn(&tx)?;
    write_imported_media(&tx, media, validated_media, clock)?;
    tx.commit()?;

    Ok(ImportReport {
        format,
        notes_imported,
        cards_imported,
        revlog_imported,
        decks_imported,
        notetypes_imported,
        media_imported: 0,
        notes_merged: upstream.notes_merged(),
        upstream_conflicts: upstream.reports,
    })
}

/// Upstream's Schema 11 downgrade writes the config table into `col.conf`. Without it
/// (notably without `schedVer`) importers take the package for a v1-scheduler collection
/// and convert its review history.
fn legacy_conf_json(src: &Connection) -> MataResult<String> {
    let mut conf = Map::new();
    let mut stmt = src.prepare("SELECT KEY, val FROM config ORDER BY KEY")?;
    let rows = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    for row in rows {
        let (key, val) = row?;
        let value: Value = serde_json::from_slice(&val).map_err(|err| {
            MataError::InvalidInput(format!("config value {key:?} is not JSON: {err}"))
        })?;
        conf.insert(key, value);
    }
    Ok(serde_json::to_string(&conf)?)
}

fn build_v11_sqlite_bytes(col: &Collection) -> MataResult<Vec<u8>> {
    let src = col.anki_connection();
    let v11 = Connection::open_in_memory()?;
    v11.execute_batch(
        r#"
        CREATE TABLE col (
            id integer primary key,
            crt integer not null,
            mod integer not null,
            scm integer not null,
            ver integer not null,
            dty integer not null,
            usn integer not null,
            ls integer not null,
            conf text not null,
            models text not null,
            decks text not null,
            dconf text not null,
            tags text not null
        );
        CREATE TABLE notes (
            id integer primary key,
            guid text not null,
            mid integer not null,
            mod integer not null,
            usn integer not null,
            tags text not null,
            flds text not null,
            sfld text not null,
            csum integer not null,
            flags integer not null,
            data text not null
        );
        CREATE TABLE cards (
            id integer primary key,
            nid integer not null,
            did integer not null,
            ord integer not null,
            mod integer not null,
            usn integer not null,
            type integer not null,
            queue integer not null,
            due integer not null,
            ivl integer not null,
            factor integer not null,
            reps integer not null,
            lapses integer not null,
            left integer not null,
            odue integer not null,
            odid integer not null,
            flags integer not null,
            data text not null
        );
        CREATE TABLE revlog (
            id integer primary key,
            cid integer not null,
            usn integer not null,
            ease integer not null,
            ivl integer not null,
            lastIvl integer not null,
            factor integer not null,
            time integer not null,
            type integer not null
        );
        CREATE TABLE graves (
            usn integer not null,
            oid integer not null,
            type integer not null
        );
        "#,
    )?;

    // Every row regardless of usn: a legacy package carries the whole collection.
    let all = extract_changes_since_usn(col, -1)?;
    let mut dconf_map = Map::new();
    for row in &all.deck_config {
        dconf_map.insert(row.id.to_string(), deck_config_to_schema11(row)?);
    }
    let mut decks_map = Map::new();
    for row in &all.decks {
        decks_map.insert(row.id.to_string(), deck_to_schema11(row)?);
    }
    let mut models_map = Map::new();
    for nt in &all.notetypes {
        let rows = NotetypeRows {
            notetype: nt.clone(),
            fields: all
                .fields
                .iter()
                .filter(|f| f.ntid == nt.id)
                .cloned()
                .collect(),
            templates: all
                .templates
                .iter()
                .filter(|t| t.ntid == nt.id)
                .cloned()
                .collect(),
        };
        models_map.insert(nt.id.to_string(), notetype_to_schema11(&rows)?);
    }

    let (crt, mod_ms, scm, ls): (i64, i64, i64, i64) =
        src.query_row("SELECT crt, mod, scm, ls FROM col WHERE id = 1", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
    v11.execute(
        "INSERT INTO col (id, crt, mod, scm, ver, dty, usn, ls, conf, models, decks, dconf, tags)
         VALUES (1, ?1, ?2, ?3, 11, 0, -1, ?4, ?8, ?5, ?6, ?7, '{}')",
        (
            crt,
            mod_ms,
            scm,
            ls,
            serde_json::to_string(&models_map)?,
            serde_json::to_string(&decks_map)?,
            serde_json::to_string(&dconf_map)?,
            legacy_conf_json(src)?,
        ),
    )?;

    {
        let mut stmt = src.prepare(
            "SELECT id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data FROM notes ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                read_sort_field(r, 7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, String>(10)?,
            ))
        })?;
        for row in rows {
            let (id, guid, mid, mod_s, usn, tags, flds, sfld, csum, flags, data) = row?;
            v11.execute(
                "INSERT INTO notes (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                (
                    id, guid, mid, mod_s, usn, tags, flds, sfld, csum, flags, data,
                ),
            )?;
        }
    }

    {
        let mut stmt = src.prepare(
            "SELECT id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data
             FROM cards ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CardRecord {
                id: r.get(0)?,
                note_id: r.get(1)?,
                deck_id: r.get(2)?,
                ord: r.get(3)?,
                mod_secs: r.get(4)?,
                usn: r.get(5)?,
                card_type: r.get(6)?,
                queue: r.get(7)?,
                due: r.get(8)?,
                ivl: r.get(9)?,
                factor: r.get(10)?,
                reps: r.get(11)?,
                lapses: r.get(12)?,
                left: r.get(13)?,
                odue: r.get(14)?,
                odid: r.get(15)?,
                flags: r.get(16)?,
                data: r.get(17)?,
            })
        })?;
        for row in rows {
            let c = row?;
            v11.execute(
                "INSERT INTO cards
                 (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                rusqlite::params![
                    c.id, c.note_id, c.deck_id, c.ord, c.mod_secs, c.usn, c.card_type, c.queue,
                    c.due, c.ivl, c.factor, c.reps, c.lapses, c.left, c.odue, c.odid, c.flags,
                    c.data
                ],
            )?;
        }
    }

    {
        let mut stmt = src.prepare(
            "SELECT id, cid, usn, ease, ivl, lastIvl, factor, time, type FROM revlog ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
            ))
        })?;
        for row in rows {
            let r = row?;
            v11.execute(
                "INSERT INTO revlog (id, cid, usn, ease, ivl, lastIvl, factor, time, type)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                r,
            )?;
        }
    }

    let data = v11.serialize(rusqlite::MAIN_DB)?;
    Ok(data.to_vec())
}

/// Deterministic synthetic `.apkg` fixture builders for offline unit, DST, and fuzz verification.
pub mod fixtures {
    use super::*;
    use crate::collection::{NewNote, TemplateSpec};
    use crate::media::InMemoryMediaStore;
    use crate::platform::{DeterministicClock, DeterministicRng};

    /// Builds a legacy Schema v11 `anki21` `.apkg` with sparse JSON media (`"0"` and `"5"`).
    pub fn build_synthetic_anki21_apkg() -> MataResult<Vec<u8>> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(21);
        let mut col = Collection::open_in_memory(&clock)?;
        let deck = col.create_deck("Japanese::Kaishi", &clock)?;
        let nt = col.create_notetype(
            "Kaishi",
            &[
                "Word".to_string(),
                "Reading".to_string(),
                "Meaning".to_string(),
            ],
            &[TemplateSpec {
                name: "Recognition".to_string(),
                qfmt: "{{Word}}".to_string(),
                afmt: "{{FrontSide}}<hr>{{furigana:Reading}}<br>{{Meaning}}".to_string(),
            }],
            &clock,
        )?;
        clock.advance_ms(1_000);
        col.add_note(
            &NewNote {
                deck_id: deck.id,
                notetype_id: nt.id,
                fields: &[
                    "<b>食べる</b>".to_string(),
                    "食[た]べる".to_string(),
                    "to eat [sound:eat.mp3]".to_string(),
                ],
                tags: &["kaishi".to_string(), "verb".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        let v11_bytes = build_v11_sqlite_bytes(&col)?;
        let mut media_map = BTreeMap::new();
        media_map.insert("0".to_string(), "eat.mp3".to_string());
        media_map.insert("5".to_string(), "kanji.png".to_string());

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .last_modified_time(DateTime::default());
            writer
                .start_file("collection.anki21", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&v11_bytes)?;
            writer
                .start_file("0", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(b"ID3-eat-audio")?;
            writer
                .start_file("5", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(b"\x89PNG-kanji")?;
            writer
                .start_file("media", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&serde_json::to_vec(&media_map)?)?;
            writer
                .finish()
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
        }
        Ok(buf.into_inner())
    }

    /// Builds a modern zstd-compressed `anki21b` v3 `.apkg` exercising mixed zstd/raw media,
    /// `legacy_zip_filename`, and optional `collection.anki2` compatibility stub.
    pub fn build_synthetic_anki21b_apkg(include_v1_stub: bool) -> MataResult<Vec<u8>> {
        let mut clock = DeterministicClock::new(1_700_000_100_000);
        let mut rng = DeterministicRng::from_seed(21_003);
        let mut col = Collection::open_in_memory(&clock)?;
        let deck = col.create_deck("Japanese::Lapis", &clock)?;
        let nt = col.create_notetype(
            "Lapis",
            &["Expression".to_string(), "Meaning".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Expression}}".to_string(),
                afmt: "{{Meaning}}".to_string(),
            }],
            &clock,
        )?;
        clock.advance_ms(1_000);
        col.add_note(
            &NewNote {
                deck_id: deck.id,
                notetype_id: nt.id,
                fields: &["飲む".to_string(), "to drink".to_string()],
                tags: &["lapis".to_string()],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;

        let sqlite_bytes = export_sqlite_bytes(&col)?;
        let zstd_db = zstd::bulk::compress(&sqlite_bytes, 3)
            .map_err(|e| MataError::InvalidInput(e.to_string()))?;
        let meta_bytes = PackageMetadata { version: 3 }.encode_to_vec();

        let blob0 = b"zstd-audio-bytes".to_vec();
        let blob5 = b"raw-image-bytes".to_vec();
        let zstd_blob0 =
            zstd::bulk::compress(&blob0, 3).map_err(|e| MataError::InvalidInput(e.to_string()))?;

        let entries = MediaEntries {
            entries: vec![
                MediaEntry {
                    name: "drink.mp3".to_string(),
                    size: blob0.len() as u32,
                    sha1: Sha1::digest(&blob0).to_vec(),
                    legacy_zip_filename: None,
                },
                MediaEntry {
                    name: "cup.png".to_string(),
                    size: blob5.len() as u32,
                    sha1: Sha1::digest(&blob5).to_vec(),
                    legacy_zip_filename: Some(5),
                },
            ],
        };
        let zstd_media = zstd::bulk::compress(&entries.encode_to_vec(), 3)
            .map_err(|e| MataError::InvalidInput(e.to_string()))?;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .last_modified_time(DateTime::default());
            writer
                .start_file("meta", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&meta_bytes)?;
            writer
                .start_file("collection.anki21b", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_db)?;
            writer
                .start_file("media", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_media)?;
            writer
                .start_file("0", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_blob0)?;
            writer
                .start_file("5", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&blob5)?;

            if include_v1_stub {
                writer
                    .start_file("collection.anki2", opts)
                    .map_err(|e| MataError::InvalidInput(e.to_string()))?;
                writer.write_all(b"not-selected-when-v3-present")?;
            }
            writer
                .finish()
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
        }
        Ok(buf.into_inner())
    }

    /// Builds a malicious `.apkg` with a `../evil.png` path traversal media filename.
    pub fn build_path_traversal_apkg() -> MataResult<Vec<u8>> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let col = Collection::open_in_memory(&clock)?;
        let v11_bytes = build_v11_sqlite_bytes(&col)?;
        let mut media_map = BTreeMap::new();
        media_map.insert("0".to_string(), "../evil.png".to_string());

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .last_modified_time(DateTime::default());
            writer
                .start_file("collection.anki21", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&v11_bytes)?;
            writer
                .start_file("0", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(b"evil")?;
            writer
                .start_file("media", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&serde_json::to_vec(&media_map)?)?;
            writer
                .finish()
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
        }
        Ok(buf.into_inner())
    }

    /// Builds an `anki21b` `.apkg` whose media entry fails SHA-1 verification.
    pub fn build_corrupt_media_sha1_apkg() -> MataResult<Vec<u8>> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let col = Collection::open_in_memory(&clock)?;
        let sqlite_bytes = export_sqlite_bytes(&col)?;
        let zstd_db = zstd::bulk::compress(&sqlite_bytes, 3)
            .map_err(|e| MataError::InvalidInput(e.to_string()))?;

        let blob = b"real-bytes".to_vec();
        let zstd_blob =
            zstd::bulk::compress(&blob, 3).map_err(|e| MataError::InvalidInput(e.to_string()))?;
        let entries = MediaEntries {
            entries: vec![MediaEntry {
                name: "corrupt.mp3".to_string(),
                size: blob.len() as u32,
                sha1: vec![0xAA; 20],
                legacy_zip_filename: None,
            }],
        };
        let zstd_media = zstd::bulk::compress(&entries.encode_to_vec(), 3)
            .map_err(|e| MataError::InvalidInput(e.to_string()))?;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .last_modified_time(DateTime::default());
            writer
                .start_file("meta", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&PackageMetadata { version: 3 }.encode_to_vec())?;
            writer
                .start_file("collection.anki21b", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_db)?;
            writer
                .start_file("media", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_media)?;
            writer
                .start_file("0", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_blob)?;
            writer
                .finish()
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
        }
        Ok(buf.into_inner())
    }

    /// Builds an `anki21b` `.apkg` containing a small zstd stream expanding beyond `PACKAGE_MEDIA_FILE_BYTES_MAX`.
    pub fn build_zstd_bomb_apkg() -> MataResult<Vec<u8>> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let col = Collection::open_in_memory(&clock)?;
        let sqlite_bytes = export_sqlite_bytes(&col)?;
        let zstd_db = zstd::bulk::compress(&sqlite_bytes, 3)
            .map_err(|e| MataError::InvalidInput(e.to_string()))?;

        let bomb_len = PACKAGE_MEDIA_FILE_BYTES_MAX + 1024;
        let bomb_zeros = vec![0u8; bomb_len];
        let zstd_bomb = zstd::bulk::compress(&bomb_zeros, 3)
            .map_err(|e| MataError::InvalidInput(e.to_string()))?;
        let entries = MediaEntries {
            entries: vec![MediaEntry {
                name: "bomb.bin".to_string(),
                size: bomb_len as u32,
                sha1: vec![0u8; 20],
                legacy_zip_filename: None,
            }],
        };
        let zstd_media = zstd::bulk::compress(&entries.encode_to_vec(), 3)
            .map_err(|e| MataError::InvalidInput(e.to_string()))?;

        let mut buf = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut buf);
            let opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .last_modified_time(DateTime::default());
            writer
                .start_file("meta", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&PackageMetadata { version: 3 }.encode_to_vec())?;
            writer
                .start_file("collection.anki21b", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_db)?;
            writer
                .start_file("media", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_media)?;
            writer
                .start_file("0", opts)
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
            writer.write_all(&zstd_bomb)?;
            writer
                .finish()
                .map_err(|e| MataError::InvalidInput(e.to_string()))?;
        }
        Ok(buf.into_inner())
    }

    pub fn build_roundtrip_source(
        clock: &mut DeterministicClock,
        seed: u64,
    ) -> MataResult<(Collection, InMemoryMediaStore)> {
        let mut rng = DeterministicRng::from_seed(seed);
        let mut col = Collection::open_in_memory(clock)?;
        let deck = col.create_deck("Roundtrip::Deck", clock)?;
        let nt = col.create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            clock,
        )?;
        clock.advance_ms(500);
        col.add_note(
            &NewNote {
                deck_id: deck.id,
                notetype_id: nt.id,
                fields: &[format!("単語_{seed}"), format!("meaning_{seed}")],
                tags: &["dst".to_string()],
                allow_duplicate: false,
            },
            clock,
            &mut rng,
        )?;
        let mut media = InMemoryMediaStore::new();
        media.put_media("clip.mp3", format!("audio-{seed}").as_bytes())?;
        Ok((col, media))
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::collection::compute_field_checksum;
    use crate::collection::{NewNote, NotetypeRecord, TemplateSpec};
    use crate::media::InMemoryMediaStore;
    use crate::platform::{DeterministicClock, DeterministicRng};
    use crate::schema_proto::{
        DeckCommon, DeckKind, FieldConfig, NormalDeck, deck_kind, decode_deck_common,
        decode_deck_kind, decode_field_config, encode_deck_common, encode_deck_kind,
        encode_field_config,
    };

    #[test]
    fn imports_legacy_anki21_with_sparse_media_and_v18_normalization() -> MataResult<()> {
        let bytes = build_synthetic_anki21_apkg()?;
        let clock = DeterministicClock::new(1_700_000_500_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let mut media = InMemoryMediaStore::new();

        let report = import_apkg_bytes(&bytes, &mut col, &mut media, &clock)?;
        assert_eq!(report.format, PackageFormat::LegacyAnki21);
        assert_eq!(report.notes_imported, 1);
        assert_eq!(report.cards_imported, 1);
        assert_eq!(report.media_imported, 2);
        assert_eq!(media.get_media("eat.mp3")?, Some(b"ID3-eat-audio".to_vec()));
        assert_eq!(
            media.get_media("kanji.png")?,
            Some(b"\x89PNG-kanji".to_vec())
        );

        let note_ids = col.find_notes("deck:Japanese::Kaishi", &clock)?;
        assert_eq!(note_ids.len(), 1);
        let note = col
            .get_note(note_ids[0])?
            .ok_or_else(|| MataError::NotFound("note".to_string()))?;
        assert_eq!(note.sort_field, "食べる");
        assert_eq!(note.checksum, compute_field_checksum("食べる"));
        col.sanity_check()?;
        Ok(())
    }

    #[test]
    fn imports_modern_anki21b_ignoring_v1_stub_and_mixed_media() -> MataResult<()> {
        let bytes = build_synthetic_anki21b_apkg(true)?;
        let clock = DeterministicClock::new(1_700_000_500_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let mut media = InMemoryMediaStore::new();

        let report = import_apkg_bytes(&bytes, &mut col, &mut media, &clock)?;
        assert_eq!(report.format, PackageFormat::Anki21b);
        assert_eq!(report.notes_imported, 1);
        assert_eq!(report.media_imported, 2);
        assert_eq!(
            media.get_media("drink.mp3")?,
            Some(b"zstd-audio-bytes".to_vec())
        );
        assert_eq!(
            media.get_media("cup.png")?,
            Some(b"raw-image-bytes".to_vec())
        );
        assert_eq!(col.find_notes("飲む", &clock)?.len(), 1);
        col.sanity_check()?;
        Ok(())
    }

    #[test]
    fn deterministic_export_roundtrip_for_both_formats() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let (col, media) = build_roundtrip_source(&mut clock, 9)?;

        for format in [PackageFormat::LegacyAnki21, PackageFormat::Anki21b] {
            let bytes_a = export_apkg_bytes(&col, &media, format)?;
            let bytes_b = export_apkg_bytes(&col, &media, format)?;
            assert_eq!(
                bytes_a, bytes_b,
                "export must be deterministic for {format:?}"
            );

            let mut dst = Collection::open_in_memory(&clock)?;
            let mut dst_media = InMemoryMediaStore::new();
            let report = import_apkg_bytes(&bytes_a, &mut dst, &mut dst_media, &clock)?;
            assert_eq!(report.format, format);
            assert_eq!(report.notes_imported, 1);
            assert_eq!(report.media_imported, 1);
            assert_eq!(dst_media.get_media("clip.mp3")?, Some(b"audio-9".to_vec()));
            assert_eq!(dst.find_notes("単語_9", &clock)?.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn rejects_traversal_corrupt_sha1_and_zstd_bomb() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);

        let mut col1 = Collection::open_in_memory(&clock)?;
        let mut media1 = InMemoryMediaStore::new();
        let traversal = build_path_traversal_apkg()?;
        assert!(matches!(
            import_apkg_bytes(&traversal, &mut col1, &mut media1, &clock),
            Err(MataError::InvalidInput(_))
        ));

        let mut col2 = Collection::open_in_memory(&clock)?;
        let mut media2 = InMemoryMediaStore::new();
        let corrupt = build_corrupt_media_sha1_apkg()?;
        assert!(matches!(
            import_apkg_bytes(&corrupt, &mut col2, &mut media2, &clock),
            Err(MataError::InvalidInput(_))
        ));

        let mut col3 = Collection::open_in_memory(&clock)?;
        let mut media3 = InMemoryMediaStore::new();
        let bomb = build_zstd_bomb_apkg()?;
        assert!(matches!(
            import_apkg_bytes(&bomb, &mut col3, &mut media3, &clock),
            Err(MataError::BoundExceeded {
                name: "package_media_file_bytes",
                ..
            })
        ));
        Ok(())
    }

    #[test]
    fn rejects_orphan_card_apkg_without_mutating_collection_or_media() -> MataResult<()> {
        use crate::collection::{NewNote, TemplateSpec};

        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(77);

        // Pre-populate destination collection + media store to verify atomicity on failure.
        let mut dst = Collection::open_in_memory(&clock)?;
        let nt_dst = dst.create_notetype(
            "Existing",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let (existing_note, _) = dst.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt_dst.id,
                fields: &["stay".to_string(), "intact".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        let mut dst_media = InMemoryMediaStore::new();
        dst_media.put_media("keep.mp3", b"keep-bytes")?;

        // Build an anki21b .apkg containing valid media plus an orphan card (missing note).
        let (bad_src, bad_media) =
            build_roundtrip_source(&mut DeterministicClock::new(1_700_000_000_000), 88)?;
        bad_src.anki_connection().execute(
            "INSERT INTO cards
             (id, nid, did, ord, mod, usn, type, queue, due, ivl, factor, reps, lapses, left, odue, odid, flags, data)
             VALUES (777777, 666666, 1, 0, 1700000000, -1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, '')",
            [],
        )?;
        let bad_pkg = export_apkg_bytes(&bad_src, &bad_media, PackageFormat::Anki21b)?;

        let err = import_apkg_bytes(&bad_pkg, &mut dst, &mut dst_media, &clock);
        assert!(
            matches!(err, Err(MataError::SchemaViolation(_))),
            "expected SchemaViolation for orphan card apkg, got {err:?}"
        );

        // Neither dst nor dst_media may have been mutated.
        assert_eq!(dst.find_notes("", &clock)?.len(), 1);
        assert!(dst.get_note(existing_note.id)?.is_some());
        assert!(dst.get_card(777777)?.is_none());
        assert_eq!(dst_media.list_media()?, vec!["keep.mp3".to_string()]);
        assert_eq!(
            dst_media.get_media("keep.mp3")?,
            Some(b"keep-bytes".to_vec())
        );
        assert_eq!(dst_media.get_media("clip.mp3")?, None);
        dst.sanity_check()?;
        Ok(())
    }

    #[test]
    fn legacy_v11_export_preserves_deck_desc_and_field_font_size() -> MataResult<()> {
        use crate::collection::TemplateSpec;

        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut src = Collection::open_in_memory(&clock)?;
        let deck = src.create_deck("CustomDeck", &clock)?;
        let custom_common = DeckCommon {
            study_collapsed: true,
            browser_collapsed: false,
            ..DeckCommon::default()
        };
        let custom_kind = DeckKind {
            kind: Some(deck_kind::Kind::Normal(NormalDeck {
                config_id: 1,
                description: "Deck description preserved".to_string(),
                ..NormalDeck::default()
            })),
        };
        src.anki_connection().execute(
            "UPDATE decks SET common = ?1, kind = ?2 WHERE id = ?3",
            (
                encode_deck_common(&custom_common),
                encode_deck_kind(&custom_kind),
                deck.id,
            ),
        )?;

        let nt = src.create_notetype(
            "CustomFont",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )?;
        let custom_field = FieldConfig {
            sticky: true,
            rtl: false,
            font_name: "Hiragino Sans".to_string(),
            font_size: 28,
            description: "Main expression".to_string(),
            plain_text: true,
            ..FieldConfig::default()
        };
        src.anki_connection().execute(
            "UPDATE fields SET config = ?1 WHERE ntid = ?2 AND ord = 0",
            (encode_field_config(&custom_field), nt.id),
        )?;

        let media = InMemoryMediaStore::new();
        let pkg = export_apkg_bytes(&src, &media, PackageFormat::LegacyAnki21)?;

        let mut dst = Collection::open_in_memory(&clock)?;
        let mut dst_media = InMemoryMediaStore::new();
        import_apkg_bytes(&pkg, &mut dst, &mut dst_media, &clock)?;

        let (common_blob, kind_blob): (Vec<u8>, Vec<u8>) = dst.anki_connection().query_row(
            "SELECT common, kind FROM decks WHERE id = ?1",
            [deck.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert!(decode_deck_common(&common_blob)?.study_collapsed);
        let Some(deck_kind::Kind::Normal(normal)) = decode_deck_kind(&kind_blob)?.kind else {
            panic!("imported deck must stay a normal deck");
        };
        assert_eq!(normal.description, "Deck description preserved");

        let field_blob: Vec<u8> = dst.anki_connection().query_row(
            "SELECT config FROM fields WHERE ntid = ?1 AND ord = 0",
            [nt.id],
            |r| r.get(0),
        )?;
        let decoded_field = decode_field_config(&field_blob)?;
        assert_eq!(decoded_field.font_name, "Hiragino Sans");
        assert_eq!(decoded_field.font_size, 28);
        assert!(decoded_field.sticky);
        assert_eq!(decoded_field.description, "Main expression");
        assert!(decoded_field.plain_text);
        Ok(())
    }

    fn tpl(name: &str, qfmt: &str, afmt: &str) -> TemplateSpec {
        TemplateSpec {
            name: name.to_string(),
            qfmt: qfmt.to_string(),
            afmt: afmt.to_string(),
        }
    }

    /// A one-note package whose notetype is named `nt_name` with `fields`, in deck `deck`.
    fn one_note_package(
        clock: &mut DeterministicClock,
        nt_name: &str,
        fields: &[&str],
        deck: &str,
        front: &str,
    ) -> MataResult<(Vec<u8>, i64)> {
        let mut src = Collection::open_in_memory(clock)?;
        let names: Vec<String> = fields.iter().map(|f| f.to_string()).collect();
        let nt = src.create_notetype(
            nt_name,
            &names,
            &[tpl(
                "Card 1",
                &format!("{{{{{}}}}}", fields[0]),
                "{{FrontSide}}",
            )],
            clock,
        )?;
        let deck = src.create_deck(deck, clock)?;
        let mut values: Vec<String> = vec![String::new(); fields.len()];
        values[0] = front.to_string();
        src.add_note(
            &NewNote {
                deck_id: deck.id,
                notetype_id: nt.id,
                fields: &values,
                tags: &[],
                allow_duplicate: false,
            },
            clock,
            &mut DeterministicRng::from_seed(7),
        )?;
        clock.advance_ms(10_000);
        Ok((
            export_apkg_bytes(&src, &InMemoryMediaStore::new(), PackageFormat::Anki21b)?,
            nt.id,
        ))
    }

    fn notetype_named(col: &Collection, name: &str) -> MataResult<Option<NotetypeRecord>> {
        Ok(col.list_notetypes()?.into_iter().find(|nt| nt.name == name))
    }

    #[test]
    fn import_renames_notetype_whose_name_clashes_with_a_different_id() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut dst = Collection::open_in_memory(&clock)?;
        dst.add_stock_notetypes(&clock)?;
        let stock = notetype_named(&dst, "Basic")?
            .ok_or_else(|| MataError::NotFound("stock Basic".to_string()))?;

        clock.advance_ms(1_000);
        let (bytes, src_ntid) = one_note_package(
            &mut clock,
            "Basic",
            &["Word", "Meaning", "Extra"],
            "Vocab",
            "猫",
        )?;
        assert_ne!(src_ntid, stock.id);
        let report = import_apkg_bytes(&bytes, &mut dst, &mut InMemoryMediaStore::new(), &clock)?;
        assert_eq!(report.notes_imported, 1);

        // The stock notetype survives untouched; the import is added as "Basic+".
        let basic = notetype_named(&dst, "Basic")?
            .ok_or_else(|| MataError::NotFound("Basic".to_string()))?;
        assert_eq!(
            (basic.id, basic.fields.clone()),
            (stock.id, stock.fields.clone())
        );
        let added = notetype_named(&dst, "Basic+")?
            .ok_or_else(|| MataError::NotFound("Basic+".to_string()))?;
        assert_eq!(added.id, src_ntid);
        assert_eq!(added.fields, vec!["Word", "Meaning", "Extra"]);
        let note_ids = dst.find_notes("猫", &clock)?;
        let note = dst
            .get_note(note_ids[0])?
            .ok_or_else(|| MataError::NotFound("note".to_string()))?;
        assert_eq!(note.notetype_id, src_ntid);
        dst.sanity_check()?;
        Ok(())
    }

    #[test]
    fn import_duplicates_same_id_with_different_schema_and_reuses_the_duplicate() -> MataResult<()>
    {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let (bytes, src_ntid) =
            one_note_package(&mut clock, "Vocab", &["Word", "Meaning"], "Default", "犬")?;
        let mut dst = Collection::open_in_memory(&clock)?;
        import_apkg_bytes(&bytes, &mut dst, &mut InMemoryMediaStore::new(), &clock)?;
        // As if Anki had imported it: with a recorded package version the note would
        // keep its local notetype and merge (format::upstream tests).
        let imported = dst.find_notes("犬", &clock)?;
        dst.forget_note_upstream(&imported, &clock)?;

        // The local copy's schema diverges (a field replaced: new name, no shared field
        // id; a mere rename keeps the id and the schema, as upstream), so the same
        // notetype id no longer has an equal schema: re-importing must not overwrite it.
        dst.anki_connection_mut().execute(
            "UPDATE fields SET name = 'Gloss', config = ?2 WHERE ntid = ?1 AND ord = 1",
            (
                src_ntid,
                crate::schema_proto::encode_field_config(
                    &crate::schema_proto::FieldConfig::default_preset(),
                ),
            ),
        )?;
        let report = import_apkg_bytes(&bytes, &mut dst, &mut InMemoryMediaStore::new(), &clock)?;
        assert_eq!(report.notes_imported, 1);
        let local = notetype_named(&dst, "Vocab")?
            .ok_or_else(|| MataError::NotFound("Vocab".to_string()))?;
        assert_eq!(local.id, src_ntid);
        assert_eq!(local.fields, vec!["Word", "Gloss"]);
        let dup = notetype_named(&dst, "Vocab+")?
            .ok_or_else(|| MataError::NotFound("Vocab+".to_string()))?;
        assert_ne!(dup.id, src_ntid);
        assert_eq!(dup.fields, vec!["Word", "Meaning"]);
        let note = dst
            .get_note(dst.find_notes("犬", &clock)?[0])?
            .ok_or_else(|| MataError::NotFound("note".to_string()))?;
        // Upstream skips a note whose notetype changed since it was imported
        // ("conflicting") rather than moving it to the duplicate.
        assert_eq!(
            note.notetype_id, src_ntid,
            "the existing note keeps its notetype"
        );
        assert_eq!(note.fields, vec!["犬", ""]);

        // A third import of the same original reuses the duplicate instead of adding
        // "Vocab++".
        import_apkg_bytes(&bytes, &mut dst, &mut InMemoryMediaStore::new(), &clock)?;
        assert!(notetype_named(&dst, "Vocab++")?.is_none());
        dst.sanity_check()?;
        Ok(())
    }

    #[test]
    fn import_shifts_review_due_days_between_collections_like_upstream() -> MataResult<()> {
        const DAY_MS: i64 = 86_400_000;
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let (bytes_src, _) =
            one_note_package(&mut clock, "Vocab", &["Word", "Meaning"], "Default", "猫")?;
        // Make the packaged card a review card due on day 5 of its collection.
        let mut src = Collection::open_in_memory(&clock)?;
        import_apkg_bytes(&bytes_src, &mut src, &mut InMemoryMediaStore::new(), &clock)?;
        src.anki_connection()
            .execute("UPDATE cards SET type = 2, queue = 2, due = 5, ivl = 3", [])?;
        for format in [PackageFormat::LegacyAnki21, PackageFormat::Anki21b] {
            let bytes = export_apkg_bytes(&src, &InMemoryMediaStore::new(), format)?;
            // Ten days later, into a collection created that day: the source is ten
            // days further along, so "due on its day 5" is day -5 here.
            let later = DeterministicClock::new(1_700_000_000_000 + 10 * DAY_MS);
            let mut dst = Collection::open_in_memory(&later)?;
            import_apkg_bytes(&bytes, &mut dst, &mut InMemoryMediaStore::new(), &later)?;
            let due: i64 = dst
                .anki_connection()
                .query_row("SELECT due FROM cards", [], |r| r.get(0))?;
            assert_eq!(due, -5, "{format:?}");
        }
        Ok(())
    }

    #[test]
    fn import_merges_decks_by_name_and_renames_kind_clashes() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut dst = Collection::open_in_memory(&clock)?;
        let local = dst.create_deck("Japanese::Vocab", &clock)?;
        clock.advance_ms(1_000);
        let (bytes, _) = one_note_package(
            &mut clock,
            "Vocab",
            &["Word", "Meaning"],
            "Japanese::Vocab",
            "魚",
        )?;
        import_apkg_bytes(&bytes, &mut dst, &mut InMemoryMediaStore::new(), &clock)?;

        let decks = dst.list_decks()?;
        assert_eq!(
            decks.iter().filter(|d| d.name == "Japanese::Vocab").count(),
            1,
            "same-named deck is merged, not duplicated: {decks:?}"
        );
        let note_id = dst.find_notes("魚", &clock)?[0];
        let cards = dst.list_cards_for_note(note_id)?;
        assert_eq!(
            cards[0].deck_id, local.id,
            "cards land in the existing deck"
        );

        // A filtered local deck with the incoming name forces a renamed import.
        let filtered = encode_deck_kind(&DeckKind {
            kind: Some(deck_kind::Kind::Filtered(Default::default())),
        });
        let mut dst2 = Collection::open_in_memory(&clock)?;
        let f = dst2.create_deck("Japanese", &clock)?;
        dst2.anki_connection_mut().execute(
            "UPDATE decks SET kind = ?1 WHERE id = ?2",
            (&filtered, f.id),
        )?;
        import_apkg_bytes(&bytes, &mut dst2, &mut InMemoryMediaStore::new(), &clock)?;
        let names: Vec<String> = dst2.list_decks()?.into_iter().map(|d| d.name).collect();
        assert!(names.contains(&"Japanese".to_string()));
        assert!(
            names
                .iter()
                .any(|n| n.starts_with("Japanese ") && n.ends_with("::Vocab")),
            "child follows its renamed parent: {names:?}"
        );
        dst2.sanity_check()?;
        Ok(())
    }

    #[test]
    fn imported_media_is_indexed_and_case_collisions_refuse_the_import() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let (src, src_media) = build_roundtrip_source(&mut clock, 5)?;
        let pkg = export_apkg_bytes(&src, &src_media, PackageFormat::Anki21b)?;

        let mut dst = Collection::open_in_memory(&clock)?;
        let mut dst_media = InMemoryMediaStore::new();
        import_apkg_bytes(&pkg, &mut dst, &mut dst_media, &clock)?;
        let entry = dst.media_entry("clip.mp3")?;
        assert_eq!(
            entry.map(|e| e.sha1),
            Some(crate::format::media::media_sha1(b"audio-5"))
        );
        assert!(
            dst.reconcile_media_index(&dst_media, &clock)?.is_empty(),
            "import stamped its writes"
        );

        let mut cased = Collection::open_in_memory(&clock)?;
        let mut cased_media = InMemoryMediaStore::new();
        cased
            .store_media(&mut cased_media, "Clip.mp3", b"mine", &clock)
            .map_err(MataError::from)?;
        let err = import_apkg_bytes(&pkg, &mut cased, &mut cased_media, &clock);
        assert!(
            matches!(&err, Err(MataError::MediaNameCollision(c)) if c.name == "clip.mp3" && c.existing == "Clip.mp3"),
            "{err:?}"
        );
        assert_eq!(cased_media.list_media()?, ["Clip.mp3"]);
        assert!(
            cased.find_notes("", &clock)?.is_empty(),
            "the import rolled back"
        );
        Ok(())
    }
}
