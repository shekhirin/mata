use std::collections::{BTreeMap, BTreeSet};
use std::io::{Cursor, Read, Write};

use prost::Message;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use sha1::{Digest, Sha1};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, DateTime, ZipArchive, ZipWriter};

use crate::collection::{
    ANKI_FIELD_SEPARATOR, CardRecord, Collection, compute_field_checksum, parse_anki_tags,
    strip_html_for_checksum, validate_card_state,
};
use crate::error::{MataError, MataResult};
use crate::media::{MediaStore, validate_media_filename};
use crate::platform::Clock;
use crate::schema::sanity_check_conn;
use crate::schema_proto::{
    DeckCommon, DeckConfigProto, DeckKind, FieldConfig, NormalDeck, NotetypeConfig,
    TemplateConfig, deck_kind, decode_deck_common, decode_deck_config, decode_deck_kind,
    decode_field_config, decode_notetype_config, decode_template_config, encode_deck_common,
    encode_deck_config, encode_deck_kind, encode_field_config, encode_notetype_config,
    encode_template_config,
};
use crate::sync_support::export_sqlite_bytes;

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

    let mut src_conn = Connection::open_in_memory()?;
    src_conn.deserialize_read_exact(
        rusqlite::MAIN_DB,
        Cursor::new(&sqlite_bytes),
        sqlite_bytes.len(),
        true,
    )?;

    let validated_media = match format {
        PackageFormat::Anki21b => extract_modern_media(&mut archive, &entry_names)?,
        PackageFormat::LegacyAnki21 => extract_legacy_media(&mut archive, &entry_names)?,
    };

    let mut report =
        merge_source_database(&src_conn, dst, format, clock, &validated_media, media)?;
    report.media_imported = validated_media.len();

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
        let meta = PackageMetadata::decode(meta_bytes.as_slice())
            .map_err(|err| MataError::InvalidInput(format!("invalid package meta protobuf: {err}")))?;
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
    let entry = archive
        .by_name(name)
        .map_err(|err| MataError::InvalidInput(format!("missing/invalid zip entry '{name}': {err}")))?;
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
        .map_err(|err| MataError::InvalidInput(format!("failed reading zip entry '{name}': {err}")))?;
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

    if has_v18_tables > 0 && col_ver >= 18 {
        merge_v18_database(src, dst, format, clock, validated_media, media)
    } else {
        merge_v11_database(src, dst, format, clock, validated_media, media)
    }
}

