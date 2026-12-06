//! Seeded DST for browser projection (`browse_cards`, `browse_notes`, `card_info`) and
//! note/card management ops (`update_note`, `change_deck`, `forget_cards`,
//! `reposition_new_cards`, `find_and_replace`), plus a mutation canary proving the
//! invariant checker catches a broken op.

use std::collections::BTreeSet;

use mata_core::{
    BrowserSortField, CardBrowserRow, CardFlag, Clock, Collection, DeterministicClock,
    DeterministicRng, NewNote, ReviewCommit, ReviewKind, RevlogInterval, Rng, SearchMode,
    SortOrder, TemplateSpec, export_sqlite_bytes,
};

#[derive(Clone, Copy)]
enum Fault {
    None,
    /// Simulates a broken `forget_cards` that accidentally unsuspends suspended cards.
    ForgetUnsuspends,
}

fn check_seed(seed: u64, fault: Fault) -> Result<Vec<CardBrowserRow>, String> {
    let mut rng = DeterministicRng::from_seed(seed ^ 0xB005_E001_0000_0001);
    let mut clock = DeterministicClock::new(1_700_000_000_000 + ((seed % 10_000) as i64) * 1_000);
    let mut col = Collection::open_in_memory(&clock).map_err(|e| e.to_string())?;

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

    let deck_a = col
        .create_deck("DeckA", &clock)
        .map_err(|e| e.to_string())?
        .id;
    let deck_b = col
        .create_deck("DeckA::Sub", &clock)
        .map_err(|e| e.to_string())?
        .id;
    let decks = [1_i64, deck_a, deck_b];
    let vocab = ["alpha", "beta", "gamma", "カタカナ", "食べる", "delta"];

    let mut note_ids = Vec::new();
    let mut card_ids = Vec::new();
    let count = 8 + (rng.next_range_u64(8) as usize);
    for i in 0..count {
        let deck_id = decks[rng.next_range_u64(decks.len() as u64) as usize];
        let word = vocab[rng.next_range_u64(vocab.len() as u64) as usize];
        // Include pure numeric sort fields so SQLite's `sfld integer` affinity is exercised.
        let front = if i == 0 {
            format!("{}", 100 + seed % 900)
        } else {
            format!("<b>{word}_{i}</b>")
        };
        let back = format!("def_{i}_{word}");
        let tag = format!("t{}", i % 3);
        let fields = vec![front, back];
        let tags = vec![tag];
        let (note, cards) = col
            .add_note(
                &NewNote {
                    deck_id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &tags,
                    allow_duplicate: true,
                },
                &clock,
                &mut rng,
            )
            .map_err(|e| e.to_string())?;
        note_ids.push(note.id);
        card_ids.push(cards[0].id);
    }

    // Exercise randomized sequence of operations.
    for step in 0..24 {
        clock.advance_ms(1_000);
        match rng.next_range_u64(6) {
            0 => {
                // Atomic update_note: must write at most 1 history revision.
                let nid = note_ids[rng.next_range_u64(note_ids.len() as u64) as usize];
                let before_hist = col.note_history(nid).map_err(|e| e.to_string())?.len();
                let cur = col
                    .get_note(nid)
                    .map_err(|e| e.to_string())?
                    .ok_or("missing note")?;
                let next_fields = vec![format!("{}!", cur.fields[0]), cur.fields[1].clone()];
                let next_tags = vec![format!("s{}", step % 4)];
                col.update_note(nid, &next_fields, &next_tags, &clock)
                    .map_err(|e| e.to_string())?;
                let after_hist = col.note_history(nid).map_err(|e| e.to_string())?.len();
                if after_hist != before_hist + 1 {
                    return Err(format!(
                        "seed {seed} step {step}: update_note wrote {} history rows, expected 1",
                        after_hist.saturating_sub(before_hist)
                    ));
                }
            }
            1 => {
                // Change deck.
                let cid = card_ids[rng.next_range_u64(card_ids.len() as u64) as usize];
                let target = decks[rng.next_range_u64(decks.len() as u64) as usize];
                col.change_deck(&[cid], target, &clock)
                    .map_err(|e| e.to_string())?;
                let got = col
                    .get_card(cid)
                    .map_err(|e| e.to_string())?
                    .ok_or("missing card")?;
                if got.deck_id != target || got.odid != 0 {
                    return Err(format!(
                        "seed {seed} step {step}: change_deck failed for card {cid}"
                    ));
                }
            }
            2 => {
                // Review, optionally suspend, then forget: suspended queue must survive.
                let cid = card_ids[rng.next_range_u64(card_ids.len() as u64) as usize];
                let suspend = rng.next_range_u64(2) == 0;
                col.commit_review(
                    ReviewCommit {
                        card_id: cid,
                        now_epoch_ms: clock.now_epoch_ms(),
                        ease: 3,
                        kind: ReviewKind::Learning,
                        time_ms: 1200,
                        revlog_ivl: RevlogInterval::Days(3),
                        revlog_last_ivl: RevlogInterval::Seconds(0),
                        next_card_type: 2,
                        next_queue: 2,
                        next_due: 5,
                        next_ivl: 3,
                        next_factor: 2500,
                        next_reps: 1,
                        next_lapses: 0,
                        next_left: 0,
                    },
                    None,
                )
                .map_err(|e| e.to_string())?;
                let revlog_before = col.card_info(cid).map_err(|e| e.to_string())?.revlog.len();
                if suspend {
                    col.suspend_cards(&[cid], &clock)
                        .map_err(|e| e.to_string())?;
                }
                col.forget_cards(&[cid], false, &clock)
                    .map_err(|e| e.to_string())?;
                if matches!(fault, Fault::ForgetUnsuspends) && suspend {
                    col.restore_cards(&[cid], &clock)
                        .map_err(|e| e.to_string())?;
                }
                let card = col
                    .get_card(cid)
                    .map_err(|e| e.to_string())?
                    .ok_or("missing card")?;
                let expected_queue = if suspend { -1 } else { 0 };
                if card.card_type != 0 || card.queue != expected_queue || card.ivl != 0 {
                    return Err(format!(
                        "seed {seed} step {step}: forget_cards invariant violated: \
                         type={} queue={} (expected {expected_queue}) ivl={}",
                        card.card_type, card.queue, card.ivl
                    ));
                }
                let revlog_after = col.card_info(cid).map_err(|e| e.to_string())?.revlog.len();
                if revlog_after != revlog_before {
                    return Err(format!(
                        "seed {seed} step {step}: forget_cards dropped revlog rows"
                    ));
                }
            }
            3 => {
                // Reposition new cards deterministically.
                let start = rng.next_range_u64(50) as i64;
                let step_val = 1 + (rng.next_range_u64(5) as i64);
                let randomize = rng.next_range_u64(2) == 0;
                let shift = rng.next_range_u64(2) == 0;
                col.reposition_new_cards(
                    &card_ids, start, step_val, randomize, shift, &mut rng, &clock,
                )
                .map_err(|e| e.to_string())?;
            }
            4 => {
                // Find & replace literal.
                col.find_and_replace(&note_ids, Some("Back"), "def_", "d_", false, false, &clock)
                    .map_err(|e| e.to_string())?;
            }
            _ => {
                // Flag toggle.
                let cid = card_ids[rng.next_range_u64(card_ids.len() as u64) as usize];
                let flag = CardFlag::ALL[rng.next_range_u64(CardFlag::ALL.len() as u64) as usize];
                col.set_card_flag(&[cid], flag, &clock)
                    .map_err(|e| e.to_string())?;
            }
        }
    }

    // Verify pagination invariant on browse_cards and browse_notes.
    let all_cards = col
        .browse_cards(
            "",
            SearchMode::Smart,
            BrowserSortField::SortField,
            SortOrder::Asc,
            0,
            None,
            &clock,
        )
        .map_err(|e| e.to_string())?;
    let mut paged_ids = Vec::new();
    let page_size = 3;
    let mut offset = 0;
    while offset < all_cards.total_count {
        let p = col
            .browse_cards(
                "",
                SearchMode::Smart,
                BrowserSortField::SortField,
                SortOrder::Asc,
                offset,
                Some(page_size),
                &clock,
            )
            .map_err(|e| e.to_string())?;
        if p.total_count != all_cards.total_count {
            return Err("pagination total_count mismatch".to_string());
        }
        paged_ids.extend(p.rows.iter().map(|r| r.card_id));
        offset += page_size;
    }
    let full_ids: Vec<i64> = all_cards.rows.iter().map(|r| r.card_id).collect();
    if paged_ids != full_ids {
        return Err("pagination slices did not reconstruct full sorted list".to_string());
    }

    let all_notes = col
        .browse_notes(
            "",
            SearchMode::Anki,
            BrowserSortField::Modified,
            SortOrder::Desc,
            0,
            None,
            &clock,
        )
        .map_err(|e| e.to_string())?;
    let unique_notes: BTreeSet<i64> = all_notes.rows.iter().map(|r| r.note_id).collect();
    if unique_notes.len() != note_ids.len() {
        return Err(format!(
            "browse_notes returned {} notes, expected {}",
            unique_notes.len(),
            note_ids.len()
        ));
    }

    // Schema v18 sanity check must pass after all mutations.
    let _ = export_sqlite_bytes(&col).map_err(|e| e.to_string())?;
    Ok(all_cards.rows)
}

pub fn run_browser_and_card_ops(seed: u64) -> Result<(), String> {
    let run_a = check_seed(seed, Fault::None)?;
    let run_b = check_seed(seed, Fault::None)?;
    if run_a != run_b {
        return Err(format!(
            "seed {seed}: browse_cards output was not deterministic across identical runs"
        ));
    }
    Ok(())
}

/// Canary: verifies that if `forget_cards` fails to preserve a card's suspended queue,
/// `browser_and_card_ops` catches the violation.
pub fn canary_browser_ops_forget_unsuspend_detected() -> Result<(), String> {
    for seed in 0..16 {
        if check_seed(seed, Fault::ForgetUnsuspends).is_err() {
            return Ok(());
        }
    }
    Err("canary failed: ForgetUnsuspends fault was not caught".to_string())
}
