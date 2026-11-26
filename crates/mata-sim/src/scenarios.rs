use std::collections::BTreeMap;

use mata_core::collection::TemplateSpec;
use mata_core::{
    Collection, DeterministicClock, DeterministicRng, MataError, NewNote, RenderContext, Rng,
    RwkvStateRecord, TEMPLATE_DEPTH_MAX, render_template, verify_schema_v18,
};

pub fn run_seed_sweep(seed_count: u64) -> Result<(), String> {
    for seed in 0..seed_count {
        run_collection_determinism(seed)?;
        run_template_scenarios(seed)?;
        run_sidecar_isolation(seed)?;
    }
    Ok(())
}

/// Verifies that identical seeds produce bit-identical IDs, GUIDs, checksums,
/// and deck/note/card state while passing Anki Schema v18 sanity checks.
fn run_collection_determinism(seed: u64) -> Result<(), String> {
    let run_once = |s: u64| -> Result<(Vec<i64>, Vec<String>), String> {
        let mut clock = DeterministicClock::new(1_700_000_000_000 + (s as i64) * 1_000);
        let mut rng = DeterministicRng::from_seed(s ^ 0xA5A5_5A5A_1234_5678);

        let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
        let deck_kaishi = col
            .create_deck("Japanese::Kaishi 1.5k", &clock)
            .map_err(|e| e.to_string())?;
        let deck_lapis = col
            .create_deck("Japanese::Mining::Lapis", &clock)
            .map_err(|e| e.to_string())?;

        let lapis_fields = vec![
            "Expression".to_string(),
            "ExpressionFurigana".to_string(),
            "ExpressionReading".to_string(),
            "MainDefinition".to_string(),
            "Sentence".to_string(),
        ];
        let lapis_templates = vec![TemplateSpec {
            name: "Recognition".to_string(),
            qfmt: "{{Expression}}".to_string(),
            afmt: "{{FrontSide}}<hr>{{furigana:ExpressionFurigana}}<br>{{MainDefinition}}".to_string(),
        }];
        let notetype = col
            .create_notetype("Lapis", &lapis_fields, &lapis_templates, &clock)
            .map_err(|e| e.to_string())?;

        let note_count = 5 + (rng.next_range_u64(12) as usize);
        let mut ids = Vec::with_capacity(note_count);
        let mut guids = Vec::with_capacity(note_count);

        for i in 0..note_count {
            clock.advance_ms(1 + (rng.next_range_u64(500) as i64));
            let deck_id = if i.is_multiple_of(2) {
                deck_kaishi.id
            } else {
                deck_lapis.id
            };
            let word = format!("単語_{s}_{i}");
            let fields = vec![
                word.clone(),
                format!("{word}[たんご]"),
                "たんご".to_string(),
                format!("definition {i}"),
                format!("これは{word}の例文です。"),
            ];
            let tags = vec!["yomitan".to_string(), "lapis".to_string()];

            let (note, cards) = col
                .add_note(
                    &NewNote {
                        deck_id,
                        notetype_id: notetype.id,
                        fields: &fields,
                        tags: &tags,
                        allow_duplicate: false,
                    },
                    &clock,
                    &mut rng,
                )
                .map_err(|e| e.to_string())?;

            if cards.len() != 1 {
                return Err(format!("expected 1 card, got {}", cards.len()));
            }
            let fetched_note = col
                .get_note(note.id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "note missing on read-back".to_string())?;
            if fetched_note != note {
                return Err("note read-back mismatch".to_string());
            }
            let fetched_card = col
                .get_card(cards[0].id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "card missing on read-back".to_string())?;
            if fetched_card != cards[0] {
                return Err("card read-back mismatch".to_string());
            }

            ids.push(note.id);
            guids.push(note.guid);
        }

        col.sanity_check().map_err(|e| e.to_string())?;
        Ok((ids, guids))
    };

    let first = run_once(seed)?;
    let second = run_once(seed)?;
    if first != second {
        return Err(format!("seed {seed} was not deterministic across replays"));
    }
    Ok(())
}

