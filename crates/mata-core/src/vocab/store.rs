//! Parsed models kept in the sidecar so apps read them instead of reparsing.
//!
//! A stored model is a cache of [`parse_note`]: it is served only while its parser version
//! and the hash of everything parsing reads (notetype name, field names, field values)
//! match the note as it is now, so an edit, sync or rename can never show a stale model.

use std::collections::BTreeSet;

use crate::collection::{Collection, NotetypeRecord};
use crate::error::{MataError, MataResult};
use crate::sidecar::VocabModelRecord;

use super::{PARSER_VERSION, VocabNote, VocabNotetype, parse_note};

/// `ANKI_FIELD_SEPARATOR` cannot occur inside a field, so joining with it is unambiguous.
const FIELD_SEPARATOR: &str = "\x1f";
const SECTION_SEPARATOR: &str = "\x1e";

/// Hash of every input `parse_note` reads for this note.
pub fn fields_hash(notetype: &NotetypeRecord, values: &[String]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(notetype.name.as_bytes());
    hasher.update(SECTION_SEPARATOR.as_bytes());
    hasher.update(notetype.fields.join(FIELD_SEPARATOR).as_bytes());
    hasher.update(SECTION_SEPARATOR.as_bytes());
    hasher.update(values.join(FIELD_SEPARATOR).as_bytes());
    *hasher.finalize().as_bytes()
}

/// What [`Collection::refresh_vocab_models`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VocabRefresh {
    /// Notes parsed and stored because their model was missing or stale.
    pub parsed: usize,
    /// Stored models dropped because their note is gone or no longer a vocab note.
    pub pruned: usize,
    /// Whether notes were left for another call because `max_parsed` was reached.
    pub remaining: bool,
}

impl Collection {
    /// The parsed model of `note_id` as JSON, or None when its notetype is not a
    /// recognised vocab notetype. Reads the stored model when current, else parses and
    /// stores it.
    pub fn vocab_model_json(&self, note_id: i64) -> MataResult<Option<String>> {
        let note = self
            .get_note(note_id)?
            .ok_or_else(|| MataError::NotFound(format!("note {note_id}")))?;
        let notetype = self
            .get_notetype(note.notetype_id)?
            .ok_or_else(|| MataError::NotFound(format!("notetype {}", note.notetype_id)))?;
        let Some(kind) = VocabNotetype::recognise(&notetype.name, &notetype.fields) else {
            return Ok(None);
        };
        let hash = fields_hash(&notetype, &note.fields);
        if let Some(stored) = self.sidecar().get_vocab_model(note_id)?
            && is_current(&stored, notetype.id, &hash)
        {
            return Ok(Some(stored.model_json));
        }
        store(
            self,
            note_id,
            notetype.id,
            hash,
            &parse_note(kind, &notetype.fields, &note.fields),
        )
        .map(Some)
    }

    /// [`Self::vocab_model_json`], decoded.
    pub fn vocab_model(&self, note_id: i64) -> MataResult<Option<VocabNote>> {
        let Some(json) = self.vocab_model_json(note_id)? else {
            return Ok(None);
        };
        serde_json::from_str(&json).map(Some).map_err(|e| {
            MataError::InvalidInput(format!("stored vocab model of note {note_id}: {e}"))
        })
    }

