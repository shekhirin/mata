//! Notetype edits beyond fields, as upstream's card layout screen and note type manager
//! make them (rslib `notetype/mod.rs`, pylib `models.py`): card template sides and
//! names, styling, the notetype's name, cloning and removal.
//!
//! Editing a template, the styling or a name is an ordinary change that syncs as the
//! notetype row. Adding or removing a card type and removing a notetype change the
//! schema stamp, so the next sync is a full one, as in Anki. Unlike field edits (see
//! [`crate::format::schema`]) no schema op carries them to Mata peers: they create or
//! delete cards, whose ids a replay could not reproduce.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension};

use super::decks::{GRAVE_CARD, GRAVE_NOTE, add_grave};
use super::{Collection, ensure_template_fronts_unique, set_config_json};
use crate::cardgen::{CardGenRequest, generate_cards};
use crate::collection::{
    ANKI_FIELD_SEPARATOR, DeleteNotesReport, NOTETYPE_TEMPLATES_MAX, NotetypeRecord, TemplateSpec,
    card_requirements, derive_note_keys, parse_anki_tags,
};
use crate::error::{MataError, MataResult};
use crate::platform::{Clock, IdGenerator, Rng};
use crate::schema_proto::{
    NOTETYPE_KIND_CLOZE, NotetypeConfig, TemplateConfig, decode_notetype_config,
    decode_template_config, encode_notetype_config, encode_template_config,
    template_config_from_spec,
};
use crate::template::template_refs;

/// Names a template may use besides the notetype's fields (upstream `special_fields`).
const SPECIAL_FIELDS: &[&str] = &[
    "FrontSide",
    "Card",
    "CardFlag",
    "Deck",
    "Subdeck",
    "Tags",
    "Type",
    "CardID",
];

/// How notes move to another notetype (upstream `ChangeNotetypeRequest`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotetypeChangeMap {
    /// For each field of the new notetype, the old field whose content it takes.
    pub fields: Vec<Option<u32>>,
    /// For each card type of the new notetype, the old card type whose cards become its
    /// cards. `None` exactly when either notetype is cloze.
    pub templates: Option<Vec<Option<u32>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ChangeNotetypeReport {
    pub changed_notes: usize,
    pub removed_cards: usize,
    pub added_cards: usize,
}

struct TemplateRow {
    name: String,
    config: TemplateConfig,
    mtime_secs: i64,
    usn: i64,
}

impl TemplateRow {
    fn spec(&self) -> TemplateSpec {
        TemplateSpec {
            name: self.name.clone(),
            qfmt: self.config.q_format.clone(),
            afmt: self.config.a_format.clone(),
        }
    }
}

struct Notetype {
    id: i64,
    name: String,
    config: NotetypeConfig,
    fields: Vec<String>,
    templates: Vec<TemplateRow>,
}

