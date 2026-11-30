//! Merges a package's deck configs, decks and notetypes into an existing collection
//! with upstream Anki's `.apkg` import semantics (default, non-merging mode; see
//! `rslib/src/import_export/package/apkg/import/{decks,notes}.rs`).
//!
//! The rules matter because Schema v18 has unique name indexes on `decks` and
//! `notetypes`: a blind `INSERT OR REPLACE` of an incoming "Basic" with a different
//! id makes SQLite *delete* the existing "Basic" row and orphan its fields, cards and
//! notes. Instead:
//! - deck configs are added only when their id is new;
//! - decks are matched by name: a same-kind match absorbs the incoming deck, a
//!   different-kind clash is renamed with a suffix (and its children follow);
//! - notetypes are matched by id: an equal schema is updated when newer, a different
//!   schema is added as a duplicate with a fresh id (reusing an earlier duplicate of
//!   the same original), and every added notetype gets a unique name (`+` suffix).
//!
//! The returned [`ImportRemap`] rewrites incoming `notes.mid` and `cards.did/odid`.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension};

use crate::error::{MataError, MataResult};
use crate::platform::Clock;
use crate::schema_proto::{
    DeckKind, deck_kind, decode_deck_kind, decode_field_config, decode_notetype_config,
    decode_template_config, default_deck_common_bytes, default_deck_kind_bytes, encode_deck_kind,
    encode_notetype_config,
};
use crate::schema11::{DECK_NAME_SEPARATOR, NotetypeRows, normalize_native_deck_name};
use crate::sync_support::{SyncDeckConfigRow, SyncDeckRow};

/// Default deck config id (`deck_config.id = 1`), which upstream never lets an
/// imported deck switch *to* when merging (`update_normal_with_other`).
const DEFAULT_DECK_CONFIG_ID: i64 = 1;

/// Incoming-id → stored-id rewrites produced by the merge.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ImportRemap {
    notetypes: BTreeMap<i64, i64>,
    decks: BTreeMap<i64, i64>,
}

impl ImportRemap {
    pub(crate) fn notetype(&self, id: i64) -> i64 {
        self.notetypes.get(&id).copied().unwrap_or(id)
    }

    /// `0` (no original deck) is never remapped.
    pub(crate) fn deck(&self, id: i64) -> i64 {
        self.decks.get(&id).copied().unwrap_or(id)
    }
}

/// Counts of rows the merge wrote (absorbed or skipped rows are not counted).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MergeCounts {
    pub decks: usize,
    pub notetypes: usize,
}

pub(crate) fn merge_package_objects(
    tx: &Connection,
    deck_configs: &[SyncDeckConfigRow],
    decks: Vec<SyncDeckRow>,
    notetypes: Vec<NotetypeRows>,
    clock: &dyn Clock,
) -> MataResult<(ImportRemap, MergeCounts)> {
    let mut remap = ImportRemap::default();
    let mut counts = MergeCounts::default();
    import_deck_configs(tx, deck_configs)?;
    counts.decks = import_decks(tx, decks, clock, &mut remap)?;
    counts.notetypes = import_notetypes(tx, notetypes, clock, &mut remap)?;
    Ok((remap, counts))
}

fn import_deck_configs(tx: &Connection, rows: &[SyncDeckConfigRow]) -> MataResult<()> {
    for row in rows {
        tx.execute(
            "INSERT OR IGNORE INTO deck_config (id, name, mtime_secs, usn, config)
             VALUES (?1, ?2, ?3, -1, ?4)",
            (row.id, &row.name, row.mtime_secs, &row.config),
        )?;
    }
    Ok(())
}

