//! Stored vocab models (`mata_core::vocab`) under random edits, deletions, bounded refresh
//! batches and full-sync replacement of the Anki DB.
//!
//! Invariant: whatever `vocab_model` returns equals a fresh parse of the note's current
//! fields, after every step; and a refresh run to completion stores exactly the live
//! vocab notes. Reads never change Anki's bytes.

use mata_core::collection::TemplateSpec;
use mata_core::vocab::{VocabNotetype, parse_note};
use mata_core::{
    Collection, DeterministicClock, DeterministicRng, NewNote, Rng, VocabModelRecord,
    export_sqlite_bytes, replace_from_sqlite_bytes,
};

const WORDS: &[&str] = &["犬", "猫", "読書", "正面", "人数", "展開"];
const GLOSSES: &[&str] = &[
    "dog",
    "cat",
    "reading",
    "front",
    "number of people",
    "development",
];

fn fields() -> Vec<String> {
    [
        "Expression",
        "ExpressionReading",
        "MainDefinition",
        "Sentence",
        "IsClickCard",
        "FreqSort",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

/// Random but well-formed Lapis field values.
fn values(rng: &mut DeterministicRng) -> Vec<String> {
    let pick = |rng: &mut DeterministicRng, list: &[&str]| {
        list[rng.next_range_u64(list.len() as u64) as usize].to_string()
    };
    let word = pick(rng, WORDS);
    let senses = 1 + rng.next_range_u64(3);
    let glosses: String = (0..senses)
        .map(|_| format!(r#"<li data-sc-sense-number="1"><ul data-sc-content="glossary"><li>{}</li></ul></li>"#, pick(rng, GLOSSES)))
        .collect();
    vec![
        word.clone(),
        if rng.next_range_u64(2) == 0 {
            String::new()
        } else {
            "よみ".into()
        },
        format!(
            r#"<ol><li data-dictionary="Jitendex"><ul lang="ja"><li><span data-sc-code="n">noun</span><ol>{glosses}</ol></li></ul></li></ol>"#
        ),
        format!("これは<b>{word}</b>です。"),
        if rng.next_range_u64(3) == 0 {
            "x".into()
        } else {
            String::new()
        },
        rng.next_range_u64(50_000).to_string(),
    ]
}

/// Every live note's served model equals a fresh parse of its current fields.
fn check_consistent(
    col: &Collection,
    kind: VocabNotetype,
    notes: &[i64],
    step: &str,
) -> Result<(), String> {
    let names = fields();
    for &id in notes {
        let note = col
            .get_note(id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("{step}: note {id} missing"))?;
        let served = col.vocab_model(id).map_err(|e| e.to_string())?;
        let fresh = parse_note(kind, &names, &note.fields);
        if served.as_ref() != Some(&fresh) {
            return Err(format!(
                "{step}: note {id} served a model that does not match its fields"
            ));
        }
    }
    Ok(())
}

pub fn run_vocab_models(seed: u64) -> Result<(), String> {
    let mut clock = DeterministicClock::new(1_700_000_000_000);
    let mut rng = DeterministicRng::from_seed(seed ^ 0x70CA_B000_0000_0001);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let templates = [TemplateSpec {
        name: "Card".into(),
        qfmt: "{{Expression}}".into(),
        afmt: "{{MainDefinition}}".into(),
    }];
    let notetype = col
        .create_notetype("Lapis", &fields(), &templates, &clock)
        .map_err(|e| e.to_string())?;
    let kind =
        VocabNotetype::recognise(&notetype.name, &notetype.fields).ok_or("Lapis not recognised")?;

    let mut notes: Vec<i64> = Vec::new();
    let mut snapshot: Option<(Vec<u8>, Vec<i64>)> = None;
    for step in 0..40 {
        clock.advance_ms(1_000);
        let label = format!("seed {seed} step {step}");
        match rng.next_range_u64(6) {
            0 | 1 => {
                let values = values(&mut rng);
                let input = NewNote {
                    deck_id: 1,
                    notetype_id: notetype.id,
                    fields: &values,
                    tags: &[],
                    allow_duplicate: true,
                };
                let (note, _) = col
                    .add_note(&input, &clock, &mut rng)
                    .map_err(|e| e.to_string())?;
                notes.push(note.id);
            }
            2 if !notes.is_empty() => {
                let id = notes[rng.next_range_u64(notes.len() as u64) as usize];
                col.update_note_fields(id, &values(&mut rng), &clock)
                    .map_err(|e| e.to_string())?;
            }
            3 if !notes.is_empty() => {
                let id = notes.remove(rng.next_range_u64(notes.len() as u64) as usize);
                col.delete_notes(&[id], &clock).map_err(|e| e.to_string())?;
            }
            4 => {
                col.refresh_vocab_models(rng.next_range_u64(4) as usize)
                    .map_err(|e| e.to_string())?;
            }
            5 => match snapshot.take() {
                // A full-sync download replaces the Anki DB under the sidecar.
                Some((bytes, ids)) => {
                    replace_from_sqlite_bytes(&mut col, &bytes).map_err(|e| e.to_string())?;
                    notes = ids;
                }
                None => {
                    snapshot = Some((
                        export_sqlite_bytes(&col).map_err(|e| e.to_string())?,
                        notes.clone(),
                    ))
                }
            },
            _ => {}
        }
        let before = export_sqlite_bytes(&col).map_err(|e| e.to_string())?;
        check_consistent(&col, kind, &notes, &label)?;
        if export_sqlite_bytes(&col).map_err(|e| e.to_string())? != before {
            return Err(format!("{label}: reading vocab models changed the Anki DB"));
        }
    }

    while col
        .refresh_vocab_models(3)
        .map_err(|e| e.to_string())?
        .remaining
    {}
    let mut live = notes.clone();
    live.sort_unstable();
    let stored = col
        .sidecar()
        .vocab_model_note_ids()
        .map_err(|e| e.to_string())?;
    if stored != live {
        return Err(format!(
            "seed {seed}: refresh stored {stored:?}, live vocab notes are {live:?}"
        ));
    }
    Ok(())
}

/// A stored model that claims to be current but is not what the fields parse to must be
/// caught by the consistency check.
pub fn canary_vocab_forged_model_detected() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut rng = DeterministicRng::from_seed(11);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let templates = [TemplateSpec {
        name: "Card".into(),
        qfmt: "{{Expression}}".into(),
        afmt: "{{MainDefinition}}".into(),
    }];
    let notetype = col
        .create_notetype("Lapis", &fields(), &templates, &clock)
        .map_err(|e| e.to_string())?;
    let kind =
        VocabNotetype::recognise(&notetype.name, &notetype.fields).ok_or("Lapis not recognised")?;
    let values = values(&mut rng);
    let input = NewNote {
        deck_id: 1,
        notetype_id: notetype.id,
        fields: &values,
        tags: &[],
        allow_duplicate: true,
    };
    let (note, _) = col
        .add_note(&input, &clock, &mut rng)
        .map_err(|e| e.to_string())?;
    col.vocab_model(note.id).map_err(|e| e.to_string())?;
    let stored = col
        .sidecar()
        .get_vocab_model(note.id)
        .map_err(|e| e.to_string())?
        .ok_or("model was not stored")?;
    let forged = stored.model_json.replacen(&values[0], "偽", 1);
    col.sidecar()
        .put_vocab_model(&VocabModelRecord {
            model_json: forged,
            ..stored
        })
        .map_err(|e| e.to_string())?;
    match check_consistent(&col, kind, &[note.id], "canary") {
        Err(_) => Ok(()),
        Ok(()) => {
            Err("canary_vocab_forged_model_detected: a forged stored model went unnoticed".into())
        }
    }
}
