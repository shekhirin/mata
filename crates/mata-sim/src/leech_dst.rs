use mata_core::schema_proto::{
    DeckConfigProto, LEECH_ACTION_SUSPEND, LEECH_ACTION_TAG_ONLY, encode_deck_config,
};
use mata_core::{
    Clock, Collection, DeterministicClock, DeterministicRng, LeechAction, NewNote, ReviewCommit,
    ReviewKind, RevlogInterval, Rng, is_leech_lapse, verify_schema_v18,
};

#[derive(Clone, Copy)]
enum Fault {
    None,
    /// Simulates forgetting to suspend a card when a leech triggers `Suspend`.
    DropSuspend,
}

pub fn run_leech_reviews(seed: u64) -> Result<(), String> {
    simulate(seed, Fault::None)
}

pub fn canary_leech_suspend_dropped_detected() -> Result<(), String> {
    match simulate(42, Fault::DropSuspend) {
        Ok(()) => Err("canary failed: simulator did not catch dropped leech suspension".into()),
        Err(_) => Ok(()),
    }
}

#[derive(Clone)]
struct UndoExpectation {
    card_id: i64,
    note_id: i64,
    prev_queue: i64,
    prev_lapses: i64,
    prev_tags: Vec<String>,
}

fn simulate(seed: u64, fault: Fault) -> Result<(), String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0x4C45_4543_485F_5349);
    let clock = DeterministicClock::new(1_700_000_000_000 + (seed as i64 % 10_000) * 1_000);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| format!("open: {e}"))?;

    let nt = col
        .add_stock_notetypes(&clock)
        .map_err(|e| format!("stock notetypes: {e}"))?
        .into_iter()
        .find(|n| n.name == "Basic")
        .ok_or("missing Basic stock notetype")?;

    let thresholds = [0u32, 1, 2, 3, 4, 5, 8];
    let threshold = match fault {
        Fault::None => thresholds[(rng.next_u64() as usize) % thresholds.len()],
        Fault::DropSuspend => 3,
    };
    let action_proto = match fault {
        Fault::None => {
            if rng.next_u64().is_multiple_of(2) {
                LEECH_ACTION_SUSPEND
            } else {
                LEECH_ACTION_TAG_ONLY
            }
        }
        Fault::DropSuspend => LEECH_ACTION_SUSPEND,
    };
    let expected_action = LeechAction::from_proto(action_proto).map_err(|e| e.to_string())?;

    let mut cfg = DeckConfigProto::default_preset();
    cfg.leech_threshold = threshold;
    cfg.leech_action = action_proto;
    col.anki_connection()
        .execute(
            "UPDATE deck_config SET config = ?1 WHERE id = 1",
            [encode_deck_config(&cfg)],
        )
        .map_err(|e| format!("update deck_config: {e}"))?;

    let mut cards: Vec<(i64, i64)> = Vec::new();
    for i in 0..4 {
        let initial_tags: Vec<String> = match i {
            0 => vec![],
            1 => vec!["vocab".into()],
            2 => vec!["leech".into(), "n5".into()],
            _ => vec!["Leech".into()],
        };
        let fields = vec![format!("Q{i}-{seed}"), format!("A{i}")];
        let (note, created) = col
            .add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &initial_tags,
                    allow_duplicate: false,
                },
                &clock,
                &mut rng,
            )
            .map_err(|e| format!("add_note: {e}"))?;
        let card_id = created[0].id;
        col.anki_connection()
            .execute(
                "UPDATE cards SET type = 2, queue = 2, ivl = 5, reps = 3, lapses = 0 WHERE id = ?1",
                [card_id],
            )
            .map_err(|e| format!("seed card: {e}"))?;
        cards.push((card_id, note.id));
    }

    let mut undo_stack: Vec<UndoExpectation> = Vec::new();
    let mut now_ms = clock.now_epoch_ms();

    for step in 0..40 {
        now_ms += 5_000;
        // 25% chance to undo when we have checkpoints.
        if !undo_stack.is_empty() && rng.next_u64().is_multiple_of(4) {
            let Some(expected) = undo_stack.pop() else {
                continue;
            };
            col.undo_last_review()
                .map_err(|e| format!("step {step}: undo failed: {e}"))?;
            let card = col
                .get_card(expected.card_id)
                .map_err(|e| e.to_string())?
                .ok_or("missing card after undo")?;
            let note = col
                .get_note(expected.note_id)
                .map_err(|e| e.to_string())?
                .ok_or("missing note after undo")?;
            if card.queue != expected.prev_queue || card.lapses != expected.prev_lapses {
                return Err(format!(
                    "step {step}: undo restored queue={} lapses={}, expected queue={} lapses={}",
                    card.queue, card.lapses, expected.prev_queue, expected.prev_lapses
                ));
            }
            if note.tags != expected.prev_tags {
                return Err(format!(
                    "step {step}: undo restored tags {:?}, expected {:?}",
                    note.tags, expected.prev_tags
                ));
            }
            continue;
        }

        let (card_id, note_id) = cards[(rng.next_u64() as usize) % cards.len()];
        let mut card = col
            .get_card(card_id)
            .map_err(|e| e.to_string())?
            .ok_or("missing card")?;
        // Unsuspend before reviewing so repeat leech thresholds (threshold + half) get exercised.
        if card.queue == -1 {
            col.anki_connection()
                .execute(
                    "UPDATE cards SET queue = 2, type = 2 WHERE id = ?1",
                    [card_id],
                )
                .map_err(|e| e.to_string())?;
            card = col
                .get_card(card_id)
                .map_err(|e| e.to_string())?
                .ok_or("missing card")?;
        }
        let prev_note = col
            .get_note(note_id)
            .map_err(|e| e.to_string())?
            .ok_or("missing note")?;

        let is_lapse = matches!(fault, Fault::DropSuspend) || !rng.next_u64().is_multiple_of(3);
        let next_lapses = card.lapses + i64::from(is_lapse);
        let planned_queue = if is_lapse { 1 } else { 2 };
        let review = ReviewCommit {
            card_id,
            now_epoch_ms: now_ms,
            ease: if is_lapse { 1 } else { 3 },
            kind: ReviewKind::Review,
            time_ms: 1_500,
            revlog_ivl: if is_lapse {
                RevlogInterval::Seconds(600)
            } else {
                RevlogInterval::Days(10)
            },
            revlog_last_ivl: RevlogInterval::Days(5),
            next_card_type: if is_lapse { 3 } else { 2 },
            next_queue: planned_queue,
            next_due: now_ms / 1_000 + 600,
            next_ivl: if is_lapse { 1 } else { 10 },
            next_factor: 2_500,
            next_reps: card.reps + 1,
            next_lapses,
            next_left: if is_lapse { 1_001 } else { 0 },
        };

        let outcome = col
            .commit_review_outcome(review, None)
            .map_err(|e| format!("step {step}: commit_review_outcome: {e}"))?;

        if matches!(fault, Fault::DropSuspend) && outcome.leech == Some(LeechAction::Suspend) {
            col.anki_connection()
                .execute(
                    "UPDATE cards SET queue = ?1 WHERE id = ?2",
                    (planned_queue, card_id),
                )
                .map_err(|e| e.to_string())?;
        }

        let should_leech = is_lapse && is_leech_lapse(next_lapses, threshold);
        let expected_leech = should_leech.then_some(expected_action);
        if outcome.leech != expected_leech {
            return Err(format!(
                "step {step}: leech outcome {:?}, expected {:?} (lapses={next_lapses}, threshold={threshold})",
                outcome.leech, expected_leech
            ));
        }

        let after_card = col
            .get_card(card_id)
            .map_err(|e| e.to_string())?
            .ok_or("missing card after commit")?;
        let after_note = col
            .get_note(note_id)
            .map_err(|e| e.to_string())?
            .ok_or("missing note after commit")?;

        let expected_queue = if expected_leech == Some(LeechAction::Suspend) {
            -1
        } else {
            planned_queue
        };
        if after_card.queue != expected_queue {
            return Err(format!(
                "step {step}: card queue {}, expected {expected_queue} (leech={:?})",
                after_card.queue, expected_leech
            ));
        }

        let leech_tag_count = after_note
            .tags
            .iter()
            .filter(|t| t.eq_ignore_ascii_case("leech"))
            .count();
        if should_leech {
            if leech_tag_count != 1 {
                return Err(format!(
                    "step {step}: expected exactly 1 leech tag, got {:?}",
                    after_note.tags
                ));
            }
        } else if after_note.tags != prev_note.tags {
            return Err(format!(
                "step {step}: non-leech review changed tags from {:?} to {:?}",
                prev_note.tags, after_note.tags
            ));
        }

        undo_stack.push(UndoExpectation {
            card_id,
            note_id,
            prev_queue: card.queue,
            prev_lapses: card.lapses,
            prev_tags: prev_note.tags,
        });
    }

    verify_schema_v18(col.anki_connection()).map_err(|e| format!("schema check: {e}"))?;
    Ok(())
}