fn merge_v18_database(
    src: &Connection,
    dst: &mut Collection,
    format: PackageFormat,
    clock: &dyn Clock,
    validated_media: &[(String, Vec<u8>)],
    media: &mut dyn MediaStore,
) -> MataResult<ImportReport> {
    let mut decks_imported = 0usize;
    let mut notetypes_imported = 0usize;
    let mut notes_imported = 0usize;
    let mut cards_imported = 0usize;
    let mut revlog_imported = 0usize;

    let mod_ms = clock.now_epoch_ms();
    let tx = dst.anki_connection_mut().unchecked_transaction()?;

    {
        let mut stmt = src.prepare("SELECT id, name, mtime_secs, usn, config FROM deck_config")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        for row in rows {
            let (id, name, mtime_secs, config) = row?;
            tx.execute(
                "INSERT OR REPLACE INTO deck_config (id, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, -1, ?4)",
                (id, name, mtime_secs, config),
            )?;
        }
    }

    {
        let mut stmt = src.prepare("SELECT id, name, mtime_secs, common, kind FROM decks")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        for row in rows {
            let (id, name, mtime_secs, common, kind) = row?;
            tx.execute(
                "INSERT OR REPLACE INTO decks (id, name, mtime_secs, usn, common, kind)
                 VALUES (?1, ?2, ?3, -1, ?4, ?5)",
                (id, name, mtime_secs, common, kind),
            )?;
            decks_imported += 1;
        }
    }

    {
        let mut stmt = src.prepare("SELECT id, name, mtime_secs, config FROM notetypes")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        for row in rows {
            let (id, name, mtime_secs, config) = row?;
            tx.execute(
                "INSERT OR REPLACE INTO notetypes (id, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, -1, ?4)",
                (id, name, mtime_secs, config),
            )?;
            notetypes_imported += 1;
        }
    }

    {
        let mut stmt = src.prepare("SELECT ntid, ord, name, config FROM fields")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        for row in rows {
            let (ntid, ord, name, config) = row?;
            tx.execute(
                "INSERT OR REPLACE INTO fields (ntid, ord, name, config) VALUES (?1, ?2, ?3, ?4)",
                (ntid, ord, name, config),
            )?;
        }
    }

    {
        let mut stmt =
            src.prepare("SELECT ntid, ord, name, mtime_secs, config FROM templates")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        for row in rows {
            let (ntid, ord, name, mtime_secs, config) = row?;
            tx.execute(
                "INSERT OR REPLACE INTO templates (ntid, ord, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, ?4, -1, ?5)",
                (ntid, ord, name, mtime_secs, config),
            )?;
        }
    }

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
        let mut stmt = src.prepare(
            "SELECT id, guid, mid, mod, tags, flds, sfld, csum, flags, data FROM notes",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, String>(9)?,
            ))
        })?;
        for row in rows {
            let (id, guid, mid, mod_secs, tags, flds, sfld, csum, flags, data) = row?;
            let first_field = flds.split(ANKI_FIELD_SEPARATOR).next().unwrap_or(&sfld);
            let normalized_sfld = strip_html_for_checksum(first_field);
            let normalized_csum = if csum == 0 {
                compute_field_checksum(first_field)
            } else {
                csum
            };
            tx.execute(
                "INSERT OR REPLACE INTO notes
                 (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data)
                 VALUES (?1, ?2, ?3, ?4, -1, ?5, ?6, ?7, ?8, ?9, ?10)",
                (
                    id,
                    guid,
                    mid,
                    mod_secs,
                    &tags,
                    &flds,
                    &normalized_sfld,
                    normalized_csum,
                    flags,
                    data,
                ),
            )?;
            for tag in parse_anki_tags(&tags) {
                tx.execute(
                    "INSERT OR IGNORE INTO tags (tag, usn, collapsed, config) VALUES (?1, -1, 0, NULL)",
                    [tag],
                )?;
            }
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
            let card = row?;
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
        let mut stmt = src.prepare(
            "SELECT id, cid, ease, ivl, lastIvl, factor, time, type FROM revlog",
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
    for (name, bytes) in validated_media {
        media.put_media(name, bytes)?;
    }
    tx.commit()?;

    Ok(ImportReport {
        format,
        notes_imported,
        cards_imported,
        revlog_imported,
        decks_imported,
        notetypes_imported,
        media_imported: 0,
    })
}

fn merge_v11_database(
    src: &Connection,
    dst: &mut Collection,
    format: PackageFormat,
    clock: &dyn Clock,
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
    let tags_json: Value = serde_json::from_str(&tags_raw)
        .unwrap_or_else(|_| Value::Object(Map::new()));

    let mut decks_imported = 0usize;
    let mut notetypes_imported = 0usize;
    let mut notes_imported = 0usize;
    let mut cards_imported = 0usize;
    let mut revlog_imported = 0usize;

    let mod_ms = clock.now_epoch_ms();
    let tx = dst.anki_connection_mut().unchecked_transaction()?;

    for (id_str, val) in &dconf_json {
        let id: i64 = id_str.parse().map_err(|_| {
            MataError::InvalidInput(format!("invalid dconf id '{id_str}' in v11 package"))
        })?;
        let name = val
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Default");
        let mtime_secs = val
            .get("mod")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| clock.now_epoch_secs());
        let proto = DeckConfigProto {
            new_per_day: val
                .pointer("/new/perDay")
                .and_then(Value::as_u64)
                .unwrap_or(20) as u32,
            reviews_per_day: val
                .pointer("/rev/perDay")
                .and_then(Value::as_u64)
                .unwrap_or(200) as u32,
            max_taken: val.get("maxTaken").and_then(Value::as_u64).unwrap_or(60) as u32,
            autoplay: val.get("autoplay").and_then(Value::as_bool).unwrap_or(true),
            replayq: val.get("replayq").and_then(Value::as_bool).unwrap_or(true),
            ..DeckConfigProto::default()
        };
        tx.execute(
            "INSERT OR REPLACE INTO deck_config (id, name, mtime_secs, usn, config)
             VALUES (?1, ?2, ?3, -1, ?4)",
            (id, name, mtime_secs, encode_deck_config(&proto)),
        )?;
    }

    for (id_str, val) in &decks_json {
        let id: i64 = id_str.parse().map_err(|_| {
            MataError::InvalidInput(format!("invalid deck id '{id_str}' in v11 package"))
        })?;
        let name = val
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MataError::InvalidInput(format!("deck {id} missing name")))?;
        let mtime_secs = val
            .get("mod")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| clock.now_epoch_secs());
        let common = DeckCommon {
            study_collapsed: val.get("collapsed").and_then(Value::as_bool).unwrap_or(false),
            browser_collapsed: val
                .get("browserCollapsed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            last_deck_id: id,
            description: val
                .get("desc")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            markdown_description: false,
        };
        let conf_id = val.get("conf").and_then(Value::as_i64).unwrap_or(1);
        let is_dyn = val.get("dyn").and_then(Value::as_i64).unwrap_or(0) != 0;
        let kind = if is_dyn {
            DeckKind {
                kind: Some(deck_kind::Kind::Filtered(
                    crate::schema_proto::FilteredDeck {
                        reschedule: val.get("resched").and_then(Value::as_bool).unwrap_or(true),
                        delays: Vec::new(),
                    },
                )),
            }
        } else {
            DeckKind {
                kind: Some(deck_kind::Kind::Normal(NormalDeck {
                    config_id: conf_id,
                    extend_new: val.get("extendNew").and_then(Value::as_u64).unwrap_or(0) as u32,
                    extend_review: val.get("extendRev").and_then(Value::as_u64).unwrap_or(0) as u32,
                })),
            }
        };
        tx.execute(
            "INSERT OR REPLACE INTO decks (id, name, mtime_secs, usn, common, kind)
             VALUES (?1, ?2, ?3, -1, ?4, ?5)",
            (
                id,
                name,
                mtime_secs,
                encode_deck_common(&common),
                encode_deck_kind(&kind),
            ),
        )?;
        decks_imported += 1;
    }

    for (id_str, val) in &models_json {
        let id: i64 = id_str.parse().map_err(|_| {
            MataError::InvalidInput(format!("invalid model id '{id_str}' in v11 package"))
        })?;
        let name = val
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| MataError::InvalidInput(format!("model {id} missing name")))?;
        let mtime_secs = val
            .get("mod")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| clock.now_epoch_secs());

        let nt_cfg = NotetypeConfig {
            kind: val.get("type").and_then(Value::as_i64).unwrap_or(0) as i32,
            sort_field_idx: val.get("sortf").and_then(Value::as_u64).unwrap_or(0) as u32,
            css: val
                .get("css")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            latex_pre: val
                .get("latexPre")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            latex_post: val
                .get("latexPost")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            latex_svg: val
                .get("latexsvg")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            reqs: Vec::new(),
        };
        tx.execute(
            "INSERT OR REPLACE INTO notetypes (id, name, mtime_secs, usn, config)
             VALUES (?1, ?2, ?3, -1, ?4)",
            (id, name, mtime_secs, encode_notetype_config(&nt_cfg)),
        )?;

        let flds = val
            .get("flds")
            .and_then(Value::as_array)
            .ok_or_else(|| MataError::InvalidInput(format!("model {id} missing flds array")))?;
        if flds.is_empty() {
            return Err(MataError::InvalidInput(format!(
                "model {id} has zero fields"
            )));
        }
        for (idx, fld) in flds.iter().enumerate() {
            let ord = fld.get("ord").and_then(Value::as_i64).unwrap_or(idx as i64);
            let fname = fld
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| MataError::InvalidInput(format!("model {id} field missing name")))?;
            let fcfg = FieldConfig {
                sticky: fld.get("sticky").and_then(Value::as_bool).unwrap_or(false),
                rtl: fld.get("rtl").and_then(Value::as_bool).unwrap_or(false),
                font_name: fld
                    .get("font")
                    .and_then(Value::as_str)
                    .unwrap_or("Arial")
                    .to_string(),
                font_size: fld.get("size").and_then(Value::as_u64).unwrap_or(20) as u32,
                description: fld
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                plain_text: fld
                    .get("plainText")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                collapsed: fld
                    .get("collapsed")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                exclude_from_search: fld
                    .get("excludeFromSearch")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            tx.execute(
                "INSERT OR REPLACE INTO fields (ntid, ord, name, config) VALUES (?1, ?2, ?3, ?4)",
                (id, ord, fname, encode_field_config(&fcfg)),
            )?;
        }

        let tmpls = val
            .get("tmpls")
            .and_then(Value::as_array)
            .ok_or_else(|| MataError::InvalidInput(format!("model {id} missing tmpls array")))?;
        if tmpls.is_empty() {
            return Err(MataError::InvalidInput(format!(
                "model {id} has zero templates"
            )));
        }
        for (idx, tpl) in tmpls.iter().enumerate() {
            let ord = tpl.get("ord").and_then(Value::as_i64).unwrap_or(idx as i64);
            let tname = tpl
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    MataError::InvalidInput(format!("model {id} template missing name"))
                })?;
            let tcfg = TemplateConfig {
                q_format: tpl
                    .get("qfmt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                a_format: tpl
                    .get("afmt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                q_format_browser: tpl
                    .get("bqfmt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                a_format_browser: tpl
                    .get("bafmt")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                target_deck_id: tpl.get("did").and_then(Value::as_i64).unwrap_or(0),
                browser_font_name: tpl
                    .get("bfont")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                browser_font_size: tpl.get("bsize").and_then(Value::as_u64).unwrap_or(0) as u32,
            };
            tx.execute(
                "INSERT OR REPLACE INTO templates (ntid, ord, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, ?4, -1, ?5)",
                (id, ord, tname, mtime_secs, encode_template_config(&tcfg)),
            )?;
        }

        notetypes_imported += 1;
    }

    if let Some(tags_map) = tags_json.as_object() {
        for tag in tags_map.keys() {
            if !tag.is_empty() {
                tx.execute(
                    "INSERT OR IGNORE INTO tags (tag, usn, collapsed, config) VALUES (?1, -1, 0, NULL)",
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
            let first_field = flds.split(ANKI_FIELD_SEPARATOR).next().unwrap_or("");
            let sfld = strip_html_for_checksum(first_field);
            let csum = compute_field_checksum(first_field);
            tx.execute(
                "INSERT OR REPLACE INTO notes
                 (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data)
                 VALUES (?1, ?2, ?3, ?4, -1, ?5, ?6, ?7, ?8, ?9, ?10)",
                (id, guid, mid, mod_secs, &tags, &flds, &sfld, csum, flags, data),
            )?;
            for tag in parse_anki_tags(&tags) {
                tx.execute(
                    "INSERT OR IGNORE INTO tags (tag, usn, collapsed, config) VALUES (?1, -1, 0, NULL)",
                    [tag],
                )?;
            }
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
            let card = row?;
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
        let mut stmt = src.prepare(
            "SELECT id, cid, ease, ivl, lastIvl, factor, time, type FROM revlog",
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
    for (name, bytes) in validated_media {
        media.put_media(name, bytes)?;
    }
    tx.commit()?;

    Ok(ImportReport {
        format,
        notes_imported,
        cards_imported,
        revlog_imported,
        decks_imported,
        notetypes_imported,
        media_imported: 0,
    })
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

    let mut dconf_map = Map::new();
    {
        let mut stmt = src.prepare("SELECT id, name, mtime_secs, config FROM deck_config ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        for row in rows {
            let (id, name, mtime_secs, blob) = row?;
            let cfg = decode_deck_config(&blob)?;
            dconf_map.insert(
                id.to_string(),
                json!({
                    "id": id,
                    "name": name,
                    "mod": mtime_secs,
                    "usn": -1,
                    "maxTaken": cfg.max_taken,
                    "autoplay": cfg.autoplay,
                    "replayq": cfg.replayq,
                    "new": { "perDay": cfg.new_per_day },
                    "rev": { "perDay": cfg.reviews_per_day },
                }),
            );
        }
    }

    let mut decks_map = Map::new();
    {
        let mut stmt =
            src.prepare("SELECT id, name, mtime_secs, common, kind FROM decks ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
                r.get::<_, Vec<u8>>(4)?,
            ))
        })?;
        for row in rows {
            let (id, name, mtime_secs, common_blob, kind_blob) = row?;
            let common = decode_deck_common(&common_blob)?;
            let kind = decode_deck_kind(&kind_blob)?;
            let (is_dyn, conf_id) = match kind.kind {
                Some(deck_kind::Kind::Filtered(_)) => (1i64, 1i64),
                Some(deck_kind::Kind::Normal(n)) => (0i64, n.config_id),
                None => (0i64, 1i64),
            };
            decks_map.insert(
                id.to_string(),
                json!({
                    "id": id,
                    "name": name,
                    "mod": mtime_secs,
                    "usn": -1,
                    "conf": conf_id,
                    "dyn": is_dyn,
                    "collapsed": common.study_collapsed,
                    "browserCollapsed": common.browser_collapsed,
                    "desc": common.description,
                }),
            );
        }
    }

    let mut models_map = Map::new();
    {
        let mut stmt = src.prepare("SELECT id, name, mtime_secs, config FROM notetypes ORDER BY id ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })?;
        for row in rows {
            let (id, name, mtime_secs, cfg_blob) = row?;
            let nt_cfg = decode_notetype_config(&cfg_blob)?;

            let mut f_stmt =
                src.prepare("SELECT ord, name, config FROM fields WHERE ntid = ?1 ORDER BY ord ASC")?;
            let f_rows = f_stmt.query_map([id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?;
            let mut flds_json = Vec::new();
            for f in f_rows {
                let (ord, fname, fblob) = f?;
                let fcfg = decode_field_config(&fblob)?;
                let font_name = if fcfg.font_name.is_empty() {
                    "Arial"
                } else {
                    fcfg.font_name.as_str()
                };
                let font_size = if fcfg.font_size == 0 {
                    20
                } else {
                    fcfg.font_size
                };
                flds_json.push(json!({
                    "name": fname,
                    "ord": ord,
                    "sticky": fcfg.sticky,
                    "rtl": fcfg.rtl,
                    "font": font_name,
                    "size": font_size,
                    "description": fcfg.description,
                    "plainText": fcfg.plain_text,
                    "collapsed": fcfg.collapsed,
                    "excludeFromSearch": fcfg.exclude_from_search,
                }));
            }

            let mut t_stmt =
                src.prepare("SELECT ord, name, config FROM templates WHERE ntid = ?1 ORDER BY ord ASC")?;
            let t_rows = t_stmt.query_map([id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Vec<u8>>(2)?,
                ))
            })?;
            let mut tmpls_json = Vec::new();
            for t in t_rows {
                let (ord, tname, tblob) = t?;
                let (tcfg, _) = decode_template_config(&tname, &tblob)?;
                tmpls_json.push(json!({
                    "name": tname,
                    "ord": ord,
                    "qfmt": tcfg.q_format,
                    "afmt": tcfg.a_format,
                    "bqfmt": tcfg.q_format_browser,
                    "bafmt": tcfg.a_format_browser,
                }));
            }

            models_map.insert(
                id.to_string(),
                json!({
                    "id": id,
                    "name": name,
                    "mod": mtime_secs,
                    "usn": -1,
                    "type": nt_cfg.kind,
                    "sortf": nt_cfg.sort_field_idx,
                    "css": nt_cfg.css,
                    "latexPre": nt_cfg.latex_pre,
                    "latexPost": nt_cfg.latex_post,
                    "flds": flds_json,
                    "tmpls": tmpls_json,
                }),
            );
        }
    }

    let (crt, mod_ms, scm, ls): (i64, i64, i64, i64) = src.query_row(
        "SELECT crt, mod, scm, ls FROM col WHERE id = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    v11.execute(
        "INSERT INTO col (id, crt, mod, scm, ver, dty, usn, ls, conf, models, decks, dconf, tags)
         VALUES (1, ?1, ?2, ?3, 11, 0, -1, ?4, '{}', ?5, ?6, ?7, '{}')",
        (
            crt,
            mod_ms,
            scm,
            ls,
            serde_json::to_string(&models_map)?,
            serde_json::to_string(&decks_map)?,
            serde_json::to_string(&dconf_map)?,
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
                r.get::<_, String>(7)?,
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
                (id, guid, mid, mod_s, usn, tags, flds, sfld, csum, flags, data),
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
            &["Word".to_string(), "Reading".to_string(), "Meaning".to_string()],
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
    use crate::media::InMemoryMediaStore;
    use crate::platform::{DeterministicClock, DeterministicRng};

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
        assert_eq!(media.get_media("kanji.png")?, Some(b"\x89PNG-kanji".to_vec()));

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
        assert_eq!(media.get_media("drink.mp3")?, Some(b"zstd-audio-bytes".to_vec()));
        assert_eq!(media.get_media("cup.png")?, Some(b"raw-image-bytes".to_vec()));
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
            assert_eq!(bytes_a, bytes_b, "export must be deterministic for {format:?}");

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
        let (bad_src, bad_media) = build_roundtrip_source(&mut DeterministicClock::new(1_700_000_000_000), 88)?;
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
        assert_eq!(dst_media.get_media("keep.mp3")?, Some(b"keep-bytes".to_vec()));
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
            last_deck_id: deck.id,
            description: "Deck description preserved".to_string(),
            markdown_description: false,
        };
        src.anki_connection().execute(
            "UPDATE decks SET common = ?1 WHERE id = ?2",
            (encode_deck_common(&custom_common), deck.id),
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
            collapsed: false,
            exclude_from_search: false,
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

        let common_blob: Vec<u8> = dst.anki_connection().query_row(
            "SELECT common FROM decks WHERE id = ?1",
            [deck.id],
            |r| r.get(0),
        )?;
        let decoded_common = decode_deck_common(&common_blob)?;
        assert_eq!(decoded_common.description, "Deck description preserved");
        assert!(decoded_common.study_collapsed);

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
}