impl Notetype {
    fn load(conn: &Connection, id: i64) -> MataResult<Self> {
        let (name, blob): (String, Vec<u8>) = conn
            .query_row(
                "SELECT name, config FROM notetypes WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| MataError::NotFound(format!("notetype {id}")))?;
        let mut stmt = conn.prepare("SELECT name FROM fields WHERE ntid = ?1 ORDER BY ord")?;
        let fields = stmt
            .query_map([id], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        let mut stmt = conn.prepare(
            "SELECT name, config, mtime_secs, usn FROM templates WHERE ntid = ?1 ORDER BY ord",
        )?;
        let rows = stmt
            .query_map([id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Vec<u8>>(1)?,
                    r.get(2)?,
                    r.get(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut templates = Vec::with_capacity(rows.len());
        for (tname, blob, mtime_secs, usn) in rows {
            let (config, _) = decode_template_config(&tname, &blob)?;
            templates.push(TemplateRow {
                name: tname,
                config,
                mtime_secs,
                usn,
            });
        }
        Ok(Self {
            id,
            name,
            config: decode_notetype_config(&blob)?,
            fields,
            templates,
        })
    }

    fn is_cloze(&self) -> bool {
        self.config.kind == NOTETYPE_KIND_CLOZE
    }

    fn specs(&self) -> Vec<TemplateSpec> {
        self.templates.iter().map(TemplateRow::spec).collect()
    }

    /// Upstream `ensure_template_names_unique`: a later template whose name an earlier
    /// one has (ignoring case) gets `+` appended until it is free.
    fn make_template_names_unique(&mut self) {
        let mut seen: Vec<String> = Vec::with_capacity(self.templates.len());
        for t in &mut self.templates {
            while seen.contains(&t.name.to_lowercase()) {
                t.name.push('+');
            }
            seen.push(t.name.to_lowercase());
        }
    }

    /// Upstream's checks before saving a notetype's templates
    /// (`ensure_valid_parsed_templates`, `ensure_template_fronts_unique`).
    fn check_templates(&self) -> MataResult<()> {
        let is_cloze = self.config.kind == NOTETYPE_KIND_CLOZE;
        for (i, t) in self.templates.iter().enumerate() {
            let problem = |what: &str| {
                MataError::InvalidInput(format!(
                    "card template {} in notetype '{}' has a problem: {what}",
                    i + 1,
                    self.name
                ))
            };
            if t.name.is_empty() {
                return Err(MataError::InvalidInput(
                    "card template name cannot be empty".to_string(),
                ));
            }
            let q = template_refs(&t.config.q_format).map_err(|e| problem(&e.to_string()))?;
            let a = template_refs(&t.config.a_format).map_err(|e| problem(&e.to_string()))?;
            if q.keys.is_empty() {
                return Err(problem("the front side uses no field"));
            }
            if let Some(unknown) = q.keys.iter().chain(&a.keys).find(|k| {
                !self.fields.iter().any(|f| f == *k) && !SPECIAL_FIELDS.contains(&k.as_str())
            }) {
                return Err(problem(&format!("field '{unknown}' not found")));
            }
            // Upstream checks only the first card type: later ones on a cloze notetype
            // may render anything.
            if is_cloze && i == 0 && !(q.cloze && a.cloze) {
                return Err(problem(
                    "a cloze card type needs a cloze field such as {{cloze:Text}} on both sides",
                ));
            }
        }
        ensure_template_fronts_unique(&self.name, &self.specs())
    }

    /// Writes the notetype and its templates as edited, stamped as a local change.
    /// Template rows keep their own mtime and usn, as upstream's do.
    fn save(&mut self, conn: &Connection, mod_secs: i64) -> MataResult<()> {
        self.config.reqs = card_requirements(&self.fields, &self.specs());
        conn.execute(
            "UPDATE notetypes SET name = ?1, config = ?2, mtime_secs = ?3, usn = -1 WHERE id = ?4",
            (
                &self.name,
                encode_notetype_config(&self.config),
                mod_secs,
                self.id,
            ),
        )?;
        conn.execute("DELETE FROM templates WHERE ntid = ?1", [self.id])?;
        for (ord, t) in self.templates.iter().enumerate() {
            conn.execute(
                "INSERT INTO templates (ntid, ord, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                (
                    self.id,
                    ord as i64,
                    &t.name,
                    t.mtime_secs,
                    t.usn,
                    encode_template_config(&t.config),
                ),
            )?;
        }
        Ok(())
    }
}

/// Upstream `ensure_notetype_name_unique`: a name another notetype has (ignoring case)
/// gets a random `-xxxxx` suffix.
fn unique_notetype_name(
    conn: &Connection,
    name: &str,
    except_id: Option<i64>,
    rng: &mut dyn Rng,
) -> MataResult<String> {
    let mut candidate = name.to_string();
    loop {
        let taken: Option<i64> = conn
            .query_row(
                "SELECT id FROM notetypes WHERE LOWER(name) = LOWER(?1) AND id IS NOT ?2 LIMIT 1",
                (&candidate, except_id),
                |r| r.get(0),
            )
            .optional()?;
        if taken.is_none() {
            return Ok(candidate);
        }
        // Five hex digits, as upstream's suffix.
        candidate = format!("{name}-{:05x}", rng.next_range_u64(0x10_0000));
    }
}

fn clean_notetype_name(name: &str) -> MataResult<&str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(MataError::InvalidInput(
            "notetype name cannot be empty".to_string(),
        ));
    }
    Ok(trimmed)
}

/// Upstream `generate_cards_for_notetype`: every note that has a card gets the cards
/// its fields now fill and it lacks. Upstream walks existing cards, so a note left
/// without any stays without. Never removes cards.
fn generate_for_notetype(
    conn: &Connection,
    id_gen: &mut dyn IdGenerator,
    clock: &dyn Clock,
    notetype_id: i64,
) -> MataResult<usize> {
    let notes: Vec<(i64, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, flds, tags FROM notes
                 WHERE mid = ?1 AND id IN (SELECT nid FROM cards) ORDER BY id",
        )?;
        let rows = stmt.query_map([notetype_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let mod_secs = clock.now_epoch_secs();
    let mut generated = 0;
    for (note_id, flds, tags) in notes {
        let fields: Vec<String> = flds
            .split(ANKI_FIELD_SEPARATOR)
            .map(str::to_string)
            .collect();
        generated += generate_cards(
            conn,
            id_gen,
            clock,
            &CardGenRequest {
                note_id,
                notetype_id,
                fields: &fields,
                has_tags: !tags.trim().is_empty(),
                target_deck_id: None,
                mod_secs,
            },
        )?
        .len();
    }
    Ok(generated)
}

/// Upstream `set_schema_modified`: peers that synced before must take a full sync.
fn mark_schema_modified(conn: &Connection, now_ms: i64) -> MataResult<()> {
    conn.execute(
        "UPDATE col SET scm = MAX(scm + 1, ?1), mod = ?1 WHERE id = 1",
        [now_ms],
    )?;
    Ok(())
}

impl Collection {
    fn notetype_record(&self, notetype_id: i64) -> MataResult<NotetypeRecord> {
        self.get_notetype(notetype_id)?
            .ok_or_else(|| MataError::NotFound(format!("notetype {notetype_id}")))
    }

    /// The notetype's styling (its CSS), shared by all its card types.
    pub fn notetype_css(&self, notetype_id: i64) -> MataResult<String> {
        Ok(Notetype::load(&self.anki_conn, notetype_id)?.config.css)
    }

    pub fn set_notetype_css(
        &mut self,
        notetype_id: i64,
        css: &str,
        clock: &dyn Clock,
    ) -> MataResult<()> {
        let mut nt = Notetype::load(&self.anki_conn, notetype_id)?;
        if nt.config.css == css {
            return Ok(());
        }
        nt.config.css = css.to_string();
        let tx = self.anki_conn.unchecked_transaction()?;
        nt.save(&tx, clock.now_epoch_secs())?;
        tx.execute(
            "UPDATE col SET mod = ?1 WHERE id = 1",
            [clock.now_epoch_ms()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Renames a notetype; a name another notetype has gets upstream's random suffix.
    pub fn rename_notetype(
        &mut self,
        notetype_id: i64,
        name: &str,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<NotetypeRecord> {
        let name = clean_notetype_name(name)?;
        let mut nt = Notetype::load(&self.anki_conn, notetype_id)?;
        if nt.name != name {
            nt.name = unique_notetype_name(&self.anki_conn, name, Some(notetype_id), rng)?;
            let tx = self.anki_conn.unchecked_transaction()?;
            nt.save(&tx, clock.now_epoch_secs())?;
            tx.execute(
                "UPDATE col SET mod = ?1 WHERE id = 1",
                [clock.now_epoch_ms()],
            )?;
            tx.commit()?;
        }
        self.notetype_record(notetype_id)
    }

    /// Replaces a card type's name and sides. Notes whose fields now fill it get the
    /// card they lacked; cards it no longer fills stay (see [`Self::empty_cards`]).
    pub fn update_card_template(
        &mut self,
        notetype_id: i64,
        ord: u32,
        template: &TemplateSpec,
        clock: &dyn Clock,
    ) -> MataResult<NotetypeRecord> {
        let mut nt = Notetype::load(&self.anki_conn, notetype_id)?;
        let row = nt.templates.get_mut(ord as usize).ok_or_else(|| {
            MataError::NotFound(format!("card template {ord} of notetype {notetype_id}"))
        })?;
        if row.spec() == *template {
            return self.notetype_record(notetype_id);
        }
        row.name = template.name.clone();
        row.config.q_format = template.qfmt.clone();
        row.config.a_format = template.afmt.clone();
        nt.make_template_names_unique();
        nt.check_templates()?;
        let tx = self.anki_conn.unchecked_transaction()?;
        nt.save(&tx, clock.now_epoch_secs())?;
        generate_for_notetype(&tx, &mut self.id_gen, clock, notetype_id)?;
        tx.execute(
            "UPDATE col SET mod = ?1 WHERE id = 1",
            [clock.now_epoch_ms()],
        )?;
        tx.commit()?;
        self.notetype_record(notetype_id)
    }

    /// Adds a card type after the others and gives every note the card it fills. A
    /// schema change: the next sync is a full one.
    pub fn add_card_template(
        &mut self,
        notetype_id: i64,
        template: &TemplateSpec,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<NotetypeRecord> {
        let mut nt = Notetype::load(&self.anki_conn, notetype_id)?;
        if nt.templates.len() + 1 > NOTETYPE_TEMPLATES_MAX {
            return Err(MataError::BoundExceeded {
                name: "notetype_templates",
                limit: NOTETYPE_TEMPLATES_MAX,
            });
        }
        // Template ids only need to be unique within the notetype; a random one cannot
        // collide with the id of a template a removal shifted into this position.
        let id = (rng.next_u64() >> 1) as i64;
        // Upstream `CardTemplate::new`: mtime 0 and usn 0; the notetype row carries the change.
        nt.templates.push(TemplateRow {
            name: template.name.clone(),
            config: TemplateConfig {
                id: Some(id),
                ..template_config_from_spec(template)
            },
            mtime_secs: 0,
            usn: 0,
        });
        nt.make_template_names_unique();
        nt.check_templates()?;
        let tx = self.anki_conn.unchecked_transaction()?;
        nt.save(&tx, clock.now_epoch_secs())?;
        generate_for_notetype(&tx, &mut self.id_gen, clock, notetype_id)?;
        mark_schema_modified(&tx, clock.now_epoch_ms())?;
        tx.commit()?;
        self.clear_undo_checkpoints()?;
        self.notetype_record(notetype_id)
    }

    /// Removes a card type with its cards; later card types move down one ordinal. A
    /// note left without cards stays, as upstream leaves it. A schema change: the next
    /// sync is a full one.
    ///
    /// Cloze cards past the card types keep their ordinals (upstream moves only the
    /// ordinals of card types), and notes then get the cloze cards the move left
    /// missing, as upstream regenerates them.
    pub fn remove_card_template(
        &mut self,
        notetype_id: i64,
        ord: u32,
        clock: &dyn Clock,
    ) -> MataResult<NotetypeRecord> {
        let mut nt = Notetype::load(&self.anki_conn, notetype_id)?;
        let at = ord as usize;
        if at >= nt.templates.len() {
            return Err(MataError::NotFound(format!(
                "card template {ord} of notetype {notetype_id}"
            )));
        }
        if nt.templates.len() == 1 {
            return Err(MataError::InvalidInput(
                "a notetype keeps at least one card type".to_string(),
            ));
        }
        let old_count = nt.templates.len() as i64;
        nt.templates.remove(at);
        nt.check_templates()?;
        let mod_secs = clock.now_epoch_secs();
        let tx = self.anki_conn.unchecked_transaction()?;
        let removed: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM cards WHERE ord = ?1 AND nid IN (SELECT id FROM notes WHERE mid = ?2)
                 ORDER BY id",
            )?;
            let rows = stmt.query_map((at as i64, notetype_id), |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        for &card_id in &removed {
            add_grave(&tx, card_id, GRAVE_CARD)?;
            tx.execute("DELETE FROM cards WHERE id = ?1", [card_id])?;
        }
        tx.execute(
            "UPDATE cards SET ord = ord - 1, mod = ?1, usn = -1
             WHERE ord > ?2 AND ord < ?3 AND nid IN (SELECT id FROM notes WHERE mid = ?4)",
            (mod_secs, at as i64, old_count, notetype_id),
        )?;
        nt.save(&tx, mod_secs)?;
        generate_for_notetype(&tx, &mut self.id_gen, clock, notetype_id)?;
        mark_schema_modified(&tx, clock.now_epoch_ms())?;
        tx.commit()?;
        // Checkpoints hold card rows as they were, ordinals included.
        self.clear_undo_checkpoints()?;
        self.notetype_record(notetype_id)
    }

    /// A copy of a notetype under `name` (upstream `models.copy`): same fields, card
    /// types and styling, no notes. It becomes the current notetype, as upstream's does.
    pub fn clone_notetype(
        &mut self,
        notetype_id: i64,
        name: &str,
        clock: &dyn Clock,
        rng: &mut dyn Rng,
    ) -> MataResult<NotetypeRecord> {
        let name = clean_notetype_name(name)?;
        let source = Notetype::load(&self.anki_conn, notetype_id)?;
        let name = unique_notetype_name(&self.anki_conn, name, None, rng)?;
        let id = self.id_gen.next_id(clock);
        let tx = self.anki_conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO notetypes (id, name, mtime_secs, usn, config) VALUES (?1, ?2, ?3, -1, ?4)",
            (
                id,
                &name,
                clock.now_epoch_secs(),
                encode_notetype_config(&source.config),
            ),
        )?;
        tx.execute(
            "INSERT INTO fields (ntid, ord, name, config)
             SELECT ?1, ord, name, config FROM fields WHERE ntid = ?2",
            (id, notetype_id),
        )?;
        for (ord, t) in source.templates.iter().enumerate() {
            tx.execute(
                "INSERT INTO templates (ntid, ord, name, mtime_secs, usn, config)
                 VALUES (?1, ?2, ?3, 0, 0, ?4)",
                (id, ord as i64, &t.name, encode_template_config(&t.config)),
            )?;
        }
        set_config_json(&tx, "curModel", &id.to_string(), clock)?;
        tx.commit()?;
        self.notetype_record(id)
    }

    /// Removes a notetype with all its notes and cards (upstream `remove_notetype`). The
    /// last notetype stays: upstream would put a stock Basic back in its place. A schema
    /// change: the next sync is a full one.
    pub fn delete_notetype(
        &mut self,
        notetype_id: i64,
        clock: &dyn Clock,
    ) -> MataResult<DeleteNotesReport> {
        Notetype::load(&self.anki_conn, notetype_id)?;
        let count: i64 = self
            .anki_conn
            .query_row("SELECT COUNT(*) FROM notetypes", [], |r| r.get(0))?;
        if count == 1 {
            return Err(MataError::InvalidInput(
                "the collection keeps at least one notetype".to_string(),
            ));
        }
        let tx = self.anki_conn.unchecked_transaction()?;
        let notes: Vec<i64> = {
            let mut stmt = tx.prepare("SELECT id FROM notes WHERE mid = ?1 ORDER BY id")?;
            let rows = stmt.query_map([notetype_id], |r| r.get(0))?;
            rows.collect::<Result<_, _>>()?
        };
        let mut card_ids = Vec::new();
        for &note_id in &notes {
            let mut stmt = tx.prepare("SELECT id FROM cards WHERE nid = ?1 ORDER BY id")?;
            let cards: Vec<i64> = stmt
                .query_map([note_id], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for &card_id in &cards {
                add_grave(&tx, card_id, GRAVE_CARD)?;
            }
            tx.execute("DELETE FROM cards WHERE nid = ?1", [note_id])?;
            add_grave(&tx, note_id, GRAVE_NOTE)?;
            tx.execute("DELETE FROM notes WHERE id = ?1", [note_id])?;
            card_ids.extend(cards);
        }
        tx.execute("DELETE FROM templates WHERE ntid = ?1", [notetype_id])?;
        tx.execute("DELETE FROM fields WHERE ntid = ?1", [notetype_id])?;
        tx.execute("DELETE FROM notetypes WHERE id = ?1", [notetype_id])?;
        tx.execute(
            "DELETE FROM config WHERE KEY = ?1",
            [format!("_nt_{notetype_id}_lastDeck")],
        )?;
        // Upstream makes the first notetype by name current after any removal, not
        // only when the removed one was current.
        let first: i64 = tx.query_row(
            "SELECT id FROM notetypes ORDER BY name ASC, id ASC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        set_config_json(&tx, "curModel", &first.to_string(), clock)?;
        mark_schema_modified(&tx, clock.now_epoch_ms())?;
        tx.commit()?;
        self.clear_undo_checkpoints()?;
        Ok(DeleteNotesReport {
            deleted_notes: notes.len(),
            deleted_cards: card_ids.len(),
        })
    }

    /// Upstream's default mapping for moving notes between two notetypes
    /// (`default_field_map`, `default_template_map`): each new field or card type takes
    /// the old one of the same name, then the unclaimed old ones in order.
    pub fn default_notetype_change(
        &self,
        old_notetype_id: i64,
        new_notetype_id: i64,
    ) -> MataResult<NotetypeChangeMap> {
        let old = Notetype::load(&self.anki_conn, old_notetype_id)?;
        let new = Notetype::load(&self.anki_conn, new_notetype_id)?;
        let templates = (!old.is_cloze() && !new.is_cloze()).then(|| {
            let names = |nt: &Notetype| -> Vec<String> {
                nt.templates.iter().map(|t| t.name.clone()).collect()
            };
            default_map(&names(&old), &names(&new))
        });
        Ok(NotetypeChangeMap {
            fields: default_map(&old.fields, &new.fields),
            templates,
        })
    }

    /// Moves notes to another notetype (upstream `change_notetype_of_notes`): each note
    /// takes its fields from `map.fields`; with `map.templates` cards follow their card
    /// type to its new ordinal and cards of unmapped card types are deleted. When either
    /// notetype is cloze, cards keep their ordinals, and those past a standard
    /// notetype's card types are deleted. The notes then get the cards their new
    /// notetype asks for. A schema change: the next sync is a full one.
    ///
    /// Stricter than upstream, which would write two cards of a note to one ordinal or
    /// move notes of another notetype: every note must be of `old_notetype_id`, and no
    /// two card types may take the same old one.
    pub fn change_notetype(
        &mut self,
        note_ids: &[i64],
        old_notetype_id: i64,
        new_notetype_id: i64,
        map: &NotetypeChangeMap,
        clock: &dyn Clock,
    ) -> MataResult<ChangeNotetypeReport> {
        let old = Notetype::load(&self.anki_conn, old_notetype_id)?;
        let new = Notetype::load(&self.anki_conn, new_notetype_id)?;
        if map.fields.len() != new.fields.len() {
            return Err(MataError::InvalidInput(format!(
                "notetype '{}' has {} fields, the field map {}",
                new.name,
                new.fields.len(),
                map.fields.len()
            )));
        }
        if let Some(bad) = map
            .fields
            .iter()
            .flatten()
            .find(|&&o| o as usize >= old.fields.len())
        {
            return Err(MataError::InvalidInput(format!(
                "notetype '{}' has no field {bad}",
                old.name
            )));
        }
        let cloze = old.is_cloze() || new.is_cloze();
        let moves: Option<Vec<(usize, Option<usize>)>> = match (&map.templates, cloze) {
            (None, true) => None,
            (Some(_), true) => {
                return Err(MataError::InvalidInput(
                    "cloze cards keep their ordinals: a card type map applies only between standard notetypes"
                        .to_string(),
                ));
            }
            (None, false) => {
                return Err(MataError::InvalidInput(
                    "moving between standard notetypes needs a card type map".to_string(),
                ));
            }
            (Some(templates), false) => Some(template_moves(&old, &new, templates)?),
        };
        let notes: BTreeSet<i64> = note_ids.iter().copied().collect();
        let mod_secs = clock.now_epoch_secs();
        let tx = self.anki_conn.unchecked_transaction()?;
        let mut report = ChangeNotetypeReport::default();
        let mut rows = Vec::with_capacity(notes.len());
        for &note_id in &notes {
            let (mid, flds, tags): (i64, String, String) = tx
                .query_row(
                    "SELECT mid, flds, tags FROM notes WHERE id = ?1",
                    [note_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
                .ok_or_else(|| MataError::NotFound(format!("note {note_id}")))?;
            if mid != old_notetype_id {
                return Err(MataError::InvalidInput(format!(
                    "note {note_id} is not of notetype '{}'",
                    old.name
                )));
            }
            rows.push((note_id, flds, tags));
        }
        for (note_id, flds, tags) in rows {
            let cards: Vec<(i64, i64)> = {
                let mut stmt =
                    tx.prepare("SELECT id, ord FROM cards WHERE nid = ?1 ORDER BY id")?;
                let rows = stmt.query_map([note_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                rows.collect::<Result<_, _>>()?
            };
            for (card_id, ord) in cards {
                let target = match &moves {
                    Some(moves) => match moves.iter().find(|(from, _)| *from as i64 == ord) {
                        Some((_, to)) => to.map(|to| to as i64),
                        // Past the old card types: upstream leaves such a card alone.
                        None => Some(ord),
                    },
                    None if !new.is_cloze() && ord >= new.templates.len() as i64 => None,
                    None => Some(ord),
                };
                match target {
                    None => {
                        add_grave(&tx, card_id, GRAVE_CARD)?;
                        tx.execute("DELETE FROM cards WHERE id = ?1", [card_id])?;
                        report.removed_cards += 1;
                    }
                    Some(to) if to != ord => {
                        tx.execute(
                            "UPDATE cards SET ord = ?1, mod = ?2, usn = -1 WHERE id = ?3",
                            (to, mod_secs, card_id),
                        )?;
                    }
                    Some(_) => {}
                }
            }
            let old_fields: Vec<&str> = flds.split(ANKI_FIELD_SEPARATOR).collect();
            let fields: Vec<String> = map
                .fields
                .iter()
                .map(|from| {
                    from.and_then(|o| old_fields.get(o as usize))
                        .map_or_else(String::new, |s| (*s).to_string())
                })
                .collect();
            let keys = derive_note_keys(&tx, new_notetype_id, &fields)?;
            // Upstream writes every note it moves, even one whose fields stay as they were.
            tx.execute(
                "UPDATE notes SET mid = ?1, flds = ?2, sfld = ?3, csum = ?4, mod = ?5, usn = -1
                 WHERE id = ?6",
                (
                    new_notetype_id,
                    fields.join(&ANKI_FIELD_SEPARATOR.to_string()),
                    &keys.sort_field,
                    keys.checksum,
                    mod_secs,
                    note_id,
                ),
            )?;
            report.added_cards += generate_cards(
                &tx,
                &mut self.id_gen,
                clock,
                &CardGenRequest {
                    note_id,
                    notetype_id: new_notetype_id,
                    fields: &fields,
                    has_tags: !parse_anki_tags(&tags).is_empty(),
                    target_deck_id: None,
                    mod_secs,
                },
            )?
            .len();
            report.changed_notes += 1;
        }
        mark_schema_modified(&tx, clock.now_epoch_ms())?;
        tx.commit()?;
        // Checkpoints hold note and card rows as they were, notetype and ordinals included.
        self.clear_undo_checkpoints()?;
        Ok(report)
    }
}

/// Upstream `TemplateMap`: old card types no new one takes lose their cards; the others
/// move to the ordinal of the new card type taking them.
fn template_moves(
    old: &Notetype,
    new: &Notetype,
    templates: &[Option<u32>],
) -> MataResult<Vec<(usize, Option<usize>)>> {
    if templates.len() != new.templates.len() {
        return Err(MataError::InvalidInput(format!(
            "notetype '{}' has {} card types, the card type map {}",
            new.name,
            new.templates.len(),
            templates.len()
        )));
    }
    let mut moves: Vec<(usize, Option<usize>)> =
        (0..old.templates.len()).map(|o| (o, None)).collect();
    for (to, from) in templates.iter().enumerate() {
        let Some(from) = *from else { continue };
        let slot = moves.get_mut(from as usize).ok_or_else(|| {
            MataError::InvalidInput(format!("notetype '{}' has no card type {from}", old.name))
        })?;
        if slot.1.is_some() {
            return Err(MataError::InvalidInput(format!(
                "card type {from} of notetype '{}' is mapped twice",
                old.name
            )));
        }
        slot.1 = Some(to);
    }
    Ok(moves)
}

/// Upstream `default_map`: same name first, then the unclaimed old entries in order.
fn default_map(old: &[String], new: &[String]) -> Vec<Option<u32>> {
    let mut claimed = vec![false; old.len()];
    let mut out: Vec<Option<u32>> = new
        .iter()
        .map(|name| {
            let at = old.iter().position(|o| o == name)?;
            if claimed[at] {
                return None;
            }
            claimed[at] = true;
            Some(at as u32)
        })
        .collect();
    let mut unclaimed = (0..old.len()).filter(|&i| !claimed[i]);
    for slot in out.iter_mut().filter(|s| s.is_none()) {
        *slot = unclaimed.next().map(|i| i as u32);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NewNote;
    use crate::platform::{DeterministicClock, DeterministicRng};

    fn scm(col: &Collection) -> MataResult<i64> {
        Ok(col
            .anki_connection()
            .query_row("SELECT scm FROM col WHERE id = 1", [], |r| r.get(0))?)
    }

    fn spec(name: &str, qfmt: &str, afmt: &str) -> TemplateSpec {
        TemplateSpec {
            name: name.to_string(),
            qfmt: qfmt.to_string(),
            afmt: afmt.to_string(),
        }
    }

    fn cards(col: &Collection, note: i64) -> MataResult<Vec<(i64, i64)>> {
        Ok(col
            .list_cards_for_note(note)?
            .iter()
            .map(|c| (c.id, c.ord))
            .collect())
    }

    /// The upstream probes (`output/p4/probe_tmpl*.py`, Anki 26.9.4).
    #[test]
    fn template_edits_match_upstream_probe() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(5);
        let mut col = Collection::open_in_memory(&clock)?;
        let stock = col.add_stock_notetypes(&clock)?;
        let id = |name: &str| stock.iter().find(|n| n.name == name).map(|n| n.id);
        let basic = id("Basic").ok_or_else(|| MataError::NotFound("Basic".into()))?;
        let cloze = id("Cloze").ok_or_else(|| MataError::NotFound("Cloze".into()))?;
        let add = |col: &mut Collection, fields: &[&str], clock: &mut DeterministicClock| {
            clock.advance_ms(1_000);
            let fields: Vec<String> = fields.iter().map(|f| f.to_string()).collect();
            col.add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: basic,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                clock,
                &mut DeterministicRng::from_seed(1),
            )
            .map(|(n, _)| n.id)
        };
        let a = add(&mut col, &["a", "b"], &mut clock)?;
        let x = add(&mut col, &["x", ""], &mut clock)?;
        let before = scm(&col)?;

        // Editing sides and styling is no schema change.
        clock.advance_ms(1_000);
        col.update_card_template(
            basic,
            0,
            &spec("Card 1", "{{Front}}<hr>{{Back}}", "{{FrontSide}}"),
            &clock,
        )?;
        col.set_notetype_css(basic, ".card{color:red}", &clock)?;
        assert_eq!(col.notetype_css(basic)?, ".card{color:red}");
        assert_eq!(scm(&col)?, before);

        // Rejected as upstream rejects them.
        for (q, a) in [
            ("no fields here", "x"),
            ("", "x"),
            ("{{#Back}}", "x"),
            ("{{Nope}}", "x"),
            ("{{#Nope}}x{{/Nope}}", "x"),
            ("{{Front}}", "{{text:Nope}}"),
        ] {
            assert!(
                col.update_card_template(basic, 0, &spec("Card 1", q, a), &clock)
                    .is_err(),
                "{q} | {a} accepted"
            );
        }
        for (q, a) in [
            ("{{Tags}}", ""),
            ("{{#Front}}x{{/Front}}", "{{FrontSide}}"),
            ("{{ Front }}", "{{CardID}}"),
        ] {
            col.update_card_template(basic, 0, &spec("Card 1", q, a), &clock)?;
        }
        assert!(
            col.update_card_template(
                cloze,
                0,
                &spec("Cloze", "{{cloze:Text}}", "{{Text}}"),
                &clock
            )
            .is_err()
        );
        col.update_card_template(
            cloze,
            0,
            &spec("Cloze", "{{type:cloze:Text}}", "{{cloze:Back Extra}}"),
            &clock,
        )?;
        assert!(
            col.update_card_template(basic, 0, &spec("", "{{Front}}", ""), &clock)
                .is_err()
        );
        col.update_card_template(
            basic,
            0,
            &spec("Card 1", "{{Front}}", "{{FrontSide}}<hr>{{Back}}"),
            &clock,
        )?;

        // Adding a card type is a schema change and gives notes the cards they fill.
        clock.advance_ms(1_000);
        let nt = col.add_card_template(
            basic,
            &spec("card 1", "{{Back}}", "{{Front}}"),
            &clock,
            &mut rng,
        )?;
        assert_eq!(nt.templates[1].name, "card 1+");
        assert!(scm(&col)? > before);
        assert_eq!(cards(&col, a)?.len(), 2);
        assert_eq!(cards(&col, x)?.len(), 1);
        assert!(
            col.add_card_template(basic, &spec("Dup", "{{Front}}", "x"), &clock, &mut rng)
                .is_err()
        );
        // A changed side that x now fills gives it the card.
        col.update_card_template(
            basic,
            1,
            &spec("Card 2", "{{Front}}{{Back}}", "{{Front}}"),
            &clock,
        )?;
        assert_eq!(cards(&col, x)?.len(), 2);

        // Removing one deletes its cards and moves the later ones down.
        let kept: Vec<i64> = [a, x]
            .iter()
            .map(|&n| Ok(cards(&col, n)?.iter().find(|c| c.1 == 1).map(|c| c.0)))
            .collect::<MataResult<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();
        let at_scm = scm(&col)?;
        clock.advance_ms(1_000);
        let nt = col.remove_card_template(basic, 0, &clock)?;
        assert_eq!(nt.templates.len(), 1);
        assert!(scm(&col)? > at_scm);
        assert_eq!(cards(&col, a)?, vec![(kept[0], 0)]);
        assert_eq!(cards(&col, x)?, vec![(kept[1], 0)]);
        assert!(col.remove_card_template(basic, 0, &clock).is_err());

        // Renames take upstream's suffix on a clash; clones copy and become current.
        let renamed = col.rename_notetype(basic, "cloze", &clock, &mut rng)?;
        assert!(renamed.name.starts_with("cloze-") && renamed.name.len() == "cloze-".len() + 5);
        col.rename_notetype(basic, "Basic", &clock, &mut rng)?;
        let copy = col.clone_notetype(basic, "Basic copy", &clock, &mut rng)?;
        assert_eq!(copy.name, "Basic copy");
        assert_eq!(copy.fields, col.notetype_record(basic)?.fields);
        assert_eq!(col.notetype_css(copy.id)?, ".card{color:red}");
        let again = col.clone_notetype(basic, "Basic copy", &clock, &mut rng)?;
        assert_ne!(again.name, "Basic copy");

        // Removing a notetype takes its notes and makes the first by name current.
        clock.advance_ms(1_000);
        let report = col.delete_notetype(basic, &clock)?;
        assert_eq!((report.deleted_notes, report.deleted_cards), (2, 2));
        assert!(col.get_note(a)?.is_none() && col.get_notetype(basic)?.is_none());
        let graves: i64 = col.anki_connection().query_row(
            "SELECT COUNT(*) FROM graves WHERE oid IN (?1, ?2) AND type = 1",
            (a, x),
            |r| r.get(0),
        )?;
        assert_eq!(graves, 2);
        let ids: Vec<i64> = col.list_notetypes()?.iter().map(|n| n.id).collect();
        for id in &ids[1..] {
            col.delete_notetype(*id, &clock)?;
        }
        assert!(col.delete_notetype(ids[0], &clock).is_err());
        Ok(())
    }

    /// Cloze cards past the card types keep their ordinals when one is removed, and the
    /// missing ones come back (`output/p4/probe_tmpl10.py`).
    #[test]
    fn removing_a_cloze_card_type_moves_only_card_type_ordinals() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(3);
        let mut col = Collection::open_in_memory(&clock)?;
        let stock = col.add_stock_notetypes(&clock)?;
        let cloze = stock
            .iter()
            .find(|n| n.name == "Cloze")
            .map(|n| n.id)
            .ok_or_else(|| MataError::NotFound("Cloze".into()))?;
        for i in 1..3 {
            let q = format!("{i}{{{{cloze:Text}}}}");
            col.add_card_template(
                cloze,
                &spec(&format!("T{i}"), &q, "{{cloze:Text}}"),
                &clock,
                &mut rng,
            )?;
        }
        let text = (1..=5)
            .map(|i| format!("{{{{c{i}::w}}}}"))
            .collect::<Vec<_>>()
            .join(" ");
        let fields = [text, String::new()];
        let (note, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: cloze,
                fields: &fields,
                tags: &[],
                allow_duplicate: true,
            },
            &clock,
            &mut rng,
        )?;
        let before = cards(&col, note.id)?;
        col.remove_card_template(cloze, 0, &clock)?;
        let after = cards(&col, note.id)?;
        let ord_of = |id: i64| after.iter().find(|c| c.0 == id).map(|c| c.1);
        let id_at = |ord: i64| before.iter().find(|c| c.1 == ord).map(|c| c.0);
        let moved: Vec<Option<i64>> = (0..5).map(|o| id_at(o).and_then(ord_of)).collect();
        assert_eq!(moved, vec![None, Some(0), Some(1), Some(3), Some(4)]);
        assert_eq!(after.len(), 5, "cloze 3 gets a new card at ordinal 2");
        Ok(())
    }
    /// The upstream probes (`output/p4/probe_cnt*.py`, Anki 26.9.4).
    #[test]
    fn change_notetype_matches_upstream_probe() -> MataResult<()> {
        let mut clock = DeterministicClock::new(1_700_000_000_000);
        let mut col = Collection::open_in_memory(&clock)?;
        let stock = col.add_stock_notetypes(&clock)?;
        let id = |name: &str| {
            stock
                .iter()
                .find(|n| n.name == name)
                .map(|n| n.id)
                .ok_or_else(|| MataError::NotFound(name.into()))
        };
        let basic = id("Basic")?;
        let reversed = id("Basic (and reversed card)")?;
        let cloze = id("Cloze")?;
        let add =
            |col: &mut Collection, mid: i64, fields: &[&str], clock: &mut DeterministicClock| {
                clock.advance_ms(1_000);
                let fields: Vec<String> = fields.iter().map(|f| f.to_string()).collect();
                col.add_note(
                    &NewNote {
                        deck_id: 1,
                        notetype_id: mid,
                        fields: &fields,
                        tags: &[],
                        allow_duplicate: true,
                    },
                    clock,
                    &mut DeterministicRng::from_seed(1),
                )
                .map(|(n, _)| n.id)
            };
        let note = |col: &Collection, nid: i64| -> MataResult<(i64, String, i64)> {
            Ok(col.anki_connection().query_row(
                "SELECT mid, flds, usn FROM notes WHERE id = ?1",
                [nid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        };

        assert_eq!(
            col.default_notetype_change(reversed, basic)?,
            NotetypeChangeMap {
                fields: vec![Some(0), Some(1)],
                templates: Some(vec![Some(0)]),
            }
        );
        assert_eq!(
            col.default_notetype_change(basic, cloze)?,
            NotetypeChangeMap {
                fields: vec![Some(0), Some(1)],
                templates: None,
            }
        );

        // Basic (and reversed) -> Basic with the card types swapped and the fields too:
        // the reverse card becomes card 1, the forward card goes.
        let r = add(&mut col, reversed, &["front", "back"], &mut clock)?;
        let before = cards(&col, r)?;
        let scm_before = scm(&col)?;
        clock.advance_ms(1_000);
        let map = NotetypeChangeMap {
            fields: vec![Some(1), Some(0)],
            templates: Some(vec![Some(1)]),
        };
        let report = col.change_notetype(&[r], reversed, basic, &map, &clock)?;
        assert_eq!(
            report,
            ChangeNotetypeReport {
                changed_notes: 1,
                removed_cards: 1,
                added_cards: 0,
            }
        );
        assert_eq!(note(&col, r)?, (basic, "back\u{1f}front".to_string(), -1));
        assert_eq!(cards(&col, r)?, vec![(before[1].0, 0)]);
        assert!(scm(&col)? > scm_before);
        let graves: i64 = col.anki_connection().query_row(
            "SELECT COUNT(*) FROM graves WHERE oid = ?1 AND type = 0",
            [before[0].0],
            |r| r.get(0),
        )?;
        assert_eq!(graves, 1);

        // Basic -> Cloze keeps card 1 and generates the other cloze ordinals.
        let b = add(
            &mut col,
            basic,
            &["{{c1::x}} {{c3::y}}", "extra"],
            &mut clock,
        )?;
        let kept = cards(&col, b)?[0].0;
        clock.advance_ms(1_000);
        let map = col.default_notetype_change(basic, cloze)?;
        let report = col.change_notetype(&[b], basic, cloze, &map, &clock)?;
        assert_eq!(report.added_cards, 1);
        let after = cards(&col, b)?;
        assert_eq!(after.len(), 2);
        assert_eq!(after[0], (kept, 0));
        assert_eq!(after[1].1, 2);

        // Cloze -> Basic (and reversed) removes ordinals past its card types.
        clock.advance_ms(1_000);
        let map = col.default_notetype_change(cloze, reversed)?;
        let report = col.change_notetype(&[b], cloze, reversed, &map, &clock)?;
        assert_eq!(report.removed_cards, 1);
        assert_eq!(report.added_cards, 1);
        let ords: Vec<i64> = cards(&col, b)?.iter().map(|c| c.1).collect();
        assert_eq!(ords.len(), 2);
        assert!(ords.contains(&0) && ords.contains(&1));

        // Rejections leave the collection untouched.
        let bad = [
            NotetypeChangeMap {
                fields: vec![Some(0)],
                templates: Some(vec![Some(0)]),
            },
            NotetypeChangeMap {
                fields: vec![Some(0), Some(5)],
                templates: Some(vec![Some(0)]),
            },
            NotetypeChangeMap {
                fields: vec![Some(0), Some(1)],
                templates: None,
            },
        ];
        for map in &bad {
            assert!(
                col.change_notetype(&[b], reversed, basic, map, &clock)
                    .is_err()
            );
        }
        let twice = NotetypeChangeMap {
            fields: vec![Some(0), Some(1)],
            templates: Some(vec![Some(0), Some(0)]),
        };
        assert!(
            col.change_notetype(&[b], reversed, reversed, &twice, &clock)
                .is_err()
        );
        // A note of another notetype, and a missing note.
        let good = col.default_notetype_change(reversed, basic)?;
        assert!(
            col.change_notetype(&[r], reversed, basic, &good, &clock)
                .is_err()
        );
        assert!(
            col.change_notetype(&[1], reversed, basic, &good, &clock)
                .is_err()
        );
        assert_eq!(note(&col, b)?.0, reversed);
        Ok(())
    }
}
