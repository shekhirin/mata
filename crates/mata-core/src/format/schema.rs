//! Notetype schema changes as replayable operations.
//!
//! In Anki, adding, removing or reordering a notetype's fields changes the collection's
//! schema stamp (`col.scm`), and any sync after that must be a full one: Sync v11 moves
//! rows, and cannot tell a peer to re-lay-out every note of a notetype. Mata records each
//! such change as a [`SchemaOp`] keyed by stable field ids. A Mata peer that last
//! agreed with us at the op's `before_scm` replays it, reaching the same notes and the
//! same `after_scm`, and the next sync is an ordinary one. Anki clients still see the
//! stamp change and full-sync, exactly as they would against Anki.
//!
//! Replaying must give every peer byte-identical results, so the rewrite of notes keeps
//! each note's `mod` and `usn`: it is a change of layout both sides make, not an edit
//! one side uploads.

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::collection::{
    ANKI_FIELD_SEPARATOR, NOTETYPE_FIELDS_MAX, TemplateSpec, card_requirements, derive_note_keys,
};
use crate::error::{MataError, MataResult};
use crate::format::Component;
use crate::schema_proto::{
    FieldConfig, decode_field_config, decode_notetype_config, decode_template_config,
    encode_field_config, encode_notetype_config, encode_template_config,
};

pub const COMPONENT: Component = Component {
    name: "schema",
    migrations: &[MIGRATION_1],
    triggers: "",
    synced: &[],
    adopt: |_| Ok(()),
};

// Ops are not replicated as rows: a server accepts one only by replaying it (see
// `mata-sync`'s layer exchange), so they travel in that exchange instead.
const MIGRATION_1: &str = r#"
CREATE TABLE mata.schema_ops (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    before_scm  INTEGER NOT NULL,
    after_scm   INTEGER NOT NULL,
    op          TEXT NOT NULL,
    mod         INTEGER NOT NULL,
    -- -1 until a Mata server has accepted the op.
    lusn        INTEGER NOT NULL DEFAULT -1
) STRICT;
CREATE INDEX mata.ix_schema_ops_before ON schema_ops (before_scm);

-- The last layer sequence number received from each Mata server (see
-- [`super::exchange`]); per server, because each numbers its own.
CREATE TABLE mata.layer_servers (
    server      TEXT NOT NULL PRIMARY KEY,
    lusn        INTEGER NOT NULL,
    table_index INTEGER NOT NULL,
    row         INTEGER NOT NULL
) STRICT;
"#;

/// A schema change, naming fields by their stable id (see [`super::identity`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SchemaOp {
    AddField {
        notetype_id: i64,
        field_id: i64,
        name: String,
        ord: u32,
    },
    RemoveField {
        notetype_id: i64,
        field_id: i64,
    },
    MoveField {
        notetype_id: i64,
        field_id: i64,
        ord: u32,
    },
}

impl SchemaOp {
    pub fn notetype_id(&self) -> i64 {
        match self {
            SchemaOp::AddField { notetype_id, .. }
            | SchemaOp::RemoveField { notetype_id, .. }
            | SchemaOp::MoveField { notetype_id, .. } => *notetype_id,
        }
    }
}

/// An op as applied: the stamps it moves the collection between, and who made it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaOpRecord {
    pub id: String,
    pub before_scm: i64,
    pub after_scm: i64,
    pub op: SchemaOp,
    pub mod_secs: i64,
}

/// What the notetype row's usn becomes when an op is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotetypeUsn {
    /// Made here: the notetype uploads on the next sync.
    Pending,
    /// Replayed on a sync server: served to clients as a change at the server's usn.
    Server,
    /// Replayed on a device from its server: the server already has this notetype.
    Keep,
}

struct FieldRow {
    name: String,
    config: FieldConfig,
}