fn import_decks(
    tx: &Connection,
    mut decks: Vec<SyncDeckRow>,
    clock: &dyn Clock,
    remap: &mut ImportRemap,
) -> MataResult<usize> {
    // Parents before children, so a renamed parent's prefix is known when its
    // children arrive.
    decks.sort_by_key(|d| (d.name.split(DECK_NAME_SEPARATOR).count(), d.id));
    let unique_suffix = clock.now_epoch_secs().to_string();
    let mut renamed_parents: Vec<(String, String)> = Vec::new();
    let mut written = 0usize;

    for mut deck in decks {
        let incoming_id = deck.id;
        deck.name = reparented(&normalize_native_deck_name(&deck.name), &renamed_parents);
        let incoming_kind = decode_deck_kind(&deck.kind)?;

        if let Some((existing_id, existing_kind)) = deck_by_name(tx, &deck.name)? {
            if is_filtered(&existing_kind) == is_filtered(&incoming_kind) {
                let merged = merged_deck_kind(existing_kind, &incoming_kind);
                tx.execute(
                    "UPDATE decks SET kind = ?1, mtime_secs = ?2, usn = -1 WHERE id = ?3",
                    (
                        encode_deck_kind(&merged),
                        clock.now_epoch_secs(),
                        existing_id,
                    ),
                )?;
                remap.decks.insert(incoming_id, existing_id);
                written += 1;
                continue;
            }
            let old_parent = format!("{}{DECK_NAME_SEPARATOR}", deck.name);
            deck.name = format!("{} {unique_suffix}", deck.name);
            renamed_parents.push((old_parent, format!("{}{DECK_NAME_SEPARATOR}", deck.name)));
        }

        ensure_parent_decks(tx, &deck.name, clock)?;
        let id = if row_exists(tx, "decks", incoming_id)? {
            fresh_id(tx, "decks", clock)?
        } else {
            incoming_id
        };
        tx.execute(
            "INSERT INTO decks (id, name, mtime_secs, usn, common, kind)
             VALUES (?1, ?2, ?3, -1, ?4, ?5)",
            (id, &deck.name, deck.mtime_secs, &deck.common, &deck.kind),
        )?;
        if id != incoming_id {
            remap.decks.insert(incoming_id, id);
        }
        written += 1;
    }
    Ok(written)
}

fn reparented(name: &str, renamed_parents: &[(String, String)]) -> String {
    renamed_parents
        .iter()
        .find(|(old, _)| name.starts_with(old.as_str()))
        .map_or_else(
            || name.to_string(),
            |(old, new)| name.replacen(old.as_str(), new, 1),
        )
}

