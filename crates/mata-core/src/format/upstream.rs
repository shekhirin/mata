//! The version of each imported note that its package last carried.
//!
//! Re-importing an updated shared deck in Anki either overwrites the user's edits
//! (the package's note is newer) or ignores the author's update (the local note is).
//! With the version the package carried last time as the base, the re-import is a
//! three-way merge ([`super::merge::merge_note`]): fields only the user edited keep the
//! user's value, fields only the author updated take the author's, and a field both
//! changed is decided by [`UpstreamCollision`] and reported.
//!
//! Without a record (the note was imported by Anki, before this component existed, or
//! its record was forgotten) an import behaves exactly as upstream Anki's does.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::collection::{
    ANKI_FIELD_SEPARATOR, derive_note_keys, format_anki_tags, parse_anki_tags,
};
use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::format::merge::{NoteConflictPart, NoteContent, Side, merge_note, tags_equal};
use crate::format::replicate::{MergePolicy, SyncedTable};
use crate::import_merge::ImportRemap;
use crate::platform::Clock;
use crate::schema_proto::decode_field_config;
use crate::schema11::{DECK_NAME_SEPARATOR, NotetypeRows};

pub const COMPONENT: Component = Component {
    name: "upstream",
    migrations: &[MIGRATION_1],
    triggers: "",
    // Devices importing the same deck reach the same base, and the one that imported
    // last holds the newest.
    synced: &[SyncedTable {
        table: "note_upstream",
        key: &["note_id"],
        columns: &[
            "note_id",
            "guid",
            "source",
            "field_keys",
            "flds",
            "tags",
            "upstream_mod",
            "mod",
            "deleted",
        ],
        policy: MergePolicy::LastWriterWins,
    }],
    // Records are only ever written by Mata's importer and are checked against the live
    // note (same id and guid) when used, so rows that entered `collection.anki2` any
    // other way have nothing to adopt: they import as Anki would.
    adopt: |_| Ok(()),
};

// 1: the package version of every imported note.
const MIGRATION_1: &str = r#"
    -- Keyed by Anki's note id, which every device syncing the collection shares.
    CREATE TABLE mata.note_upstream (
        note_id         INTEGER NOT NULL PRIMARY KEY,
        guid            TEXT NOT NULL,
        -- JSON: UpstreamSource.
        source          TEXT NOT NULL,
        -- JSON array of FieldKey: the package notetype's fields, matched to local
        -- fields by identity because the user may have added, moved or removed some.
        field_keys      TEXT NOT NULL,
        flds            TEXT NOT NULL,
        tags            TEXT NOT NULL,
        -- notes.mod of the package's version.
        upstream_mod    INTEGER NOT NULL,
        -- When this record was written: last-writer-wins between devices.
        mod             INTEGER NOT NULL,
        deleted         INTEGER NOT NULL DEFAULT 0 CHECK (deleted IN (0, 1)),
        -- Set to -1 by every local write; layer sync sets it once replicated.
        lusn            INTEGER NOT NULL DEFAULT -1
    ) STRICT;
    "#;

/// How a field that both the user and the package author changed is decided.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpstreamCollision {
    /// The user's value stays; the author's is reported.
    #[default]
    KeepLocal,
    /// The author's value replaces the user's, which is reported and kept in history.
    TakeUpstream,
}

/// Which package a note came from: the root deck its first card was imported into and
/// the package's id for its notetype (`original_id` once imported). Informational: the
/// merge itself is keyed on the note id and guid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamSource {
    /// Empty if the package had no card for the note.
    pub deck: String,
    pub notetype_id: i64,
}

/// A notetype field as the importer identifies it (upstream's `equal_schema`): by its
/// stable config id when both sides have one, else by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldKey {
    pub id: Option<i64>,
    pub name: String,
}