fn field_rows(conn: &Connection, notetype_id: i64) -> MataResult<Vec<FieldRow>> {
    let mut stmt = conn.prepare("SELECT name, config FROM fields WHERE ntid = ?1 ORDER BY ord")?;
    let rows = stmt.query_map([notetype_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (name, blob) = row?;
        out.push(FieldRow {
            name,
            config: decode_field_config(&blob)?,
        });
    }
    Ok(out)
}

fn position_of(rows: &[FieldRow], field_id: i64, notetype_id: i64) -> MataResult<usize> {
    rows.iter()
        .position(|r| r.config.id == Some(field_id))
        .ok_or_else(|| MataError::NotFound(format!("field {field_id} of notetype {notetype_id}")))
}

/// Mentions of a field in a template: `{{Name}}`, `{{#Name}}`, `{{^Name}}`, `{{/Name}}`
/// and `{{filter:...:Name}}`. Whitespace around the name is as Anki's parser allows.
fn template_mentions(template: &str, field: &str) -> bool {
    tag_names(template).any(|name| name == field)
}

fn tag_names(template: &str) -> impl Iterator<Item = &str> {
    template.split("{{").skip(1).filter_map(|rest| {
        let (inner, _) = rest.split_once("}}")?;
        let inner = inner.trim();
        let inner = inner.strip_prefix(['#', '^', '/']).unwrap_or(inner);
        Some(inner.rsplit(':').next().unwrap_or(inner).trim())
    })
}

/// Rewrites every mention of field `from` (see [`template_mentions`]) to `to`, leaving
/// everything else byte-for-byte.
pub(crate) fn rename_mentions(template: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let inner = &after[..end];
        // The field name is the last `:`-separated part, after any section sigil.
        let name_start = inner.rfind(':').map_or_else(
            || {
                inner
                    .find(|c: char| !c.is_whitespace() && !matches!(c, '#' | '^' | '/'))
                    .unwrap_or(0)
            },
            |i| i + 1,
        );
        let (head, name) = inner.split_at(name_start);
        let trimmed = name.trim();
        out.push_str("{{");
        if trimmed == from {
            let lead = &name[..name.len() - name.trim_start().len()];
            let trail = &name[name.trim_end().len()..];
            out.push_str(head);
            out.push_str(lead);
            out.push_str(to);
            out.push_str(trail);
        } else {
            out.push_str(inner);
        }
        out.push_str("}}");
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    out
}

/// Renames a field and its template mentions. Not a schema change (as in Anki): the
/// notetype syncs as an ordinary changed row.
pub fn rename_field(
    conn: &Connection,
    notetype_id: i64,
    field_id: i64,
    name: &str,
    mod_secs: i64,
) -> MataResult<()> {
    let name = name.trim();
    if name.is_empty() {
        return Err(MataError::InvalidInput(
            "field name cannot be empty".to_string(),
        ));
    }
    // Anki's template syntax cannot name such a field (forums 46171).
    if name.contains([':', '{', '}', '"']) || name.starts_with(['#', '^', '/']) {
        return Err(MataError::InvalidInput(format!(
            "field name {name} cannot be used in templates"
        )));
    }
    let rows = field_rows(conn, notetype_id)?;
    let at = position_of(&rows, field_id, notetype_id)?;
    let old = rows[at].name.clone();
    if old == name {
        return Ok(());
    }
    if rows
        .iter()
        .enumerate()
        .any(|(i, r)| i != at && r.name.eq_ignore_ascii_case(name))
    {
        return Err(MataError::InvalidInput(format!(
            "notetype already has a field {name}"
        )));
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE fields SET name = ?1 WHERE ntid = ?2 AND ord = ?3",
        (name, notetype_id, at as i64),
    )?;
    let templates: Vec<(i64, String, Vec<u8>)> = {
        let mut stmt =
            tx.prepare("SELECT ord, name, config FROM templates WHERE ntid = ?1 ORDER BY ord")?;
        let rows = stmt.query_map([notetype_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (ord, template_name, blob) in templates {
        let (mut cfg, _) = decode_template_config(&template_name, &blob)?;
        let q = rename_mentions(&cfg.q_format, &old, name);
        let a = rename_mentions(&cfg.a_format, &old, name);
        if q != cfg.q_format || a != cfg.a_format {
            cfg.q_format = q;
            cfg.a_format = a;
            tx.execute(
                "UPDATE templates SET config = ?1, mtime_secs = ?2, usn = -1 WHERE ntid = ?3 AND ord = ?4",
                (encode_template_config(&cfg), mod_secs, notetype_id, ord),
            )?;
        }
    }
    tx.execute(
        "UPDATE notetypes SET mtime_secs = ?1, usn = -1 WHERE id = ?2",
        (mod_secs, notetype_id),
    )?;
    tx.commit()?;
    Ok(())
}

/// Applies `op` to the collection and records it. `scm` is the stamp the collection
/// moves to; callers making a new op pass a fresh one, replays pass the op's.
fn apply(
    conn: &Connection,
    op: &SchemaOp,
    notetype_usn: NotetypeUsn,
    mod_secs: i64,
) -> MataResult<()> {
    let notetype_id = op.notetype_id();
    let (nt_config, nt_usn, nt_mtime): (Vec<u8>, i64, i64) = conn
        .query_row(
            "SELECT config, usn, mtime_secs FROM notetypes WHERE id = ?1",
            [notetype_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))?;
    let mut cfg = decode_notetype_config(&nt_config)?;
    let mut rows = field_rows(conn, notetype_id)?;
    let old_ids: Vec<Option<i64>> = rows.iter().map(|r| r.config.id).collect();
    let sort_field_id = rows
        .get(cfg.sort_field_idx as usize)
        .and_then(|r| r.config.id);

    let mut templates: Vec<(String, Vec<u8>)> = {
        let mut stmt =
            conn.prepare("SELECT name, config FROM templates WHERE ntid = ?1 ORDER BY ord")?;
        let rows = stmt.query_map([notetype_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };

    match op {
        SchemaOp::AddField {
            field_id,
            name,
            ord,
            ..
        } => {
            let name = name.trim();
            if name.is_empty() {
                return Err(MataError::InvalidInput(
                    "field name cannot be empty".to_string(),
                ));
            }
            if rows.iter().any(|r| r.name.eq_ignore_ascii_case(name)) {
                return Err(MataError::InvalidInput(format!(
                    "notetype already has a field {name}"
                )));
            }
            if rows.iter().any(|r| r.config.id == Some(*field_id)) {
                return Err(MataError::InvalidInput(format!(
                    "field id {field_id} is taken"
                )));
            }
            if rows.len() + 1 > NOTETYPE_FIELDS_MAX {
                return Err(MataError::BoundExceeded {
                    name: "notetype_fields",
                    limit: NOTETYPE_FIELDS_MAX,
                });
            }
            let at = *ord as usize;
            if at > rows.len() {
                return Err(MataError::InvalidInput(format!(
                    "field position {at} is past the end"
                )));
            }
            rows.insert(
                at,
                FieldRow {
                    name: name.to_string(),
                    config: FieldConfig {
                        id: Some(*field_id),
                        ..FieldConfig::default_preset()
                    },
                },
            );
        }
        SchemaOp::RemoveField { field_id, .. } => {
            let at = position_of(&rows, *field_id, notetype_id)?;
            if rows.len() == 1 {
                return Err(MataError::InvalidInput(
                    "a notetype keeps at least one field".to_string(),
                ));
            }
            let name = rows[at].name.clone();
            for (template_name, blob) in &templates {
                let (_, spec) = decode_template_config(template_name, blob)?;
                if template_mentions(&spec.qfmt, &name) || template_mentions(&spec.afmt, &name) {
                    // Anki silently strips the mentions; that changes what cards show
                    // without saying so, and is refused instead.
                    return Err(MataError::InvalidInput(format!(
                        "template {template_name} still uses field {name}"
                    )));
                }
            }
            rows.remove(at);
        }
        SchemaOp::MoveField { field_id, ord, .. } => {
            let from = position_of(&rows, *field_id, notetype_id)?;
            let to = *ord as usize;
            if to >= rows.len() {
                return Err(MataError::InvalidInput(format!(
                    "field position {to} is past the end"
                )));
            }
            let row = rows.remove(from);
            rows.insert(to, row);
        }
    }

    // Old position of each new field, by id; a new field has none.
    let mapping: Vec<Option<usize>> = rows
        .iter()
        .map(|r| {
            r.config
                .id
                .and_then(|id| old_ids.iter().position(|o| *o == Some(id)))
        })
        .collect();

    conn.execute("DELETE FROM fields WHERE ntid = ?1", [notetype_id])?;
    for (ord, row) in rows.iter().enumerate() {
        conn.execute(
            "INSERT INTO fields (ntid, ord, name, config) VALUES (?1, ?2, ?3, ?4)",
            (
                notetype_id,
                ord as i64,
                &row.name,
                encode_field_config(&row.config),
            ),
        )?;
    }

    // Upstream keeps sorting on the same field when it moves, and falls back to the
    // first field when the sort field is removed.
    cfg.sort_field_idx = sort_field_id
        .and_then(|id| rows.iter().position(|r| r.config.id == Some(id)))
        .unwrap_or(0) as u32;
    let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
    let specs: Vec<TemplateSpec> = templates
        .iter_mut()
        .map(|(name, blob)| decode_template_config(name, blob).map(|(_, spec)| spec))
        .collect::<MataResult<_>>()?;
    cfg.reqs = card_requirements(&names, &specs);
    let usn = match notetype_usn {
        NotetypeUsn::Pending => -1,
        NotetypeUsn::Server => {
            conn.query_row("SELECT usn FROM col WHERE id = 1", [], |r| r.get(0))?
        }
        NotetypeUsn::Keep => nt_usn,
    };
    // A replay keeps the notetype's mtime. The device that made the op uploads its
    // notetype, stamped with the op's time, in its next Anki sync, and Anki settles
    // notetypes by mtime, taking the incoming copy unless its own is strictly newer, on
    // both ends of a sync. Had the server's replay stamped its copy with that same
    // time, a rename made on the device just before the op would tie with the server's
    // copy, and each end would take the other's, swapping their names for good.
    let mtime = match notetype_usn {
        NotetypeUsn::Pending => mod_secs,
        NotetypeUsn::Server | NotetypeUsn::Keep => nt_mtime,
    };
    conn.execute(
        "UPDATE notetypes SET config = ?1, mtime_secs = ?2, usn = ?3 WHERE id = ?4",
        (encode_notetype_config(&cfg), mtime, usn, notetype_id),
    )?;
    // Templates are unchanged, but re-encoding keeps their bytes canonical on every peer.
    for (ord, (_, blob)) in templates.iter().enumerate() {
        let (tcfg, _) = decode_template_config("", blob)?;
        conn.execute(
            "UPDATE templates SET config = ?1 WHERE ntid = ?2 AND ord = ?3",
            (encode_template_config(&tcfg), notetype_id, ord as i64),
        )?;
    }

    conn.execute(
        "INSERT OR IGNORE INTO temp.mata_capture_paused (one) VALUES (1)",
        [],
    )?;
    let result = relayout_notes(conn, notetype_id, &mapping);
    conn.execute("DELETE FROM temp.mata_capture_paused", [])?;
    result
}

fn relayout_notes(
    conn: &Connection,
    notetype_id: i64,
    mapping: &[Option<usize>],
) -> MataResult<()> {
    let notes: Vec<(i64, String)> = {
        let mut stmt = conn.prepare("SELECT id, flds FROM notes WHERE mid = ?1 ORDER BY id")?;
        let rows = stmt.query_map([notetype_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let separator = ANKI_FIELD_SEPARATOR.to_string();
    for (note_id, flds) in notes {
        let old: Vec<&str> = flds.split(ANKI_FIELD_SEPARATOR).collect();
        let new: Vec<&str> = mapping
            .iter()
            .map(|from| from.and_then(|i| old.get(i).copied()).unwrap_or(""))
            .collect();
        let keys = derive_note_keys(conn, notetype_id, &new)?;
        conn.execute(
            "UPDATE notes SET flds = ?1, sfld = ?2, csum = ?3 WHERE id = ?4",
            (
                new.join(&separator),
                &keys.sort_field,
                keys.checksum,
                note_id,
            ),
        )?;
    }
    Ok(())
}

fn record(conn: &Connection, rec: &SchemaOpRecord, lusn: i64) -> MataResult<()> {
    conn.execute(
        "INSERT INTO mata.schema_ops (id, before_scm, after_scm, op, mod, lusn)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        (
            &rec.id,
            rec.before_scm,
            rec.after_scm,
            serde_json::to_string(&rec.op)?,
            rec.mod_secs,
            lusn,
        ),
    )?;
    Ok(())
}

pub fn current_scm(conn: &Connection) -> MataResult<i64> {
    Ok(conn.query_row("SELECT scm FROM col WHERE id = 1", [], |r| r.get(0))?)
}

/// Makes a schema change here. The new stamp is `now_ms`, moved past the current one
/// if the clock has not advanced, because peers chain ops by stamp.
pub fn make(
    conn: &Connection,
    id: String,
    op: SchemaOp,
    now_ms: i64,
) -> MataResult<SchemaOpRecord> {
    let before_scm = current_scm(conn)?;
    let rec = SchemaOpRecord {
        id,
        before_scm,
        after_scm: now_ms.max(before_scm + 1),
        op,
        mod_secs: now_ms.div_euclid(1000),
    };
    let tx = conn.unchecked_transaction()?;
    apply(&tx, &rec.op, NotetypeUsn::Pending, rec.mod_secs)?;
    tx.execute(
        "UPDATE col SET scm = ?1, mod = ?2 WHERE id = 1",
        (rec.after_scm, now_ms),
    )?;
    record(&tx, &rec, -1)?;
    tx.commit()?;
    Ok(rec)
}

/// Replays an op made elsewhere. Refused unless this collection is at the op's
/// `before_scm`: anywhere else the notes are not in the layout the op rewrites.
pub fn replay(
    conn: &Connection,
    rec: &SchemaOpRecord,
    notetype_usn: NotetypeUsn,
    lusn: i64,
    now_ms: i64,
) -> MataResult<()> {
    let scm = current_scm(conn)?;
    if scm != rec.before_scm {
        return Err(MataError::InvalidInput(format!(
            "schema op {} applies at stamp {}, the collection is at {scm}",
            rec.id, rec.before_scm
        )));
    }
    let tx = conn.unchecked_transaction()?;
    replay_in_transaction(&tx, rec, notetype_usn, lusn, now_ms)?;
    tx.commit()?;
    Ok(())
}

/// [`replay`] inside the caller's transaction, which must have checked the stamp.
pub(crate) fn replay_in_transaction(
    conn: &Connection,
    rec: &SchemaOpRecord,
    notetype_usn: NotetypeUsn,
    lusn: i64,
    _now_ms: i64,
) -> MataResult<()> {
    // A chain is walked by growing stamps (`chain_from`); an op that does not advance
    // the stamp would leave every device behind it unable to catch up but by full sync.
    if rec.after_scm <= rec.before_scm {
        return Err(MataError::InvalidInput(format!(
            "schema op {} moves the stamp from {} to {}, which is not forward",
            rec.id, rec.before_scm, rec.after_scm
        )));
    }
    apply(conn, &rec.op, notetype_usn, rec.mod_secs)?;
    // A replay only advances the schema stamp, not `col.mod`: Anki's `/sync/start`
    // compares `col.mod` (`lnewer`) to decide whose `config` table wins, so bumping
    // `col.mod` to local time on a clean peer makes it clobber the server's config.
    conn.execute("UPDATE col SET scm = ?1 WHERE id = 1", [rec.after_scm])?;
    record(conn, rec, lusn)
}

fn record_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, i64, i64, String, i64)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

fn decode(raw: (String, i64, i64, String, i64)) -> MataResult<SchemaOpRecord> {
    let (id, before_scm, after_scm, op, mod_secs) = raw;
    Ok(SchemaOpRecord {
        id,
        before_scm,
        after_scm,
        op: serde_json::from_str(&op)?,
        mod_secs,
    })
}

/// Ops made here that no Mata server has accepted yet, in the order they were made.
pub fn pending(conn: &Connection) -> MataResult<Vec<SchemaOpRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, before_scm, after_scm, op, mod FROM mata.schema_ops WHERE lusn = -1 ORDER BY seq",
    )?;
    let rows = stmt.query_map([], record_from_row)?;
    rows.map(|r| decode(r?)).collect()
}

pub fn mark_accepted(conn: &Connection, lusn: i64) -> MataResult<()> {
    conn.execute(
        "UPDATE mata.schema_ops SET lusn = ?1 WHERE lusn = -1",
        [lusn],
    )?;
    Ok(())
}

pub fn knows(conn: &Connection, op_id: &str) -> MataResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM mata.schema_ops WHERE id = ?1",
            [op_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The ops leading from stamp `from_scm` to the collection's current stamp, oldest
/// first; `None` if no recorded chain connects them (e.g. a full upload replaced the
/// collection since).
pub fn chain_from(conn: &Connection, from_scm: i64) -> MataResult<Option<Vec<SchemaOpRecord>>> {
    let target = current_scm(conn)?;
    let mut out = Vec::new();
    let mut at = from_scm;
    while at != target {
        let next = conn
            .query_row(
                "SELECT id, before_scm, after_scm, op, mod FROM mata.schema_ops
                 WHERE before_scm = ?1 ORDER BY seq DESC LIMIT 1",
                [at],
                record_from_row,
            )
            .optional()?;
        let Some(raw) = next else {
            return Ok(None);
        };
        let rec = decode(raw)?;
        // Stamps only grow along a chain, so this walk ends.
        if rec.after_scm <= at {
            return Ok(None);
        }
        at = rec.after_scm;
        out.push(rec);
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn template_mentions_cover_sections_and_filters() {
        for t in [
            "{{Back}}",
            "{{#Back}}x{{/Back}}",
            "{{^ Back }}",
            "{{furigana:Back}}",
            "{{text:hint:Back}}",
        ] {
            assert!(template_mentions(t, "Back"), "{t}");
        }
        assert!(!template_mentions("{{Backside}} {{FrontSide}}", "Back"));
    }

    #[test]
    fn rename_touches_only_mentions() {
        assert_eq!(
            rename_mentions(
                "A {{Back}} {{#Back}}x{{/Back}} {{^ Back }} {{furigana:Back}} {{Backside}} {{",
                "Back",
                "Rear"
            ),
            "A {{Rear}} {{#Rear}}x{{/Rear}} {{^ Rear }} {{furigana:Rear}} {{Backside}} {{"
        );
    }
}