fn deck_by_name(tx: &Connection, name: &str) -> MataResult<Option<(i64, DeckKind)>> {
    let row: Option<(i64, Vec<u8>)> = tx
        .query_row("SELECT id, kind FROM decks WHERE name = ?1", [name], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .optional()?;
    row.map(|(id, kind)| Ok((id, decode_deck_kind(&kind)?)))
        .transpose()
}

fn is_filtered(kind: &DeckKind) -> bool {
    matches!(kind.kind, Some(deck_kind::Kind::Filtered(_)))
}

/// Upstream `update_normal_with_other` / filtered replacement.
fn merged_deck_kind(mut existing: DeckKind, incoming: &DeckKind) -> DeckKind {
    match (&mut existing.kind, &incoming.kind) {
        (Some(deck_kind::Kind::Normal(normal)), Some(deck_kind::Kind::Normal(other))) => {
            if !other.description.is_empty() {
                normal.markdown_description = other.markdown_description;
                normal.description.clone_from(&other.description);
            }
            if other.config_id != DEFAULT_DECK_CONFIG_ID {
                normal.config_id = other.config_id;
            }
            normal.review_limit = other.review_limit.or(normal.review_limit);
            normal.new_limit = other.new_limit.or(normal.new_limit);
            normal.review_limit_today = other.review_limit_today.or(normal.review_limit_today);
            normal.new_limit_today = other.new_limit_today.or(normal.new_limit_today);
        }
        (Some(deck_kind::Kind::Filtered(filtered)), Some(deck_kind::Kind::Filtered(other))) => {
            *filtered = other.clone();
        }
        _ => {}
    }
    existing
}

/// Upstream `match_or_create_parents`: missing ancestors become normal decks on the
/// default config.
fn ensure_parent_decks(tx: &Connection, name: &str, clock: &dyn Clock) -> MataResult<()> {
    let components: Vec<&str> = name.split(DECK_NAME_SEPARATOR).collect();
    for depth in 1..components.len() {
        let parent = components[..depth].join(&DECK_NAME_SEPARATOR.to_string());
        if deck_by_name(tx, &parent)?.is_none() {
            let id = fresh_id(tx, "decks", clock)?;
            tx.execute(
                "INSERT INTO decks (id, name, mtime_secs, usn, common, kind)
                 VALUES (?1, ?2, ?3, -1, ?4, ?5)",
                (
                    id,
                    &parent,
                    clock.now_epoch_secs(),
                    default_deck_common_bytes(),
                    default_deck_kind_bytes(DEFAULT_DECK_CONFIG_ID),
                ),
            )?;
        }
    }
    Ok(())
}

fn import_notetypes(
    tx: &Connection,
    notetypes: Vec<NotetypeRows>,
    clock: &dyn Clock,
    remap: &mut ImportRemap,
) -> MataResult<usize> {
    let mut written = 0usize;
    for mut incoming in notetypes {
        let original_id = incoming.notetype.id;
        // Upstream records where a notetype came from so a later re-import of the
        // same original reuses its duplicate instead of piling up copies.
        let mut cfg = decode_notetype_config(&incoming.notetype.config)?;
        cfg.original_id.get_or_insert(original_id);
        incoming.notetype.config = encode_notetype_config(&cfg);
        let incoming_schema = schema_of(&incoming)?;

        let target = match load_notetype(tx, original_id)? {
            None => None,
            Some(existing) if schema_of(&existing)?.matches(&incoming_schema) => Some(existing),
            Some(_) => previously_duplicated(tx, original_id, &incoming_schema)?,
        };

        match target {
            Some(existing) => {
                let id = existing.notetype.id;
                if id != original_id {
                    remap.notetypes.insert(original_id, id);
                }
                // UpdateCondition::IfNewer, upstream's default.
                if existing.notetype.mtime_secs < incoming.notetype.mtime_secs {
                    write_notetype(tx, &incoming, id, true)?;
                    written += 1;
                }
            }
            None if row_exists(tx, "notetypes", original_id)? => {
                let id = fresh_id(tx, "notetypes", clock)?;
                write_notetype(tx, &incoming, id, false)?;
                remap.notetypes.insert(original_id, id);
                written += 1;
            }
            None => {
                write_notetype(tx, &incoming, original_id, false)?;
                written += 1;
            }
        }
    }
    Ok(written)
}

/// The parts of a notetype that `equal_schema` compares: one identity per field and
/// per template, in order (stable config id when both sides have one, else name).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Schema {
    fields: Vec<(Option<i64>, String)>,
    templates: Vec<(Option<i64>, String)>,
}

impl Schema {
    fn matches(&self, other: &Schema) -> bool {
        fn same(a: &[(Option<i64>, String)], b: &[(Option<i64>, String)]) -> bool {
            a.len() == b.len()
                && a.iter()
                    .zip(b)
                    .all(|((id_a, name_a), (id_b, name_b))| match (id_a, id_b) {
                        (Some(x), Some(y)) => x == y,
                        _ => name_a == name_b,
                    })
        }
        same(&self.fields, &other.fields) && same(&self.templates, &other.templates)
    }
}

fn schema_of(rows: &NotetypeRows) -> MataResult<Schema> {
    let mut fields = rows.fields.clone();
    fields.sort_by_key(|f| f.ord);
    let mut templates = rows.templates.clone();
    templates.sort_by_key(|t| t.ord);
    Ok(Schema {
        fields: fields
            .iter()
            .map(|f| Ok((decode_field_config(&f.config)?.id, f.name.clone())))
            .collect::<MataResult<_>>()?,
        templates: templates
            .iter()
            .map(|t| {
                Ok((
                    decode_template_config(&t.name, &t.config)?.0.id,
                    t.name.clone(),
                ))
            })
            .collect::<MataResult<_>>()?,
    })
}

