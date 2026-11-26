#[cfg(not(feature = "core-api"))]
pub fn dispatch(cmd: &str) -> std::process::ExitCode {
    crate::emit_err(
        "FeatureNotEnabled",
        format!(
            "subcommand `{cmd}` requires compiling mata-e2e-driver with `--features core-api`"
        ),
    )
}

#[cfg(feature = "core-api")]
mod enabled {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::process::ExitCode;

    use mata_core::media::{FsMediaStore, InMemoryMediaStore, MediaStore};
    use mata_core::package::{
        MediaEntries, MediaEntry, PackageFormat, PackageMetadata, export_apkg_bytes,
        import_apkg_bytes,
    };
    use mata_core::sync_support::{
        ChunkCursor, CollectionChanges, GraveBatch, SanityCheckCounts, SyncChunkData,
        apply_changes, apply_chunk, apply_graves, compute_sanity_counts, export_sqlite_bytes,
        extract_changes_since_usn, extract_chunk, extract_graves_since_usn, mark_synced,
        replace_from_sqlite_bytes,
    };
    use mata_core::{
        Clock, Collection, DeterministicClock, DeterministicRng, DuplicateScope, MataError,
        MataResult, NewNote, RenderContext, ReviewCommit, ReviewKind, RevlogInterval,
        RwkvStateRecord, TemplateSpec, render_template, verify_schema_v18,
    };
    use prost::Message;
    use serde::{Deserialize, Serialize};

    use crate::{emit_err, emit_ok, read_stdin_json};

    fn map_mata_err(err: MataError) -> ExitCode {
        let kind = match &err {
            MataError::InvalidInput(_) => "InvalidInput",
            MataError::SchemaViolation(_) => "SchemaViolation",
            MataError::NotFound(_) => "NotFound",
            MataError::DuplicateNote { .. } => "DuplicateNote",
            MataError::BoundExceeded { .. } => "BoundExceeded",
            MataError::Template(_) => "Template",
            MataError::Storage(_) => "Storage",
            MataError::Serialization(_) => "Serialization",
            MataError::Io(_) => "IoError",
            #[allow(unreachable_patterns)]
            _ => "MataError",
        };
        emit_err(kind, err.to_string())
    }

    fn open_collection_at(
        anki_db_path: &str,
        sidecar_db_path: &str,
        clock_ms: i64,
    ) -> MataResult<(Collection, DeterministicClock)> {
        let clock = DeterministicClock::new(clock_ms);
        let col = Collection::open_files(
            PathBuf::from(anki_db_path).as_path(),
            PathBuf::from(sidecar_db_path).as_path(),
            &clock,
        )?;
        Ok((col, clock))
    }

    #[derive(Deserialize)]
    struct ImportApkgReq {
        apkg_path: String,
        anki_db_path: String,
        sidecar_db_path: String,
        media_dir: String,
        #[serde(default = "default_clock_ms")]
        clock_ms: i64,
    }

    fn default_clock_ms() -> i64 {
        1_700_000_000_000
    }

    #[derive(Serialize)]
    struct ImportApkgResp {
        report: serde_json::Value,
        media_files: Vec<String>,
    }

    fn cmd_import_apkg() -> ExitCode {
        let req: ImportApkgReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let bytes = match fs::read(&req.apkg_path) {
            Ok(b) => b,
            Err(e) => return emit_err("IoError", format!("failed to read {}: {e}", req.apkg_path)),
        };
        let (mut col, clock) =
            match open_collection_at(&req.anki_db_path, &req.sidecar_db_path, req.clock_ms) {
                Ok(v) => v,
                Err(e) => return map_mata_err(e),
            };
        let mut media = match FsMediaStore::open_dir(PathBuf::from(&req.media_dir).as_path()) {
            Ok(m) => m,
            Err(e) => return map_mata_err(e),
        };
        match import_apkg_bytes(&bytes, &mut col, &mut media, &clock) {
            Ok(report) => {
                let media_files = match media.list_media() {
                    Ok(list) => list,
                    Err(e) => return map_mata_err(e),
                };
                let format_str = match report.format {
                    PackageFormat::LegacyAnki21 => "LegacyAnki21",
                    PackageFormat::Anki21b => "Anki21b",
                };
                let report_val = serde_json::json!({
                    "format": format_str,
                    "notes_imported": report.notes_imported,
                    "cards_imported": report.cards_imported,
                    "revlog_imported": report.revlog_imported,
                    "decks_imported": report.decks_imported,
                    "notetypes_imported": report.notetypes_imported,
                    "media_imported": report.media_imported,
                });
                emit_ok(ImportApkgResp {
                    report: report_val,
                    media_files,
                })
            }
            Err(e) => map_mata_err(e),
        }
    }

    #[derive(Deserialize)]
    struct ExportApkgReq {
        anki_db_path: String,
        sidecar_db_path: String,
        media_dir: String,
        out_apkg_path: String,
        format: String,
        #[serde(default = "default_clock_ms")]
        clock_ms: i64,
    }