    /// Brings stored models up to date: parses notes of recognised notetypes whose model
    /// is missing or stale, at most `max_parsed` per call so the caller bounds how long
    /// the collection worker is held, and drops models of notes that are gone.
    pub fn refresh_vocab_models(&self, max_parsed: usize) -> MataResult<VocabRefresh> {
        let mut report = VocabRefresh::default();
        let mut live = BTreeSet::new();
        for notetype in self.list_notetypes()? {
            let Some(kind) = VocabNotetype::recognise(&notetype.name, &notetype.fields) else {
                continue;
            };
            let mut stmt = self
                .anki_connection()
                .prepare("SELECT id FROM notes WHERE mid = ?1 ORDER BY id")?;
            let ids = stmt
                .query_map([notetype.id], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            for note_id in ids {
                live.insert(note_id);
                if report.remaining {
                    continue;
                }
                let Some(note) = self.get_note(note_id)? else {
                    continue;
                };
                let hash = fields_hash(&notetype, &note.fields);
                let current = self
                    .sidecar()
                    .get_vocab_model(note_id)?
                    .is_some_and(|stored| is_current(&stored, notetype.id, &hash));
                if current {
                    continue;
                }
                if report.parsed == max_parsed {
                    report.remaining = true;
                    continue;
                }
                store(
                    self,
                    note_id,
                    notetype.id,
                    hash,
                    &parse_note(kind, &notetype.fields, &note.fields),
                )?;
                report.parsed += 1;
            }
        }
        for note_id in self.sidecar().vocab_model_note_ids()? {
            if !live.contains(&note_id) && self.sidecar().delete_vocab_model(note_id)? {
                report.pruned += 1;
            }
        }
        Ok(report)
    }
}

fn is_current(stored: &VocabModelRecord, notetype_id: i64, hash: &[u8; 32]) -> bool {
    stored.parser_version == PARSER_VERSION
        && stored.notetype_id == notetype_id
        && stored.fields_hash == *hash
}

fn store(
    col: &Collection,
    note_id: i64,
    notetype_id: i64,
    fields_hash: [u8; 32],
    model: &VocabNote,
) -> MataResult<String> {
    let model_json = serde_json::to_string(model)
        .map_err(|e| MataError::InvalidInput(format!("vocab model of note {note_id}: {e}")))?;
    col.sidecar().put_vocab_model(&VocabModelRecord {
        note_id,
        notetype_id,
        parser_version: PARSER_VERSION,
        fields_hash,
        model_json: model_json.clone(),
    })?;
    Ok(model_json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collection::{NewNote, TemplateSpec};
    use crate::platform::{DeterministicClock, DeterministicRng};

    fn lapis(col: &mut Collection, clock: &DeterministicClock) -> MataResult<NotetypeRecord> {
        let fields: Vec<String> = ["Expression", "MainDefinition", "Sentence"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let templates = [TemplateSpec {
            name: "Card".into(),
            qfmt: "{{Expression}}".into(),
            afmt: "{{MainDefinition}}".into(),
        }];
        col.create_notetype("Lapis", &fields, &templates, clock)
    }

    fn add(
        col: &mut Collection,
        nt: &NotetypeRecord,
        word: &str,
        clock: &DeterministicClock,
        rng: &mut DeterministicRng,
    ) -> MataResult<i64> {
        let fields = vec![
            word.to_string(),
            format!(
                r#"<li data-dictionary="J"><ul data-sc-content="glossary"><li>{word}-gloss</li></ul></li>"#
            ),
            String::new(),
        ];
        let (note, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &fields,
                tags: &[],
                allow_duplicate: false,
            },
            clock,
            rng,
        )?;
        Ok(note.id)
    }

    fn gloss(model: &VocabNote) -> String {
        model.definitions.entries[0].groups[0].senses[0].glosses[0].clone()
    }

    #[test]
    fn models_follow_edits_and_deletions() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(7);
        let mut col = Collection::open_in_memory(&clock)?;
        let nt = lapis(&mut col, &clock)?;
        let a = add(&mut col, &nt, "犬", &clock, &mut rng)?;
        let b = add(&mut col, &nt, "猫", &clock, &mut rng)?;

        let report = col.refresh_vocab_models(1)?;
        assert_eq!(
            report,
            VocabRefresh {
                parsed: 1,
                pruned: 0,
                remaining: true
            }
        );
        assert_eq!(
            col.refresh_vocab_models(10)?,
            VocabRefresh {
                parsed: 1,
                pruned: 0,
                remaining: false
            }
        );
        assert_eq!(col.refresh_vocab_models(10)?, VocabRefresh::default());
        let Some(model) = col.vocab_model(a)? else {
            panic!("Lapis note has a model")
        };
        assert_eq!(gloss(&model), "犬-gloss");

        // An edit makes the stored model stale; reading reparses it.
        let edited = vec![
            "犬".to_string(),
            r#"<li data-dictionary="J"><ul data-sc-content="glossary"><li>dog</li></ul></li>"#
                .to_string(),
            String::new(),
        ];
        col.update_note_fields(a, &edited, &clock)?;
        let Some(model) = col.vocab_model(a)? else {
            panic!("still a vocab note")
        };
        assert_eq!(gloss(&model), "dog");

        col.delete_notes(&[b], &clock)?;
        assert_eq!(
            col.refresh_vocab_models(10)?,
            VocabRefresh {
                parsed: 0,
                pruned: 1,
                remaining: false
            }
        );
        assert_eq!(col.sidecar().vocab_model_note_ids()?, vec![a]);
        Ok(())
    }

    /// A stored model whose hash or version does not match is never served.
    #[test]
    fn stale_rows_are_reparsed() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(8);
        let mut col = Collection::open_in_memory(&clock)?;
        let nt = lapis(&mut col, &clock)?;
        let a = add(&mut col, &nt, "犬", &clock, &mut rng)?;
        let Some(real) = col.vocab_model_json(a)? else {
            panic!("model")
        };
        let mut forged = col
            .sidecar()
            .get_vocab_model(a)?
            .ok_or_else(|| MataError::NotFound("row".into()))?;
        forged.model_json = real.replace("犬-gloss", "forged");
        for (version, hash) in [
            (PARSER_VERSION + 1, forged.fields_hash),
            (PARSER_VERSION, [0; 32]),
        ] {
            col.sidecar().put_vocab_model(&VocabModelRecord {
                parser_version: version,
                fields_hash: hash,
                ..forged.clone()
            })?;
            assert_eq!(col.vocab_model_json(a)?.as_deref(), Some(real.as_str()));
        }
        Ok(())
    }

    #[test]
    fn other_notetypes_have_no_model() -> MataResult<()> {
        let clock = DeterministicClock::new(1_700_000_000_000);
        let mut rng = DeterministicRng::from_seed(9);
        let mut col = Collection::open_in_memory(&clock)?;
        let fields: Vec<String> = vec!["Front".into(), "Back".into()];
        let templates = [TemplateSpec {
            name: "Card".into(),
            qfmt: "{{Front}}".into(),
            afmt: "{{Back}}".into(),
        }];
        let nt = col.create_notetype("Vocab", &fields, &templates, &clock)?;
        let (note, _) = col.add_note(
            &NewNote {
                deck_id: 1,
                notetype_id: nt.id,
                fields: &["a".to_string(), "b".to_string()],
                tags: &[],
                allow_duplicate: false,
            },
            &clock,
            &mut rng,
        )?;
        assert_eq!(col.vocab_model(note.id)?, None);
        assert_eq!(col.refresh_vocab_models(10)?, VocabRefresh::default());
        Ok(())
    }
}