impl FieldKey {
    fn same_field(&self, other: &FieldKey) -> bool {
        match (self.id, other.id) {
            (Some(a), Some(b)) => a == b,
            _ => self.name == other.name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteUpstream {
    pub note_id: i64,
    pub guid: String,
    pub source: UpstreamSource,
    pub field_keys: Vec<FieldKey>,
    pub fields: Vec<String>,
    pub tags: Vec<String>,
    pub upstream_mod_secs: i64,
    pub mod_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpstreamFieldOutcome {
    /// The user and the author both changed the field.
    Collision {
        kept: Side,
        local: String,
        upstream: String,
    },
    /// The author changed a field the local notetype does not have (the user removed
    /// it), so the update could not be applied.
    NoLocalField { upstream: String },
}

/// A field of a re-imported note that did not merge cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamFieldReport {
    pub note_id: i64,
    /// The field's name in the package.
    pub field: String,
    pub outcome: UpstreamFieldOutcome,
}

/// A note row read from a package, its notetype already remapped into the collection.
pub(crate) struct IncomingNote<'a> {
    pub id: i64,
    pub guid: &'a str,
    pub notetype_id: i64,
    /// The package notetype's fields, in package order.
    pub field_keys: Vec<FieldKey>,
    pub source: UpstreamSource,
    pub mod_secs: i64,
    pub tags: &'a str,
    pub flds: &'a str,
    pub flags: i64,
    pub data: &'a str,
}

/// The fields of each notetype a package carries, read before its notetypes are merged
/// into the collection (which may keep the local notetype instead).
pub(crate) struct PackageFields(BTreeMap<i64, Vec<FieldKey>>);

impl PackageFields {
    pub fn of(notetypes: &[NotetypeRows]) -> MataResult<Self> {
        let mut out = BTreeMap::new();
        for rows in notetypes {
            let mut fields = rows.fields.clone();
            fields.sort_by_key(|f| f.ord);
            let keys = fields
                .iter()
                .map(|f| {
                    Ok(FieldKey {
                        id: decode_field_config(&f.config)?.id,
                        name: f.name.clone(),
                    })
                })
                .collect::<MataResult<_>>()?;
            out.insert(rows.notetype.id, keys);
        }
        Ok(Self(out))
    }

    /// A package note may name a notetype the package lacks but the collection has;
    /// it is then read with the collection's.
    pub fn of_notetype(
        &self,
        conn: &Connection,
        package_id: i64,
        local_id: i64,
    ) -> MataResult<Vec<FieldKey>> {
        match self.0.get(&package_id) {
            Some(keys) => Ok(keys.clone()),
            None => field_keys(conn, local_id),
        }
    }
}

/// What merging against upstream did during one import.
#[derive(Debug, Default)]
pub(crate) struct UpstreamImport {
    /// Merged note ids, and whether their notetype is still the package's (so cards the
    /// package added for them fit the note).
    merged_notes: BTreeMap<i64, bool>,
    pub reports: Vec<UpstreamFieldReport>,
}

impl UpstreamImport {
    pub fn notes_merged(&self) -> usize {
        self.merged_notes.len()
    }

    /// Existing cards are kept, with the user's scheduling and deck, as upstream Anki
    /// keeps a note's existing cards (by note and template) on import; rewriting them
    /// would also mark every card of a re-imported deck for upload. Cards the package
    /// added to a merged note are written only if they fit the note's notetype.
    pub fn accepts_card(
        &self,
        conn: &Connection,
        card_id: i64,
        note_id: i64,
        ord: i64,
    ) -> MataResult<bool> {
        let existing = conn
            .query_row(
                "SELECT 1 FROM cards WHERE (nid = ?2 AND ord = ?3) OR id = ?1",
                (card_id, note_id, ord),
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        let fits = self.merged_notes.get(&note_id).copied().unwrap_or(true);
        Ok(fits && !existing)
    }
}

/// Where the package put `note_id`: its first card's root deck, as named in the
/// collection after decks were merged.
pub(crate) fn package_source(
    src: &Connection,
    dst: &Connection,
    remap: &ImportRemap,
    note_id: i64,
    package_notetype_id: i64,
) -> MataResult<UpstreamSource> {
    let did: Option<i64> = src
        .query_row(
            "SELECT did FROM cards WHERE nid = ?1 ORDER BY id LIMIT 1",
            [note_id],
            |r| r.get(0),
        )
        .optional()?;
    let name: Option<String> = match did {
        Some(did) => dst
            .query_row(
                "SELECT name FROM decks WHERE id = ?1",
                [remap.deck(did)],
                |r| r.get(0),
            )
            .optional()?,
        None => None,
    };
    let deck = name
        .as_deref()
        .and_then(|n| n.split(DECK_NAME_SEPARATOR).next())
        .unwrap_or_default()
        .to_string();
    Ok(UpstreamSource {
        deck,
        notetype_id: package_notetype_id,
    })
}

/// Writes one package note: merged with the local note if both descend from a recorded
/// package version, otherwise as upstream Anki writes it. Records it as the new base.
pub(crate) fn import_note(
    conn: &Connection,
    note: &IncomingNote<'_>,
    collision: UpstreamCollision,
    clock: &dyn Clock,
    out: &mut UpstreamImport,
) -> MataResult<()> {
    match mergeable(conn, note)? {
        Some((local, base)) => {
            let merged = merge_with_upstream(conn, note, &local, &base, collision)?;
            out.reports.extend(merged.reports);
            if !merged.unchanged {
                write_merged(conn, note.id, &local, &merged.fields, &merged.tags, clock)?;
            }
            out.merged_notes
                .insert(note.id, local.notetype_id == note.notetype_id);
        }
        None => write_as_anki(conn, note)?,
    }
    record(conn, note, clock)
}

struct LocalNote {
    notetype_id: i64,
    fields: Vec<String>,
    tags: Vec<String>,
}

fn mergeable(
    conn: &Connection,
    note: &IncomingNote<'_>,
) -> MataResult<Option<(LocalNote, NoteUpstream)>> {
    let local: Option<(i64, String, String)> = conn
        .query_row(
            "SELECT mid, flds, tags FROM notes WHERE id = ?1 AND guid = ?2",
            (note.id, note.guid),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((notetype_id, flds, tags)) = local else {
        return Ok(None);
    };
    let Some(base) = note_upstream(conn, note.id)? else {
        return Ok(None);
    };
    if base.guid != note.guid {
        return Ok(None);
    }
    let local = LocalNote {
        notetype_id,
        fields: split_fields(&flds),
        tags: parse_anki_tags(&tags),
    };
    Ok(Some((local, base)))
}

struct Merged {
    fields: Vec<String>,
    tags: Vec<String>,
    unchanged: bool,
    reports: Vec<UpstreamFieldReport>,
}

fn merge_with_upstream(
    conn: &Connection,
    note: &IncomingNote<'_>,
    local: &LocalNote,
    base: &NoteUpstream,
    collision: UpstreamCollision,
) -> MataResult<Merged> {
    let remote_fields = split_fields(note.flds);
    if remote_fields.len() != note.field_keys.len() {
        return Err(MataError::InvalidInput(format!(
            "package note {} has {} fields; its notetype has {}",
            note.id,
            remote_fields.len(),
            note.field_keys.len()
        )));
    }
    let local_keys = field_keys(conn, local.notetype_id)?;
    // Both are stored data (a synced note, a replicated record), so a mismatch is a
    // corrupt collection, not a bug here.
    if local_keys.len() != local.fields.len() {
        return Err(MataError::SchemaViolation(format!(
            "note {} has {} fields; its notetype has {}",
            note.id,
            local.fields.len(),
            local_keys.len()
        )));
    }
    if base.field_keys.len() != base.fields.len() {
        return Err(MataError::SchemaViolation(format!(
            "upstream record of note {} has {} fields for {} field keys",
            note.id,
            base.fields.len(),
            base.field_keys.len()
        )));
    }
    // A field the package did not have last time was empty then: a notetype that
    // gains a field gives existing notes an empty value for it.
    let base_value = |key: &FieldKey| {
        base.field_keys
            .iter()
            .position(|k| k.same_field(key))
            .map_or_else(String::new, |i| base.fields[i].clone())
    };

    // (local ord, remote index) of the fields both sides have. Local-only fields are
    // the user's own and stay as they are.
    let aligned: Vec<(usize, usize)> = local_keys
        .iter()
        .enumerate()
        .filter_map(|(ord, key)| {
            note.field_keys
                .iter()
                .position(|k| k.same_field(key))
                .map(|remote| (ord, remote))
        })
        .collect();
    // merge_note decides collisions newest-wins; ranking the sides' times stands in
    // for the import's policy.
    let (local_rank, remote_rank) = match collision {
        UpstreamCollision::KeepLocal => (1, 0),
        UpstreamCollision::TakeUpstream => (0, 1),
    };
    let content = |fields: Vec<String>, tags: &[String], mod_secs| NoteContent {
        notetype_id: local.notetype_id,
        fields,
        tags: tags.to_vec(),
        mod_secs,
    };
    let base_content = content(
        aligned
            .iter()
            .map(|&(_, remote)| base_value(&note.field_keys[remote]))
            .collect(),
        &base.tags,
        0,
    );
    let local_content = content(
        aligned
            .iter()
            .map(|&(ord, _)| local.fields[ord].clone())
            .collect(),
        &local.tags,
        local_rank,
    );
    let remote_content = content(
        aligned
            .iter()
            .map(|&(_, remote)| remote_fields[remote].clone())
            .collect(),
        &parse_anki_tags(note.tags),
        remote_rank,
    );
    let merge = merge_note(Some(&base_content), &local_content, &remote_content);

    let mut reports = Vec::new();
    for conflict in &merge.conflicts {
        let NoteConflictPart::Field { ord } = conflict.part else {
            panic!("aligned contents share notetype and field count, so merges are per field");
        };
        reports.push(UpstreamFieldReport {
            note_id: note.id,
            field: note.field_keys[aligned[ord].1].name.clone(),
            outcome: UpstreamFieldOutcome::Collision {
                kept: conflict.kept,
                local: local_content.fields[ord].clone(),
                upstream: remote_content.fields[ord].clone(),
            },
        });
    }
    for (key, value) in note.field_keys.iter().zip(&remote_fields) {
        if !local_keys.iter().any(|k| k.same_field(key)) && *value != base_value(key) {
            reports.push(UpstreamFieldReport {
                note_id: note.id,
                field: key.name.clone(),
                outcome: UpstreamFieldOutcome::NoLocalField {
                    upstream: value.clone(),
                },
            });
        }
    }

    let mut fields = local.fields.clone();
    for (index, &(ord, _)) in aligned.iter().enumerate() {
        fields[ord].clone_from(&merge.merged.fields[index]);
    }
    let unchanged = fields == local.fields && tags_equal(&merge.merged.tags, &local.tags);
    Ok(Merged {
        fields,
        tags: merge.merged.tags,
        unchanged,
        reports,
    })
}

fn write_merged(
    conn: &Connection,
    note_id: i64,
    local: &LocalNote,
    fields: &[String],
    tags: &[String],
    clock: &dyn Clock,
) -> MataResult<()> {
    let keys = derive_note_keys(conn, local.notetype_id, fields)?;
    let tags = format_anki_tags(tags);
    conn.execute(
        "UPDATE notes SET flds = ?1, sfld = ?2, csum = ?3, tags = ?4, mod = ?5, usn = -1
         WHERE id = ?6",
        (
            fields.join(&ANKI_FIELD_SEPARATOR.to_string()),
            &keys.sort_field,
            keys.checksum,
            &tags,
            clock.now_epoch_secs(),
            note_id,
        ),
    )?;
    register_tags(conn, &tags)
}

/// Upstream Anki's import of a note: the package row replaces the local one whole, but
/// only if it is newer (upstream's default `UpdateCondition::IfNewer`) and the local
/// note still has the package's notetype (upstream skips it as "conflicting" when the
/// notetype was changed since). A skipped note keeps its usn, so re-importing a deck
/// marks nothing for upload.
fn write_as_anki(conn: &Connection, note: &IncomingNote<'_>) -> MataResult<()> {
    let existing: Option<(String, i64, i64)> = conn
        .query_row(
            "SELECT guid, mid, mod FROM notes WHERE id = ?1",
            [note.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((guid, mid, mod_secs)) = existing
        && guid == note.guid
        && (mid != note.notetype_id || note.mod_secs <= mod_secs)
    {
        return Ok(());
    }
    // Recomputed rather than trusted: the source may predate a sort-field change.
    let fields: Vec<&str> = note.flds.split(ANKI_FIELD_SEPARATOR).collect();
    let keys = derive_note_keys(conn, note.notetype_id, &fields)?;
    conn.execute(
        "INSERT OR REPLACE INTO notes
         (id, guid, mid, mod, usn, tags, flds, sfld, csum, flags, data)
         VALUES (?1, ?2, ?3, ?4, -1, ?5, ?6, ?7, ?8, ?9, ?10)",
        rusqlite::params![
            note.id,
            note.guid,
            note.notetype_id,
            note.mod_secs,
            note.tags,
            note.flds,
            &keys.sort_field,
            keys.checksum,
            note.flags,
            note.data,
        ],
    )?;
    register_tags(conn, note.tags)
}

fn register_tags(conn: &Connection, tags: &str) -> MataResult<()> {
    for tag in parse_anki_tags(tags) {
        conn.execute(
            "INSERT OR IGNORE INTO tags (tag, usn, collapsed, config) VALUES (?1, -1, 1, NULL)",
            [tag],
        )?;
    }
    Ok(())
}

fn record(conn: &Connection, note: &IncomingNote<'_>, clock: &dyn Clock) -> MataResult<()> {
    conn.execute(
        "INSERT INTO mata.note_upstream
             (note_id, guid, source, field_keys, flds, tags, upstream_mod, mod, deleted, lusn)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, -1)
         ON CONFLICT (note_id) DO UPDATE SET
             guid = excluded.guid, source = excluded.source,
             field_keys = excluded.field_keys, flds = excluded.flds, tags = excluded.tags,
             upstream_mod = excluded.upstream_mod, mod = MAX(note_upstream.mod + 1, excluded.mod),
             deleted = 0, lusn = -1
         -- An unchanged package version leaves the record alone, so re-importing the
         -- same deck has nothing to replicate.
         WHERE (note_upstream.guid, note_upstream.source, note_upstream.field_keys,
                note_upstream.flds, note_upstream.tags, note_upstream.upstream_mod,
                note_upstream.deleted)
            IS NOT (excluded.guid, excluded.source, excluded.field_keys, excluded.flds,
                    excluded.tags, excluded.upstream_mod, 0)",
        (
            note.id,
            note.guid,
            serde_json::to_string(&note.source)?,
            serde_json::to_string(&note.field_keys)?,
            note.flds,
            note.tags,
            note.mod_secs,
            clock.now_epoch_secs(),
        ),
    )?;
    Ok(())
}

fn field_keys(conn: &Connection, notetype_id: i64) -> MataResult<Vec<FieldKey>> {
    let mut stmt = conn.prepare("SELECT name, config FROM fields WHERE ntid = ?1 ORDER BY ord")?;
    let rows = stmt
        .query_map([notetype_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(name, config)| {
            Ok(FieldKey {
                id: decode_field_config(&config)?.id,
                name,
            })
        })
        .collect()
}

fn split_fields(flds: &str) -> Vec<String> {
    flds.split(ANKI_FIELD_SEPARATOR)
        .map(str::to_string)
        .collect()
}

/// The package version `note_id` was last imported at, unless forgotten.
pub fn note_upstream(conn: &Connection, note_id: i64) -> MataResult<Option<NoteUpstream>> {
    let row: Option<(String, String, String, String, String, i64, i64)> = conn
        .query_row(
            "SELECT guid, source, field_keys, flds, tags, upstream_mod, mod
             FROM mata.note_upstream WHERE note_id = ?1 AND deleted = 0",
            [note_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    let Some((guid, source, field_keys, flds, tags, upstream_mod_secs, mod_secs)) = row else {
        return Ok(None);
    };
    Ok(Some(NoteUpstream {
        note_id,
        guid,
        source: serde_json::from_str(&source)?,
        field_keys: serde_json::from_str(&field_keys)?,
        fields: split_fields(&flds),
        tags: parse_anki_tags(&tags),
        upstream_mod_secs,
        mod_secs,
    }))
}

/// Forgets the package version of `note_ids`, so the next import of their package
/// replaces them whole, as Anki does. Returns how many records were forgotten.
pub fn forget_note_upstream(
    conn: &Connection,
    note_ids: &[i64],
    clock: &dyn Clock,
) -> MataResult<usize> {
    let mut forgotten = 0;
    for note_id in note_ids {
        forgotten += conn.execute(
            "UPDATE mata.note_upstream SET deleted = 1, mod = MAX(mod + 1, ?1), lusn = -1
             WHERE note_id = ?2 AND deleted = 0",
            (clock.now_epoch_secs(), note_id),
        )?;
    }
    Ok(forgotten)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{Collection, NewNote, NoteRecord, TemplateSpec};
    use crate::media::InMemoryMediaStore;
    use crate::package::{
        ImportOptions, ImportReport, PackageFormat, export_apkg_bytes, import_apkg_bytes,
        import_apkg_bytes_with_options,
    };
    use crate::platform::{DeterministicClock, DeterministicRng};

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    /// An author's shared deck: one "Word/Meaning/Notes" note, exported after each edit.
    struct Author {
        col: Collection,
        note_id: i64,
    }

    impl Author {
        fn new(clock: &mut DeterministicClock) -> MataResult<Self> {
            let mut col = Collection::open_in_memory(clock)?;
            let nt = col.create_notetype(
                "Shared Vocab",
                &strings(&["Word", "Meaning", "Notes"]),
                &[TemplateSpec {
                    name: "Card 1".to_string(),
                    qfmt: "{{Word}}".to_string(),
                    afmt: "{{FrontSide}}<hr>{{Meaning}}".to_string(),
                }],
                clock,
            )?;
            let deck = col.create_deck("Shared::Vocab", clock)?;
            let note = col.add_note(
                &NewNote {
                    deck_id: deck.id,
                    notetype_id: nt.id,
                    fields: &strings(&["猫", "cat", ""]),
                    tags: &strings(&["animal"]),
                    allow_duplicate: false,
                },
                clock,
                &mut DeterministicRng::from_seed(11),
            )?;
            clock.advance_ms(60_000);
            Ok(Self {
                col,
                note_id: note.0.id,
            })
        }

        fn edit(&mut self, fields: &[&str], clock: &mut DeterministicClock) -> MataResult<()> {
            self.col
                .update_note_fields(self.note_id, &strings(fields), clock)?;
            clock.advance_ms(60_000);
            Ok(())
        }

        fn package(&self) -> MataResult<Vec<u8>> {
            self.package_as(PackageFormat::Anki21b)
        }

        fn package_as(&self, format: PackageFormat) -> MataResult<Vec<u8>> {
            export_apkg_bytes(&self.col, &InMemoryMediaStore::new(), format)
        }
    }

    fn import(
        dst: &mut Collection,
        bytes: &[u8],
        clock: &DeterministicClock,
    ) -> MataResult<ImportReport> {
        import_apkg_bytes(bytes, dst, &mut InMemoryMediaStore::new(), clock)
    }

    fn note(col: &Collection, id: i64) -> MataResult<NoteRecord> {
        col.get_note(id)?
            .ok_or_else(|| MataError::NotFound(format!("note {id}")))
    }

    #[test]
    fn reimport_keeps_user_edits_and_applies_author_updates() -> MataResult<()> {
        for format in [PackageFormat::Anki21b, PackageFormat::LegacyAnki21] {
            reimport_merges(format)?;
        }
        Ok(())
    }

    fn reimport_merges(format: PackageFormat) -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut author = Author::new(&mut clock)?;
        let mut user = Collection::open_in_memory(&clock)?;
        let first = import(&mut user, &author.package_as(format)?, &clock)?;
        assert_eq!((first.notes_imported, first.notes_merged), (1, 0));
        let id = author.note_id;
        let base = user
            .note_upstream(id)?
            .ok_or_else(|| MataError::NotFound("base".into()))?;
        assert_eq!(base.fields, strings(&["猫", "cat", ""]));
        assert_eq!(base.source.deck, "Shared");
        let cards_before = user.list_cards_for_note(id)?;

        clock.advance_ms(60_000);
        user.update_note_fields(id, &strings(&["猫", "cat", "my mnemonic"]), &clock)?;
        user.add_tags(&[id], &strings(&["leech"]), &clock)?;
        clock.advance_ms(60_000);
        author.edit(&["猫", "cat (feline)", ""], &mut clock)?;
        author.col.add_tags(&[id], &strings(&["n5"]), &clock)?;
        clock.advance_ms(60_000);

        let second = import(&mut user, &author.package_as(format)?, &clock)?;
        assert_eq!((second.notes_imported, second.notes_merged), (1, 1));
        assert!(
            second.upstream_conflicts.is_empty(),
            "{:?}",
            second.upstream_conflicts
        );
        let merged = note(&user, id)?;
        assert_eq!(
            merged.fields,
            strings(&["猫", "cat (feline)", "my mnemonic"])
        );
        assert_eq!(merged.tags, strings(&["animal", "leech", "n5"]));
        assert_eq!(
            user.list_cards_for_note(id)?,
            cards_before,
            "scheduling survives"
        );
        let base = user
            .note_upstream(id)?
            .ok_or_else(|| MataError::NotFound("base".into()))?;
        assert_eq!(base.fields, strings(&["猫", "cat (feline)", ""]));

        // Re-importing the same version changes nothing.
        let mod_before = note(&user, id)?.mod_secs;
        let base_before = user.note_upstream(id)?;
        clock.advance_ms(60_000);
        let again = import(&mut user, &author.package_as(format)?, &clock)?;
        assert!(again.upstream_conflicts.is_empty());
        let unchanged = note(&user, id)?;
        assert_eq!(
            (unchanged.fields, unchanged.mod_secs),
            (merged.fields, mod_before)
        );
        assert_eq!(user.note_upstream(id)?, base_before);
        user.sanity_check()?;
        crate::schema::verify_schema_v18(user.anki_connection())?;
        Ok(())
    }

    #[test]
    fn tag_removed_by_author_is_removed_and_user_removal_survives() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut author = Author::new(&mut clock)?;
        let id = author.note_id;
        author
            .col
            .add_tags(&[id], &strings(&["n5", "draft"]), &clock)?;
        clock.advance_ms(60_000);
        let mut user = Collection::open_in_memory(&clock)?;
        import(&mut user, &author.package()?, &clock)?;
        user.remove_tags(&[id], &strings(&["n5"]), &clock)?;
        author
            .col
            .remove_tags(&[id], &strings(&["draft"]), &clock)?;
        clock.advance_ms(60_000);
        import(&mut user, &author.package()?, &clock)?;
        assert_eq!(note(&user, id)?.tags, strings(&["animal"]));
        Ok(())
    }

    #[test]
    fn collisions_follow_the_import_option_and_are_reported() -> MataResult<()> {
        for (collision, kept, want) in [
            (UpstreamCollision::KeepLocal, Side::Local, "kitty"),
            (UpstreamCollision::TakeUpstream, Side::Remote, "feline"),
        ] {
            let mut clock = DeterministicClock::new(1_700_000_000_000);
            let mut author = Author::new(&mut clock)?;
            let id = author.note_id;
            let mut user = Collection::open_in_memory(&clock)?;
            import(&mut user, &author.package()?, &clock)?;
            user.update_note_fields(id, &strings(&["猫", "kitty", ""]), &clock)?;
            clock.advance_ms(60_000);
            author.edit(&["猫", "feline", ""], &mut clock)?;
            let report = import_apkg_bytes_with_options(
                &author.package()?,
                &mut user,
                &mut InMemoryMediaStore::new(),
                &clock,
                ImportOptions {
                    upstream_collision: collision,
                },
            )?;
            assert_eq!(
                report.upstream_conflicts,
                vec![UpstreamFieldReport {
                    note_id: id,
                    field: "Meaning".to_string(),
                    outcome: UpstreamFieldOutcome::Collision {
                        kept,
                        local: "kitty".to_string(),
                        upstream: "feline".to_string(),
                    },
                }]
            );
            assert_eq!(note(&user, id)?.fields[1], want);
            if kept == Side::Remote {
                assert!(
                    user.note_history(id)?
                        .iter()
                        .any(|r| r.fields[1] == "kitty"),
                    "the replaced user value stays in history"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn without_a_record_import_replaces_the_note_as_anki_does() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut author = Author::new(&mut clock)?;
        let id = author.note_id;
        let mut user = Collection::open_in_memory(&clock)?;
        import(&mut user, &author.package()?, &clock)?;
        user.update_note_fields(id, &strings(&["猫", "cat", "my mnemonic"]), &clock)?;
        assert_eq!(user.forget_note_upstream(&[id], &clock)?, 1);
        assert_eq!(user.forget_note_upstream(&[id], &clock)?, 0);
        assert!(user.note_upstream(id)?.is_none());
        clock.advance_ms(60_000);
        author.edit(&["猫", "feline", ""], &mut clock)?;
        let report = import(&mut user, &author.package()?, &clock)?;
        assert_eq!(report.notes_merged, 0);
        let replaced = note(&user, id)?;
        let theirs = note(&author.col, id)?;
        assert_eq!(
            (replaced.fields, replaced.mod_secs),
            (theirs.fields, theirs.mod_secs)
        );
        // The import recorded a fresh base, so the next one merges again.
        assert!(user.note_upstream(id)?.is_some());
        Ok(())
    }

    /// Replaces the user's notetype field at `ord` with a new one named `name`.
    fn replace_local_field(user: &Collection, ntid: i64, ord: i64, name: &str) -> MataResult<()> {
        let config: Vec<u8> = user.anki_connection().query_row(
            "SELECT config FROM fields WHERE ntid = ?1 AND ord = ?2",
            (ntid, ord),
            |r| r.get(0),
        )?;
        let mut config = decode_field_config(&config)?;
        config.id = config.id.map(|id| id + 1);
        user.anki_connection().execute(
            "UPDATE fields SET name = ?1, config = ?2 WHERE ntid = ?3 AND ord = ?4",
            (
                name,
                crate::schema_proto::encode_field_config(&config),
                ntid,
                ord,
            ),
        )?;
        Ok(())
    }

    #[test]
    fn reimport_without_a_record_keeps_unchanged_rows_and_scheduling() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let author = Author::new(&mut clock)?;
        let id = author.note_id;
        let mut user = Collection::open_in_memory(&clock)?;
        import(&mut user, &author.package()?, &clock)?;
        user.forget_note_upstream(&[id], &clock)?;
        // As after a sync: nothing pending, and the card has been studied.
        user.anki_connection().execute_batch(
            "UPDATE notes SET usn = 7; UPDATE cards SET usn = 7, type = 2, queue = 2, ivl = 9",
        )?;
        let cards_before = user.list_cards_for_note(id)?;
        clock.advance_ms(60_000);
        import(&mut user, &author.package()?, &clock)?;
        assert_eq!(
            note(&user, id)?.usn,
            7,
            "an identical note is not rewritten"
        );
        assert_eq!(
            user.list_cards_for_note(id)?,
            cards_before,
            "existing cards are kept"
        );
        Ok(())
    }

    #[test]
    fn renamed_fields_still_merge_by_identity() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut author = Author::new(&mut clock)?;
        let id = author.note_id;
        let mut user = Collection::open_in_memory(&clock)?;
        import(&mut user, &author.package()?, &clock)?;
        let ntid = note(&user, id)?.notetype_id;
        user.anki_connection().execute(
            "UPDATE fields SET name = 'English' WHERE ntid = ?1 AND ord = 1",
            [ntid],
        )?;
        clock.advance_ms(60_000);
        author.edit(&["猫", "feline", ""], &mut clock)?;
        let report = import(&mut user, &author.package()?, &clock)?;
        assert!(
            report.upstream_conflicts.is_empty(),
            "{:?}",
            report.upstream_conflicts
        );
        assert_eq!(note(&user, id)?.fields, strings(&["猫", "feline", ""]));
        Ok(())
    }

    #[test]
    fn user_only_fields_survive_and_author_updates_to_removed_fields_are_reported() -> MataResult<()>
    {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut author = Author::new(&mut clock)?;
        let id = author.note_id;
        let mut user = Collection::open_in_memory(&clock)?;
        import(&mut user, &author.package()?, &clock)?;
        // The user swaps the package's "Notes" for a field of their own.
        let ntid = note(&user, id)?.notetype_id;
        replace_local_field(&user, ntid, 2, "Mine")?;
        user.update_note_fields(id, &strings(&["猫", "cat", "my mnemonic"]), &clock)?;
        clock.advance_ms(60_000);
        author.edit(&["猫", "feline", "from the author"], &mut clock)?;
        let report = import(&mut user, &author.package()?, &clock)?;
        assert_eq!(report.notes_merged, 1);
        assert_eq!(
            report.upstream_conflicts,
            vec![UpstreamFieldReport {
                note_id: id,
                field: "Notes".to_string(),
                outcome: UpstreamFieldOutcome::NoLocalField {
                    upstream: "from the author".to_string(),
                },
            }]
        );
        let merged = note(&user, id)?;
        assert_eq!(merged.notetype_id, ntid);
        assert_eq!(merged.fields, strings(&["猫", "feline", "my mnemonic"]));
        assert_eq!(user.list_cards_for_note(id)?.len(), 1);
        user.sanity_check()?;
        Ok(())
    }

    #[test]
    fn adopt_is_a_no_op_and_records_survive_reopening() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let author = Author::new(&mut clock)?;
        let mut user = Collection::open_in_memory(&clock)?;
        import(&mut user, &author.package()?, &clock)?;
        let before = user.note_upstream(author.note_id)?;
        (COMPONENT.adopt)(user.anki_connection())?;
        (COMPONENT.adopt)(user.anki_connection())?;
        assert_eq!(user.note_upstream(author.note_id)?, before);
        let lusn: i64 = user.anki_connection().query_row(
            "SELECT lusn FROM mata.note_upstream WHERE note_id = ?1",
            [author.note_id],
            |r| r.get(0),
        )?;
        assert_eq!(lusn, -1);
        Ok(())
    }
}