    fn cmd_export_apkg() -> ExitCode {
        let req: ExportApkgReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let fmt = match req.format.as_str() {
            "anki2" | "anki21" => PackageFormat::LegacyAnki21,
            "anki21b" | "v3" => PackageFormat::Anki21b,
            other => {
                return emit_err("InvalidInput", format!("unknown package format: {other}"));
            }
        };
        let (col, _clock) =
            match open_collection_at(&req.anki_db_path, &req.sidecar_db_path, req.clock_ms) {
                Ok(v) => v,
                Err(e) => return map_mata_err(e),
            };
        let media = match FsMediaStore::open_dir(PathBuf::from(&req.media_dir).as_path()) {
            Ok(m) => m,
            Err(e) => return map_mata_err(e),
        };
        match export_apkg_bytes(&col, &media, fmt) {
            Ok(bytes) => {
                if let Err(e) = fs::write(&req.out_apkg_path, &bytes) {
                    return emit_err("IoError", format!("failed to write {}: {e}", req.out_apkg_path));
                }
                emit_ok(serde_json::json!({
                    "out_apkg_path": req.out_apkg_path,
                    "byte_len": bytes.len()
                }))
            }
            Err(e) => map_mata_err(e),
        }
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum CodecMetaReq {
        Decode { bytes_hex: String },
        Encode { version: u32 },
        Roundtrip { bytes_hex: String },
    }

    fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
        let clean = s.trim();
        if !clean.len().is_multiple_of(2) {
            return Err("hex string length must be even".to_string());
        }
        let mut out = Vec::with_capacity(clean.len() / 2);
        let bytes = clean.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            let chunk = std::str::from_utf8(&bytes[i..i + 2]).map_err(|e| e.to_string())?;
            let val = u8::from_str_radix(chunk, 16).map_err(|e| e.to_string())?;
            out.push(val);
            i += 2;
        }
        Ok(out)
    }

    fn encode_hex(bytes: &[u8]) -> String {
        let mut s = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    fn cmd_codec_meta() -> ExitCode {
        let req: CodecMetaReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match req {
            CodecMetaReq::Decode { bytes_hex } => {
                let raw = match decode_hex(&bytes_hex) {
                    Ok(b) => b,
                    Err(e) => return emit_err("DriverInput", e),
                };
                match PackageMetadata::decode(raw.as_slice()) {
                    Ok(meta) => emit_ok(serde_json::json!({ "version": meta.version })),
                    Err(e) => emit_err(
                        "InvalidInput",
                        format!("invalid PackageMetadata protobuf: {e}"),
                    ),
                }
            }
            CodecMetaReq::Encode { version } => {
                let ver = match version {
                    1..=3 => version as i32,
                    other => {
                        return emit_err("InvalidInput", format!("unsupported version: {other}"));
                    }
                };
                let meta = PackageMetadata { version: ver };
                let bytes = meta.encode_to_vec();
                emit_ok(serde_json::json!({ "bytes_hex": encode_hex(&bytes) }))
            }
            CodecMetaReq::Roundtrip { bytes_hex } => {
                let raw = match decode_hex(&bytes_hex) {
                    Ok(b) => b,
                    Err(e) => return emit_err("DriverInput", e),
                };
                match PackageMetadata::decode(raw.as_slice()) {
                    Ok(meta) => {
                        let reencoded = meta.encode_to_vec();
                        emit_ok(serde_json::json!({
                            "version": meta.version,
                            "bytes_hex": encode_hex(&reencoded),
                        }))
                    }
                    Err(e) => emit_err(
                        "InvalidInput",
                        format!("invalid PackageMetadata protobuf: {e}"),
                    ),
                }
            }
        }
    }

    #[derive(Deserialize)]
    struct MediaEntryDto {
        name: String,
        size: u32,
        sha1_hex: String,
        #[serde(default)]
        legacy_zip_filename: Option<serde_json::Value>,
    }

    fn parse_legacy_zip_filename(val: Option<serde_json::Value>) -> Result<Option<u32>, String> {
        match val {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::Number(n)) => n
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .map(Some)
                .ok_or_else(|| format!("legacy_zip_filename out of u32 range: {n}")),
            Some(serde_json::Value::String(s)) => s
                .trim()
                .parse::<u32>()
                .map(Some)
                .map_err(|e| format!("invalid legacy_zip_filename '{s}': {e}")),
            Some(other) => Err(format!("invalid legacy_zip_filename value: {other}")),
        }
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum CodecMediaReq {
        Decode { bytes_hex: String },
        Encode { entries: Vec<MediaEntryDto> },
    }

    fn cmd_codec_media() -> ExitCode {
        let req: CodecMediaReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match req {
            CodecMediaReq::Decode { bytes_hex } => {
                let raw = match decode_hex(&bytes_hex) {
                    Ok(b) => b,
                    Err(e) => return emit_err("DriverInput", e),
                };
                match MediaEntries::decode(raw.as_slice()) {
                    Ok(entries) => {
                        let items: Vec<serde_json::Value> = entries
                            .entries
                            .into_iter()
                            .map(|entry| {
                                serde_json::json!({
                                    "name": entry.name,
                                    "size": entry.size,
                                    "sha1_hex": encode_hex(&entry.sha1),
                                    "legacy_zip_filename": entry.legacy_zip_filename.map(|n| n.to_string()),
                                })
                            })
                            .collect();
                        emit_ok(serde_json::json!({ "entries": items }))
                    }
                    Err(e) => emit_err(
                        "InvalidInput",
                        format!("invalid MediaEntries protobuf: {e}"),
                    ),
                }
            }
            CodecMediaReq::Encode { entries } => {
                let mut converted = Vec::with_capacity(entries.len());
                for item in entries {
                    let sha1 = match decode_hex(&item.sha1_hex) {
                        Ok(b) => b,
                        Err(e) => return emit_err("DriverInput", e),
                    };
                    let legacy_zip_filename =
                        match parse_legacy_zip_filename(item.legacy_zip_filename) {
                            Ok(v) => v,
                            Err(e) => return emit_err("InvalidInput", e),
                        };
                    converted.push(MediaEntry {
                        name: item.name,
                        size: item.size,
                        sha1,
                        legacy_zip_filename,
                    });
                }
                let container = MediaEntries { entries: converted };
                let bytes = container.encode_to_vec();
                emit_ok(serde_json::json!({ "bytes_hex": encode_hex(&bytes) }))
            }
        }
    }

    #[derive(Deserialize)]
    struct InitOpenReq {
        anki_db_path: String,
        sidecar_db_path: String,
        #[serde(default = "default_clock_ms")]
        clock_ms: i64,
    }

    fn cmd_init_open() -> ExitCode {
        let req: InitOpenReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match open_collection_at(&req.anki_db_path, &req.sidecar_db_path, req.clock_ms) {
            Ok((col, _)) => {
                if let Err(e) = col.sanity_check() {
                    return map_mata_err(e);
                }
                let decks = match col.list_decks() {
                    Ok(d) => d,
                    Err(e) => return map_mata_err(e),
                };
                emit_ok(serde_json::json!({ "decks": decks }))
            }
            Err(e) => map_mata_err(e),
        }
    }

    #[derive(Deserialize)]
    struct VerifySchemaReq {
        anki_db_path: String,
        sidecar_db_path: Option<String>,
        #[serde(default = "default_clock_ms")]
        clock_ms: i64,
    }

    fn cmd_verify_schema() -> ExitCode {
        let req: VerifySchemaReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        if let Some(sidecar_path) = req.sidecar_db_path {
            match open_collection_at(&req.anki_db_path, &sidecar_path, req.clock_ms) {
                Ok((col, _)) => match col.sanity_check() {
                    Ok(()) => emit_ok(serde_json::json!({ "valid": true })),
                    Err(e) => map_mata_err(e),
                },
                Err(e) => map_mata_err(e),
            }
        } else {
            let conn = match rusqlite::Connection::open(&req.anki_db_path) {
                Ok(c) => c,
                Err(e) => return emit_err("Storage", e.to_string()),
            };
            match verify_schema_v18(&conn) {
                Ok(()) => emit_ok(serde_json::json!({ "valid": true })),
                Err(e) => map_mata_err(e),
            }
        }
    }

    #[derive(Deserialize)]
    struct TemplateInput {
        name: String,
        qfmt: String,
        afmt: String,
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum CrudNoteReq {
        CreateDeck {
            anki_db_path: String,
            sidecar_db_path: String,
            name: String,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        CreateNotetype {
            anki_db_path: String,
            sidecar_db_path: String,
            name: String,
            fields: Vec<String>,
            templates: Vec<TemplateInput>,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        CanAddNote {
            anki_db_path: String,
            sidecar_db_path: String,
            deck_id: i64,
            notetype_id: i64,
            fields: Vec<String>,
            tags: Vec<String>,
            allow_duplicate: bool,
            scope_kind: String,
            scope_deck_name: Option<String>,
            #[serde(default)]
            check_children: bool,
            #[serde(default)]
            check_all_models: bool,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        AddNote {
            anki_db_path: String,
            sidecar_db_path: String,
            deck_id: i64,
            notetype_id: i64,
            fields: Vec<String>,
            tags: Vec<String>,
            allow_duplicate: bool,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
            #[serde(default = "default_seed")]
            rng_seed: u64,
        },
        GetNote {
            anki_db_path: String,
            sidecar_db_path: String,
            note_id: i64,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        GetCard {
            anki_db_path: String,
            sidecar_db_path: String,
            card_id: i64,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        UpdateNoteFields {
            anki_db_path: String,
            sidecar_db_path: String,
            note_id: i64,
            fields: Vec<String>,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        DeleteNotes {
            anki_db_path: String,
            sidecar_db_path: String,
            note_ids: Vec<i64>,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        AddTags {
            anki_db_path: String,
            sidecar_db_path: String,
            note_ids: Vec<i64>,
            tags: Vec<String>,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        RemoveTags {
            anki_db_path: String,
            sidecar_db_path: String,
            note_ids: Vec<i64>,
            tags: Vec<String>,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ListTags {
            anki_db_path: String,
            sidecar_db_path: String,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        RenderTemplate {
            template: String,
            fields: BTreeMap<String, String>,
            #[serde(default)]
            tags: Vec<String>,
            cloze_ord: Option<usize>,
            front_side: Option<String>,
            #[serde(default)]
            reveal_cloze: bool,
        },
    }

    fn default_seed() -> u64 {
        42
    }

    fn cmd_crud_note() -> ExitCode {
        let req: CrudNoteReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match req {
            CrudNoteReq::CreateDeck {
                anki_db_path,
                sidecar_db_path,
                name,
                clock_ms,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.create_deck(&name, &clock) {
                    Ok(deck) => emit_ok(deck),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::CreateNotetype {
                anki_db_path,
                sidecar_db_path,
                name,
                fields,
                templates,
                clock_ms,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                let specs: Vec<TemplateSpec> = templates
                    .into_iter()
                    .map(|t| TemplateSpec {
                        name: t.name,
                        qfmt: t.qfmt,
                        afmt: t.afmt,
                    })
                    .collect();
                match col.create_notetype(&name, &fields, &specs, &clock) {
                    Ok(nt) => emit_ok(nt),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::CanAddNote {
                anki_db_path,
                sidecar_db_path,
                deck_id,
                notetype_id,
                fields,
                tags,
                allow_duplicate,
                scope_kind,
                scope_deck_name,
                check_children,
                check_all_models,
                clock_ms,
            } => {
                let (col, _clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                let scope = match scope_kind.as_str() {
                    "collection" => DuplicateScope::Collection { check_all_models },
                    "deck" => DuplicateScope::Deck {
                        deck_name: scope_deck_name,
                        check_children,
                        check_all_models,
                    },
                    other => {
                        return emit_err("InvalidInput", format!("unknown scope_kind: {other}"));
                    }
                };
                let note = NewNote {
                    deck_id,
                    notetype_id,
                    fields: &fields,
                    tags: &tags,
                    allow_duplicate,
                };
                match col.can_add_note(&note, allow_duplicate, scope) {
                    Ok(Ok(())) => emit_ok(serde_json::json!({ "can_add": true, "error": null })),
                    Ok(Err(reason)) => {
                        emit_ok(serde_json::json!({ "can_add": false, "error": reason }))
                    }
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::AddNote {
                anki_db_path,
                sidecar_db_path,
                deck_id,
                notetype_id,
                fields,
                tags,
                allow_duplicate,
                clock_ms,
                rng_seed,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                let mut rng = DeterministicRng::from_seed(rng_seed);
                let note = NewNote {
                    deck_id,
                    notetype_id,
                    fields: &fields,
                    tags: &tags,
                    allow_duplicate,
                };
                match col.add_note(&note, &clock, &mut rng) {
                    Ok((note_rec, cards)) => emit_ok(serde_json::json!({
                        "note": note_rec,
                        "cards": cards,
                    })),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::GetNote {
                anki_db_path,
                sidecar_db_path,
                note_id,
                clock_ms,
            } => {
                let (col, _clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.get_note(note_id) {
                    Ok(note) => emit_ok(note),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::GetCard {
                anki_db_path,
                sidecar_db_path,
                card_id,
                clock_ms,
            } => {
                let (col, _clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.get_card(card_id) {
                    Ok(card) => emit_ok(card),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::UpdateNoteFields {
                anki_db_path,
                sidecar_db_path,
                note_id,
                fields,
                clock_ms,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.update_note_fields(note_id, &fields, &clock) {
                    Ok(note) => emit_ok(serde_json::json!({ "updated": true, "note": note })),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::DeleteNotes {
                anki_db_path,
                sidecar_db_path,
                note_ids,
                clock_ms,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.delete_notes(&note_ids, &clock) {
                    Ok(report) => emit_ok(serde_json::json!({
                        "deleted": {
                            "deleted_notes": report.deleted_notes,
                            "deleted_cards": report.deleted_cards,
                        }
                    })),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::AddTags {
                anki_db_path,
                sidecar_db_path,
                note_ids,
                tags,
                clock_ms,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.add_tags(&note_ids, &tags, &clock) {
                    Ok(()) => emit_ok(serde_json::json!({ "ok": true })),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::RemoveTags {
                anki_db_path,
                sidecar_db_path,
                note_ids,
                tags,
                clock_ms,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.remove_tags(&note_ids, &tags, &clock) {
                    Ok(()) => emit_ok(serde_json::json!({ "ok": true })),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::ListTags {
                anki_db_path,
                sidecar_db_path,
                clock_ms,
            } => {
                let (col, _clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.list_tags() {
                    Ok(tags) => emit_ok(tags),
                    Err(e) => map_mata_err(e),
                }
            }
            CrudNoteReq::RenderTemplate {
                template,
                fields,
                tags: _tags,
                cloze_ord,
                front_side,
                reveal_cloze,
            } => {
                let cloze_ordinal = match cloze_ord {
                    Some(ord) => match u32::try_from(ord) {
                        Ok(v) => Some(v),
                        Err(_) => {
                            return emit_err(
                                "InvalidInput",
                                format!("cloze_ord {ord} exceeds u32::MAX"),
                            );
                        }
                    },
                    None => None,
                };
                let ctx = RenderContext {
                    fields: &fields,
                    front_side: front_side.as_deref(),
                    cloze_ordinal,
                    reveal_cloze,
                };
                match render_template(&template, &ctx) {
                    Ok(rendered) => emit_ok(serde_json::json!({ "rendered": rendered })),
                    Err(e) => map_mata_err(e),
                }
            }
        }
    }

    #[derive(Deserialize)]
    struct RwkvStateDto {
        scope_kind: i64,
        scope_id: i64,
        model_hash: String,
        last_revlog_id: i64,
        state_blob_hex: String,
    }

    /// Review input in the harness's flat JSON shape. `rev_type` is `revlog.type`;
    /// `revlog_ivl`/`revlog_last_ivl` are signed `revlog` values (negative = seconds) and
    /// default to `next_ivl` read the same way and to upstream's interval of the state the
    /// card is answered in.
    #[derive(Deserialize)]
    struct ReviewCommitDto {
        card_id: i64,
        now_epoch_ms: i64,
        ease: i64,
        rev_type: i64,
        time_ms: i64,
        #[serde(default)]
        revlog_ivl: Option<i64>,
        #[serde(default)]
        revlog_last_ivl: Option<i64>,
        next_card_type: i64,
        next_queue: i64,
        next_due: i64,
        next_ivl: i64,
        next_factor: i64,
        next_reps: i64,
        next_lapses: i64,
        next_left: i64,
    }

    fn review_commit(col: &Collection, dto: ReviewCommitDto) -> MataResult<ReviewCommit> {
        let invalid = |what: &str, v: i64| MataError::InvalidInput(format!("invalid {what} {v}"));
        let kind = ReviewKind::from_revlog_type(dto.rev_type)
            .ok_or_else(|| invalid("review type (expected 0..=3)", dto.rev_type))?;
        let revlog_ivl = match dto.revlog_ivl {
            Some(v) => {
                RevlogInterval::from_revlog_value(v).ok_or_else(|| invalid("revlog_ivl", v))?
            }
            // Legacy payloads carried one signed interval for both the card and the revlog.
            None => RevlogInterval::from_revlog_value(dto.next_ivl)
                .ok_or_else(|| invalid("next_ivl", dto.next_ivl))?,
        };
        let revlog_last_ivl = match dto.revlog_last_ivl {
            Some(v) => {
                RevlogInterval::from_revlog_value(v).ok_or_else(|| invalid("revlog_last_ivl", v))?
            }
            None => match col.get_card(dto.card_id)? {
                Some(card) => col.answered_state_interval(&card)?,
                None => return Err(MataError::NotFound(format!("card {}", dto.card_id))),
            },
        };
        Ok(ReviewCommit {
            card_id: dto.card_id,
            now_epoch_ms: dto.now_epoch_ms,
            ease: dto.ease,
            kind,
            time_ms: dto.time_ms,
            revlog_ivl,
            revlog_last_ivl,
            next_card_type: dto.next_card_type,
            next_queue: dto.next_queue,
            next_due: dto.next_due,
            next_ivl: dto.next_ivl,
            next_factor: dto.next_factor,
            next_reps: dto.next_reps,
            next_lapses: dto.next_lapses,
            next_left: dto.next_left,
        })
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum ReviewUndoReq {
        CommitReview {
            anki_db_path: String,
            sidecar_db_path: String,
            review: Box<ReviewCommitDto>,
            rwkv_state: Option<RwkvStateDto>,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        UndoLastReview {
            anki_db_path: String,
            sidecar_db_path: String,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ClearUndoCheckpoints {
            anki_db_path: String,
            sidecar_db_path: String,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
    }

    fn cmd_review_undo() -> ExitCode {
        let req: ReviewUndoReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match req {
            ReviewUndoReq::CommitReview {
                anki_db_path,
                sidecar_db_path,
                review,
                rwkv_state,
                clock_ms,
            } => {
                let (mut col, _clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                let state_rec = match rwkv_state {
                    Some(dto) => {
                        let blob = match decode_hex(&dto.state_blob_hex) {
                            Ok(b) => b,
                            Err(e) => return emit_err("DriverInput", e),
                        };
                        Some(RwkvStateRecord {
                            scope_kind: dto.scope_kind,
                            scope_id: dto.scope_id,
                            model_hash: dto.model_hash,
                            last_revlog_id: dto.last_revlog_id,
                            state_blob: blob,
                        })
                    }
                    None => None,
                };
                let review = match review_commit(&col, *review) {
                    Ok(r) => r,
                    Err(e) => return map_mata_err(e),
                };
                match col.commit_review(review, state_rec.as_ref()) {
                    Ok(rec) => emit_ok(rec),
                    Err(e) => map_mata_err(e),
                }
            }
            ReviewUndoReq::UndoLastReview {
                anki_db_path,
                sidecar_db_path,
                clock_ms,
            } => {
                let (mut col, _clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.undo_last_review() {
                    Ok(res) => emit_ok(serde_json::json!({
                        "restored_card": res.restored_card,
                        "removed_revlog_id": res.removed_revlog_id,
                        "restored_rwkv_state": res.restored_rwkv_state,
                    })),
                    Err(e) => map_mata_err(e),
                }
            }
            ReviewUndoReq::ClearUndoCheckpoints {
                anki_db_path,
                sidecar_db_path,
                clock_ms,
            } => {
                let (mut col, _clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.clear_undo_checkpoints() {
                    Ok(count) => emit_ok(serde_json::json!({ "cleared": true, "count": count })),
                    Err(e) => map_mata_err(e),
                }
            }
        }
    }

    #[derive(Deserialize)]
    struct SearchReq {
        anki_db_path: String,
        sidecar_db_path: String,
        query: String,
        #[serde(default = "default_clock_ms")]
        clock_ms: i64,
    }

    fn cmd_search() -> ExitCode {
        let req: SearchReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        let (col, clock) =
            match open_collection_at(&req.anki_db_path, &req.sidecar_db_path, req.clock_ms) {
                Ok(v) => v,
                Err(e) => return map_mata_err(e),
            };
        let notes = match col.find_notes(&req.query, &clock) {
            Ok(n) => n,
            Err(e) => return map_mata_err(e),
        };
        let cards = match col.find_cards(&req.query, &clock) {
            Ok(c) => c,
            Err(e) => return map_mata_err(e),
        };
        emit_ok(serde_json::json!({
            "note_ids": notes,
            "card_ids": cards,
        }))
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum MediaStoreReq {
        FsPut {
            media_dir: String,
            filename: String,
            bytes_hex: String,
        },
        FsGet {
            media_dir: String,
            filename: String,
        },
        FsList {
            media_dir: String,
        },
        FsDelete {
            media_dir: String,
            filename: String,
        },
        InMemoryRoundtrip {
            files: BTreeMap<String, String>,
            delete_keys: Vec<String>,
        },
    }

    fn cmd_media_store() -> ExitCode {
        let req: MediaStoreReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match req {
            MediaStoreReq::FsPut {
                media_dir,
                filename,
                bytes_hex,
            } => {
                let bytes = match decode_hex(&bytes_hex) {
                    Ok(b) => b,
                    Err(e) => return emit_err("DriverInput", e),
                };
                let mut store = match FsMediaStore::open_dir(PathBuf::from(&media_dir).as_path()) {
                    Ok(s) => s,
                    Err(e) => return map_mata_err(e),
                };
                match store.put_media(&filename, &bytes) {
                    Ok(()) => emit_ok(serde_json::json!({ "stored": true })),
                    Err(e) => map_mata_err(e),
                }
            }
            MediaStoreReq::FsGet {
                media_dir,
                filename,
            } => {
                let store = match FsMediaStore::open_dir(PathBuf::from(&media_dir).as_path()) {
                    Ok(s) => s,
                    Err(e) => return map_mata_err(e),
                };
                match store.get_media(&filename) {
                    Ok(Some(b)) => emit_ok(serde_json::json!({ "bytes_hex": encode_hex(&b) })),
                    Ok(None) => emit_ok(serde_json::json!({ "bytes_hex": null })),
                    Err(e) => map_mata_err(e),
                }
            }
            MediaStoreReq::FsList { media_dir } => {
                let store = match FsMediaStore::open_dir(PathBuf::from(&media_dir).as_path()) {
                    Ok(s) => s,
                    Err(e) => return map_mata_err(e),
                };
                match store.list_media() {
                    Ok(list) => emit_ok(serde_json::json!({ "files": list })),
                    Err(e) => map_mata_err(e),
                }
            }
            MediaStoreReq::FsDelete {
                media_dir,
                filename,
            } => {
                let mut store = match FsMediaStore::open_dir(PathBuf::from(&media_dir).as_path()) {
                    Ok(s) => s,
                    Err(e) => return map_mata_err(e),
                };
                match store.delete_media(&filename) {
                    Ok(deleted) => emit_ok(serde_json::json!({ "deleted": deleted })),
                    Err(e) => map_mata_err(e),
                }
            }
            MediaStoreReq::InMemoryRoundtrip { files, delete_keys } => {
                let mut store = InMemoryMediaStore::default();
                for (name, hex_val) in files {
                    let bytes = match decode_hex(&hex_val) {
                        Ok(b) => b,
                        Err(e) => return emit_err("DriverInput", e),
                    };
                    if let Err(e) = store.put_media(&name, &bytes) {
                        return map_mata_err(e);
                    }
                }
                for key in delete_keys {
                    if let Err(e) = store.delete_media(&key) {
                        return map_mata_err(e);
                    }
                }
                match store.list_media() {
                    Ok(list) => emit_ok(serde_json::json!({ "files": list })),
                    Err(e) => map_mata_err(e),
                }
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum SidecarReq {
        PutRwkvState {
            anki_db_path: String,
            sidecar_db_path: String,
            state: RwkvStateDto,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        GetRwkvState {
            anki_db_path: String,
            sidecar_db_path: String,
            scope_kind: i64,
            scope_id: i64,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
    }

    fn cmd_sidecar() -> ExitCode {
        let req: SidecarReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match req {
            SidecarReq::PutRwkvState {
                anki_db_path,
                sidecar_db_path,
                state,
                clock_ms,
            } => {
                let (col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                let blob = match decode_hex(&state.state_blob_hex) {
                    Ok(b) => b,
                    Err(e) => return emit_err("DriverInput", e),
                };
                let rec = RwkvStateRecord {
                    scope_kind: state.scope_kind,
                    scope_id: state.scope_id,
                    model_hash: state.model_hash,
                    last_revlog_id: state.last_revlog_id,
                    state_blob: blob,
                };
                match col.sidecar().put_rwkv_state(&rec) {
                    Ok(()) => emit_ok(serde_json::json!({ "stored": true })),
                    Err(e) => map_mata_err(e),
                }
            }
            SidecarReq::GetRwkvState {
                anki_db_path,
                sidecar_db_path,
                scope_kind,
                scope_id,
                clock_ms,
            } => {
                let (col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match col.sidecar().get_rwkv_state(scope_kind, scope_id) {
                    Ok(Some(rec)) => emit_ok(serde_json::json!({
                        "found": true,
                        "scope_kind": rec.scope_kind,
                        "scope_id": rec.scope_id,
                        "model_hash": rec.model_hash,
                        "last_revlog_id": rec.last_revlog_id,
                        "state_blob_hex": encode_hex(&rec.state_blob),
                    })),
                    Ok(None) => emit_ok(serde_json::json!({ "found": false })),
                    Err(e) => map_mata_err(e),
                }
            }
        }
    }

    fn changes_to_wire(rows: &CollectionChanges) -> MataResult<serde_json::Value> {
        let mut models = Vec::new();
        for nt in &rows.notetypes {
            models.push(mata_core::notetype_to_schema11(&mata_core::NotetypeRows {
                notetype: nt.clone(),
                fields: rows.fields.iter().filter(|f| f.ntid == nt.id).cloned().collect(),
                templates: rows.templates.iter().filter(|t| t.ntid == nt.id).cloned().collect(),
            })?);
        }
        let decks = rows.decks.iter().map(mata_core::deck_to_schema11).collect::<MataResult<Vec<_>>>()?;
        let dconf = rows
            .deck_config
            .iter()
            .map(mata_core::deck_config_to_schema11)
            .collect::<MataResult<Vec<_>>>()?;
        let tags: Vec<&str> = rows.tags.iter().map(|t| t.tag.as_str()).collect();
        Ok(serde_json::json!({ "models": models, "decks": [decks, dconf], "tags": tags }))
    }

    fn changes_from_wire(wire: &serde_json::Value, latest_usn: i64) -> MataResult<CollectionChanges> {
        let mut rows = CollectionChanges::default();
        let list = |v: &serde_json::Value| v.as_array().cloned().unwrap_or_default();
        for nt in list(&wire["models"]) {
            let group = mata_core::notetype_from_schema11(&nt)?;
            rows.fields.extend(group.fields);
            rows.templates.extend(group.templates);
            rows.notetypes.push(group.notetype);
        }
        for deck in list(&wire["decks"][0]) {
            rows.decks.push(mata_core::deck_from_schema11(&deck)?);
        }
        for conf in list(&wire["decks"][1]) {
            rows.deck_config.push(mata_core::deck_config_from_schema11(&conf)?);
        }
        for tag in list(&wire["tags"]) {
            if let Some(tag) = tag.as_str() {
                rows.tags.push(mata_core::SyncTagRow {
                    tag: tag.to_string(),
                    usn: latest_usn,
                    collapsed: 0,
                    config: None,
                });
            }
        }
        Ok(rows)
    }

    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    enum SyncDeltaReq {
        /// Pending objects as upstream's `UnchunkedChanges` (schema 11 JSON).
        ExtractChangesWire {
            anki_db_path: String,
            sidecar_db_path: String,
            since_usn: i64,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        /// Applies upstream's `UnchunkedChanges`; tags take `latest_usn`.
        ApplyChangesWire {
            anki_db_path: String,
            sidecar_db_path: String,
            changes: serde_json::Value,
            #[serde(default)]
            latest_usn: i64,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ComputeSanity {
            anki_db_path: String,
            sidecar_db_path: String,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ExtractChanges {
            anki_db_path: String,
            sidecar_db_path: String,
            since_usn: i64,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ExtractGraves {
            anki_db_path: String,
            sidecar_db_path: String,
            since_usn: i64,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ExtractChunk {
            anki_db_path: String,
            sidecar_db_path: String,
            since_usn: i64,
            max_bytes: usize,
            #[serde(default)]
            cursor: serde_json::Value,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ApplyGraves {
            anki_db_path: String,
            sidecar_db_path: String,
            graves: GraveBatch,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ApplyChanges {
            anki_db_path: String,
            sidecar_db_path: String,
            changes: CollectionChanges,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ApplyChunk {
            anki_db_path: String,
            sidecar_db_path: String,
            chunk: SyncChunkData,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        MarkSynced {
            anki_db_path: String,
            sidecar_db_path: String,
            new_usn: i64,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ExportSqlite {
            anki_db_path: String,
            sidecar_db_path: String,
            out_sqlite_path: String,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
        ReplaceSqlite {
            anki_db_path: String,
            sidecar_db_path: String,
            in_sqlite_path: String,
            #[serde(default = "default_clock_ms")]
            clock_ms: i64,
        },
    }

    fn cmd_sync_delta() -> ExitCode {
        let req: SyncDeltaReq = match read_stdin_json() {
            Ok(v) => v,
            Err(e) => return emit_err("DriverInput", e),
        };
        match req {
            SyncDeltaReq::ComputeSanity {
                anki_db_path,
                sidecar_db_path,
                clock_ms,
            } => {
                let (col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match compute_sanity_counts(&col, &clock) {
                    Ok(counts) => emit_ok(counts),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ExtractChangesWire {
                anki_db_path,
                sidecar_db_path,
                since_usn,
                clock_ms,
            } => {
                let (col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match extract_changes_since_usn(&col, since_usn).and_then(|c| changes_to_wire(&c)) {
                    Ok(v) => emit_ok(v),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ApplyChangesWire {
                anki_db_path,
                sidecar_db_path,
                changes,
                latest_usn,
                clock_ms,
            } => {
                let (mut col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match changes_from_wire(&changes, latest_usn)
                    .and_then(|rows| apply_changes(&mut col, &rows))
                {
                    Ok(()) => emit_ok(serde_json::json!({ "applied": true })),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ExtractChanges {
                anki_db_path,
                sidecar_db_path,
                since_usn,
                clock_ms,
            } => {
                let (col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match extract_changes_since_usn(&col, since_usn) {
                    Ok(changes) => emit_ok(changes),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ExtractGraves {
                anki_db_path,
                sidecar_db_path,
                since_usn,
                clock_ms,
            } => {
                let (col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match extract_graves_since_usn(&col, since_usn) {
                    Ok(graves) => emit_ok(graves),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ExtractChunk {
                anki_db_path,
                sidecar_db_path,
                since_usn,
                max_bytes,
                cursor,
                clock_ms,
            } => {
                let (col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match cursor {
                    serde_json::Value::Null => {
                        let mut c = ChunkCursor::default();
                        match extract_chunk(&col, since_usn, &mut c, max_bytes) {
                            Ok(chunk) => emit_ok(chunk),
                            Err(e) => map_mata_err(e),
                        }
                    }
                    serde_json::Value::Number(n) => {
                        let Some(steps) = n.as_u64() else {
                            return emit_err("DriverInput", "extract_chunk cursor must be >= 0");
                        };
                        let mut c = ChunkCursor::default();
                        for _ in 0..steps {
                            match extract_chunk(&col, since_usn, &mut c, max_bytes) {
                                Ok(prev) if prev.done => {
                                    return emit_ok(SyncChunkData {
                                        done: true,
                                        ..SyncChunkData::default()
                                    });
                                }
                                Ok(_) => {}
                                Err(e) => return map_mata_err(e),
                            }
                        }
                        match extract_chunk(&col, since_usn, &mut c, max_bytes) {
                            Ok(chunk) => emit_ok(chunk),
                            Err(e) => map_mata_err(e),
                        }
                    }
                    serde_json::Value::Object(_) => {
                        let mut c: ChunkCursor = match serde_json::from_value(cursor) {
                            Ok(parsed) => parsed,
                            Err(e) => {
                                return emit_err("DriverInput", format!("invalid ChunkCursor: {e}"));
                            }
                        };
                        match extract_chunk(&col, since_usn, &mut c, max_bytes) {
                            Ok(chunk) => emit_ok(chunk),
                            Err(e) => map_mata_err(e),
                        }
                    }
                    other => emit_err("DriverInput", format!("invalid extract_chunk cursor: {other}")),
                }
            }
            SyncDeltaReq::ApplyGraves {
                anki_db_path,
                sidecar_db_path,
                graves,
                clock_ms,
            } => {
                let (mut col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match apply_graves(&mut col, &graves) {
                    Ok(()) => emit_ok(serde_json::json!({ "applied": true })),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ApplyChanges {
                anki_db_path,
                sidecar_db_path,
                changes,
                clock_ms,
            } => {
                let (mut col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match apply_changes(&mut col, &changes) {
                    Ok(()) => emit_ok(serde_json::json!({ "applied": true })),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ApplyChunk {
                anki_db_path,
                sidecar_db_path,
                chunk,
                clock_ms,
            } => {
                let (mut col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match apply_chunk(&mut col, &chunk) {
                    Ok(()) => emit_ok(serde_json::json!({ "applied": true })),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::MarkSynced {
                anki_db_path,
                sidecar_db_path,
                new_usn,
                clock_ms,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match mark_synced(&mut col, new_usn, clock.now_epoch_ms()) {
                    Ok(()) => emit_ok(serde_json::json!({ "synced_usn": new_usn })),
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ExportSqlite {
                anki_db_path,
                sidecar_db_path,
                out_sqlite_path,
                clock_ms,
            } => {
                let (col, _) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                match export_sqlite_bytes(&col) {
                    Ok(bytes) => {
                        if let Err(e) = fs::write(&out_sqlite_path, &bytes) {
                            return emit_err("IoError", e.to_string());
                        }
                        emit_ok(serde_json::json!({
                            "out_sqlite_path": out_sqlite_path,
                            "byte_len": bytes.len(),
                        }))
                    }
                    Err(e) => map_mata_err(e),
                }
            }
            SyncDeltaReq::ReplaceSqlite {
                anki_db_path,
                sidecar_db_path,
                in_sqlite_path,
                clock_ms,
            } => {
                let (mut col, clock) =
                    match open_collection_at(&anki_db_path, &sidecar_db_path, clock_ms) {
                        Ok(v) => v,
                        Err(e) => return map_mata_err(e),
                    };
                let bytes = match fs::read(&in_sqlite_path) {
                    Ok(b) => b,
                    Err(e) => return emit_err("IoError", e.to_string()),
                };
                match replace_from_sqlite_bytes(&mut col, &bytes) {
                    Ok(()) => {
                        let counts: SanityCheckCounts = match compute_sanity_counts(&col, &clock) {
                            Ok(c) => c,
                            Err(e) => return map_mata_err(e),
                        };
                        emit_ok(serde_json::json!({ "replaced": true, "sanity": counts }))
                    }
                    Err(e) => map_mata_err(e),
                }
            }
        }
    }

    pub fn dispatch(cmd: &str) -> ExitCode {
        match cmd {
            "core-import-apkg" => cmd_import_apkg(),
            "core-export-apkg" => cmd_export_apkg(),
            "core-codec-meta" => cmd_codec_meta(),
            "core-codec-media" => cmd_codec_media(),
            "core-init-open" => cmd_init_open(),
            "core-verify-schema" => cmd_verify_schema(),
            "core-crud-note" => cmd_crud_note(),
            "core-review-undo" => cmd_review_undo(),
            "core-search" => cmd_search(),
            "core-media-store" => cmd_media_store(),
            "core-sidecar" => cmd_sidecar(),
            "core-sync-delta" => cmd_sync_delta(),
            other => {
                eprintln!("unknown core subcommand: {other}");
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(feature = "core-api")]
pub fn dispatch(cmd: &str) -> std::process::ExitCode {
    enabled::dispatch(cmd)
}