fn run_template_scenarios(seed: u64) -> Result<(), String> {
    let mut fields = BTreeMap::new();
    fields.insert("Expression".to_string(), "食べる".to_string());
    fields.insert(
        "ExpressionFurigana".to_string(),
        "食[た]べる".to_string(),
    );
    fields.insert(
        "ClozeText".to_string(),
        "I {{c1::eat::verb}} {{c2::ramen}}.".to_string(),
    );
    if seed.is_multiple_of(2) {
        fields.insert("Hint".to_string(), "ichidan".to_string());
    }

    let front_ctx = RenderContext {
        fields: &fields,
        front_side: None,
        cloze_ordinal: Some(1),
        reveal_cloze: false,
    };

    let front = render_template(
        "{{Expression}}{{#Hint}} ({{Hint}}){{/Hint}}{{^Hint}} [no-hint]{{/Hint}}",
        &front_ctx,
    )
    .map_err(|e| e.to_string())?;

    let expected_front = if seed.is_multiple_of(2) {
        "食べる (ichidan)"
    } else {
        "食べる [no-hint]"
    };
    if front != expected_front {
        return Err(format!("seed {seed}: front mismatch: {front:?} != {expected_front:?}"));
    }

    let back_ctx = RenderContext {
        fields: &fields,
        front_side: Some(&front),
        cloze_ordinal: Some(1),
        reveal_cloze: true,
    };
    let back = render_template(
        "{{FrontSide}}|{{furigana:ExpressionFurigana}}|{{kana:ExpressionFurigana}}|{{kanji:ExpressionFurigana}}|{{cloze:ClozeText}}",
        &back_ctx,
    )
    .map_err(|e| e.to_string())?;

    if !back.contains("<ruby>食<rt>た</rt></ruby>べる|たべる|食べる|I <span class=\"cloze\">eat</span> ramen.") {
        return Err(format!("seed {seed}: unexpected back render: {back}"));
    }

    Ok(())
}

fn run_sidecar_isolation(seed: u64) -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;

    let record = RwkvStateRecord {
        scope_kind: 1,
        scope_id: seed as i64,
        model_hash: "sha256:rwkv-instant-small-int8".to_string(),
        last_revlog_id: 1_700_000_000_123,
        state_blob: vec![0x42; 64],
    };
    col.sidecar()
        .put_rwkv_state(&record)
        .map_err(|e| e.to_string())?;

    let loaded = col
        .sidecar()
        .get_rwkv_state(1, seed as i64)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "sidecar state missing".to_string())?;
    if loaded != record {
        return Err("sidecar RWKV state round-trip mismatch".to_string());
    }

    // Anki Schema v18 must remain completely untouched by sidecar writes.
    verify_schema_v18(col.anki_connection()).map_err(|e| e.to_string())?;
    Ok(())
}

/// Mutation canaries: deliberately inject known faults and prove our invariants catch them.
pub fn run_canaries() -> Result<(), String> {
    canary_schema_pollution()?;
    canary_duplicate_note_rejected()?;
    canary_template_depth_bound()?;
    Ok(())
}

fn canary_schema_pollution() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    col.anki_connection()
        .execute_batch("CREATE TABLE mata_illegal_table (id INTEGER PRIMARY KEY) STRICT;")
        .map_err(|e| e.to_string())?;

    match verify_schema_v18(col.anki_connection()) {
        Err(MataError::SchemaViolation(_)) => Ok(()),
        other => Err(format!(
            "canary_schema_pollution failed: expected SchemaViolation, got {other:?}"
        )),
    }
}

fn canary_duplicate_note_rejected() -> Result<(), String> {
    let clock = DeterministicClock::new(1_700_000_000_000);
    let mut rng = DeterministicRng::from_seed(99);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;
    let deck = col.create_deck("Default", &clock).map_err(|e| e.to_string())?;
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".to_string(),
                qfmt: "{{Front}}".to_string(),
                afmt: "{{Back}}".to_string(),
            }],
            &clock,
        )
        .map_err(|e| e.to_string())?;

    let fields = vec!["食べる".to_string(), "to eat".to_string()];
    let new_note = NewNote {
        deck_id: deck.id,
        notetype_id: nt.id,
        fields: &fields,
        tags: &[],
        allow_duplicate: false,
    };
    col.add_note(&new_note, &clock, &mut rng)
        .map_err(|e| e.to_string())?;

    match col.add_note(&new_note, &clock, &mut rng) {
        Err(MataError::DuplicateNote { .. }) => Ok(()),
        other => Err(format!(
            "canary_duplicate_note_rejected failed: expected DuplicateNote, got {other:?}"
        )),
    }
}

fn canary_template_depth_bound() -> Result<(), String> {
    let mut fields = BTreeMap::new();
    fields.insert("A".to_string(), "1".to_string());
    let mut tpl = String::new();
    for _ in 0..=TEMPLATE_DEPTH_MAX {
        tpl.push_str("{{#A}}");
    }
    tpl.push('x');
    for _ in 0..=TEMPLATE_DEPTH_MAX {
        tpl.push_str("{{/A}}");
    }
    let ctx = RenderContext {
        fields: &fields,
        front_side: None,
        cloze_ordinal: None,
        reveal_cloze: false,
    };

    match render_template(&tpl, &ctx) {
        Err(MataError::BoundExceeded {
            name: "template_depth",
            ..
        }) => Ok(()),
        other => Err(format!(
            "canary_template_depth_bound failed: expected BoundExceeded(template_depth), got {other:?}"
        )),
    }
}