fn load_notetype(tx: &Connection, id: i64) -> MataResult<Option<NotetypeRows>> {
    let Some(notetype) = tx
        .query_row(
            "SELECT id, name, mtime_secs, usn, config FROM notetypes WHERE id = ?1",
            [id],
            |r| {
                Ok(crate::sync_support::SyncNotetypeRow {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    mtime_secs: r.get(2)?,
                    usn: r.get(3)?,
                    config: r.get(4)?,
                })
            },
        )
        .optional()?
    else {
        return Ok(None);
    };
    let fields = tx
        .prepare("SELECT ntid, ord, name, config FROM fields WHERE ntid = ?1 ORDER BY ord")?
        .query_map([id], |r| {
            Ok(crate::sync_support::SyncFieldRow {
                ntid: r.get(0)?,
                ord: r.get(1)?,
                name: r.get(2)?,
                config: r.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let templates = tx
        .prepare(
            "SELECT ntid, ord, name, mtime_secs, usn, config FROM templates
             WHERE ntid = ?1 ORDER BY ord",
        )?
        .query_map([id], |r| {
            Ok(crate::sync_support::SyncTemplateRow {
                ntid: r.get(0)?,
                ord: r.get(1)?,
                name: r.get(2)?,
                mtime_secs: r.get(3)?,
                usn: r.get(4)?,
                config: r.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(NotetypeRows {
        notetype,
        fields,
        templates,
    }))
}

/// Upstream `get_previously_duplicated_notetype`.
fn previously_duplicated(
    tx: &Connection,
    original_id: i64,
    schema: &Schema,
) -> MataResult<Option<NotetypeRows>> {
    let ids: Vec<i64> = tx
        .prepare("SELECT id FROM notetypes WHERE id != ?1 ORDER BY id")?
        .query_map([original_id], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    for id in ids {
        let Some(rows) = load_notetype(tx, id)? else {
            continue;
        };
        if decode_notetype_config(&rows.notetype.config)?.original_id == Some(original_id)
            && schema_of(&rows)?.matches(schema)
        {
            return Ok(Some(rows));
        }
    }
    Ok(None)
}

/// Writes `rows` under notetype id `id`, replacing an existing row's fields and
/// templates when `replace` is set, and appending `+` until the name is unique
/// (upstream `ensure_notetype_name_unique`).
fn write_notetype(tx: &Connection, rows: &NotetypeRows, id: i64, replace: bool) -> MataResult<()> {
    if rows.fields.is_empty() || rows.templates.is_empty() {
        return Err(MataError::InvalidInput(format!(
            "notetype {} needs at least one field and one template",
            rows.notetype.id
        )));
    }
    let mut name = rows.notetype.name.clone();
    loop {
        let holder: Option<i64> = tx
            .query_row("SELECT id FROM notetypes WHERE name = ?1", [&name], |r| {
                r.get(0)
            })
            .optional()?;
        match holder {
            Some(holder) if holder != id => name.push('+'),
            _ => break,
        }
    }
    if replace {
        tx.execute(
            "UPDATE notetypes SET name = ?1, mtime_secs = ?2, usn = -1, config = ?3 WHERE id = ?4",
            (&name, rows.notetype.mtime_secs, &rows.notetype.config, id),
        )?;
        tx.execute("DELETE FROM fields WHERE ntid = ?1", [id])?;
        tx.execute("DELETE FROM templates WHERE ntid = ?1", [id])?;
    } else {
        tx.execute(
            "INSERT INTO notetypes (id, name, mtime_secs, usn, config) VALUES (?1, ?2, ?3, -1, ?4)",
            (id, &name, rows.notetype.mtime_secs, &rows.notetype.config),
        )?;
    }
    for field in &rows.fields {
        tx.execute(
            "INSERT INTO fields (ntid, ord, name, config) VALUES (?1, ?2, ?3, ?4)",
            (id, field.ord, &field.name, &field.config),
        )?;
    }
    for template in &rows.templates {
        tx.execute(
            "INSERT INTO templates (ntid, ord, name, mtime_secs, usn, config)
             VALUES (?1, ?2, ?3, ?4, -1, ?5)",
            (
                id,
                template.ord,
                &template.name,
                template.mtime_secs,
                &template.config,
            ),
        )?;
    }
    Ok(())
}

fn row_exists(tx: &Connection, table: &'static str, id: i64) -> MataResult<bool> {
    Ok(tx
        .query_row(
            &format!("SELECT 1 FROM {table} WHERE id = ?1"),
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// A new id above every existing one and no earlier than now, like Anki's
/// millisecond-timestamp ids.
fn fresh_id(tx: &Connection, table: &'static str, clock: &dyn Clock) -> MataResult<i64> {
    let max: Option<i64> =
        tx.query_row(&format!("SELECT max(id) FROM {table}"), [], |r| r.get(0))?;
    Ok(clock.now_epoch_ms().max(max.unwrap_or(0) + 1))
}
