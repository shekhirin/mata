//! Seeded DST for Phase 4 collection maintenance: search operators that split states
//! (`is:buried-manually`/`-sibling`, `prop:pos`, `prop:rated`) checked against the
//! card rows, plus a canary per invariant proving the checker catches a violation.

use std::collections::BTreeSet;

use mata_core::{
    Clock, Collection, DeterministicClock, DeterministicRng, NewNote, NotetypeRecord, ReviewCommit,
    ReviewKind, RevlogInterval, Rng, TemplateSpec, export_sqlite_bytes,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    None,
    /// A broken `is:buried-sibling` that also matches manually buried cards.
    SiblingSearchMatchesManual,
}

struct World {
    col: Collection,
    clock: DeterministicClock,
    rng: DeterministicRng,
    notetype: NotetypeRecord,
    note_ids: Vec<i64>,
}

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn setup(seed: u64) -> Result<World, String> {
    let rng = DeterministicRng::from_seed(seed ^ 0x4D41_494E_5434_0001);
    let clock = DeterministicClock::new(1_700_000_000_000 + ((seed % 7_919) as i64) * 60_000);
    let mut col = Collection::open_in_memory(&clock).map_err(err)?;
    let notetype = col
        .create_notetype(
            "Two Way",
            &["Front".to_string(), "Back".to_string(), "Extra".to_string()],
            &[
                TemplateSpec {
                    name: "Forward".to_string(),
                    qfmt: "{{Front}}".to_string(),
                    afmt: "{{Back}}".to_string(),
                },
                TemplateSpec {
                    name: "Reverse".to_string(),
                    qfmt: "{{#Extra}}{{Back}}{{/Extra}}".to_string(),
                    afmt: "{{Front}}".to_string(),
                },
            ],
            &clock,
        )
        .map_err(err)?;
    Ok(World {
        col,
        clock,
        rng,
        notetype,
        note_ids: Vec::new(),
    })
}

fn add_notes(w: &mut World, count: usize) -> Result<(), String> {
    const WORDS: [&str; 5] = ["alpha", "beta", "食べる", "カタカナ", "delta"];
    const TAGS: [&str; 5] = ["jlpt::n5", "jlpt::n4", "verb", "Verb::irregular", "misc"];
    for i in 0..count {
        let word = WORDS[w.rng.next_range_u64(WORDS.len() as u64) as usize];
        let extra = if w.rng.next_range_u64(2) == 0 {
            "x"
        } else {
            ""
        };
        let tags: Vec<String> = (0..w.rng.next_range_u64(3))
            .map(|_| TAGS[w.rng.next_range_u64(TAGS.len() as u64) as usize].to_string())
            .collect();
        let fields = vec![format!("{word}{i}"), format!("back{i}"), extra.to_string()];
        let (note, _) = w
            .col
            .add_note(
                &NewNote {
                    deck_id: 1,
                    notetype_id: w.notetype.id,
                    fields: &fields,
                    tags: &tags,
                    allow_duplicate: true,
                },
                &w.clock,
                &mut w.rng,
            )
            .map_err(err)?;
        w.note_ids.push(note.id);
    }
    Ok(())
}

fn all_cards(w: &World) -> Result<Vec<mata_core::CardRecord>, String> {
    let mut cards = Vec::new();
    for &nid in &w.note_ids {
        cards.extend(w.col.list_cards_for_note(nid).map_err(err)?);
    }
    Ok(cards)
}

fn found(w: &World, query: &str) -> Result<BTreeSet<i64>, String> {
    Ok(w.col
        .find_cards(query, &w.clock)
        .map_err(|e| format!("{query}: {e}"))?
        .into_iter()
        .collect())
}

/// Reviews, manual and sibling buries and manual reschedules spread over a few days,
/// then checks the state-splitting search operators against the card rows.
fn check_search(w: &mut World, seed: u64, fault: Fault) -> Result<(), String> {
    let card_ids: Vec<i64> = all_cards(w)?.iter().map(|c| c.id).collect();
    for step in 0..18 {
        w.clock
            .advance_ms(3_600_000 * (1 + w.rng.next_range_u64(20) as i64));
        let cid = card_ids[w.rng.next_range_u64(card_ids.len() as u64) as usize];
        match w.rng.next_range_u64(4) {
            0 => {
                w.col
                    .commit_review(
                        ReviewCommit {
                            card_id: cid,
                            now_epoch_ms: w.clock.now_epoch_ms(),
                            ease: 1 + w.rng.next_range_u64(4) as i64,
                            kind: ReviewKind::Learning,
                            time_ms: 1_000,
                            revlog_ivl: RevlogInterval::Days(2),
                            revlog_last_ivl: RevlogInterval::Seconds(0),
                            next_card_type: 2,
                            next_queue: 2,
                            next_due: 3,
                            next_ivl: 2,
                            next_factor: 2_500,
                            next_reps: 1,
                            next_lapses: 0,
                            next_left: 0,
                        },
                        None,
                    )
                    .map_err(|e| format!("seed {seed} step {step}: review: {e}"))?;
            }
            1 => {
                w.col.bury_cards(&[cid], &w.clock).map_err(err)?;
            }
            2 => {
                // Sibling burying happens inside the scheduler; set the queue it leaves.
                w.col
                    .anki_connection()
                    .execute("UPDATE cards SET queue = -2 WHERE id = ?1", [cid])
                    .map_err(err)?;
            }
            _ => {
                // A manual reschedule leaves an `ease = 0` revlog row.
                w.col
                    .anki_connection()
                    .execute(
                        "INSERT INTO revlog VALUES (?1, ?2, -1, 0, 0, 0, 0, 0, 4)",
                        (w.clock.now_epoch_ms() + step, cid),
                    )
                    .map_err(err)?;
            }
        }
    }

    let cards = all_cards(w)?;
    let by_queue = |q: i64| -> BTreeSet<i64> {
        cards
            .iter()
            .filter(|c| c.queue == q)
            .map(|c| c.id)
            .collect()
    };
    let manual = found(w, "is:buried-manually")?;
    let sibling = if fault == Fault::SiblingSearchMatchesManual {
        found(w, "is:buried")?
    } else {
        found(w, "is:buried-sibling")?
    };
    let buried = found(w, "is:buried")?;
    if manual != by_queue(-3) || sibling != by_queue(-2) {
        return Err(format!(
            "seed {seed}: buried kinds disagree with queues: manual {manual:?} vs {:?}, \
             sibling {sibling:?} vs {:?}",
            by_queue(-3),
            by_queue(-2)
        ));
    }
    if !manual.is_disjoint(&sibling)
        || manual.union(&sibling).copied().collect::<BTreeSet<_>>() != buried
    {
        return Err(format!("seed {seed}: is:buried is not manual + sibling"));
    }

    for pos in [0_u32, 1, 3, 7, 20] {
        let want: BTreeSet<i64> = cards
            .iter()
            .filter(|c| c.card_type == 0 && c.due <= i64::from(pos))
            .map(|c| c.id)
            .collect();
        if found(w, &format!("prop:pos<={pos}"))? != want {
            return Err(format!(
                "seed {seed}: prop:pos<={pos} disagrees with new card positions"
            ));
        }
    }
    for days in 1..=3 {
        let relative = found(w, &format!("prop:rated>-{days}"))?;
        let rated = found(w, &format!("rated:{days}"))?;
        if relative != rated {
            return Err(format!(
                "seed {seed}: prop:rated>-{days} {relative:?} != rated:{days} {rated:?}"
            ));
        }
    }
    Ok(())
}

fn check_seed(seed: u64, fault: Fault) -> Result<Vec<u8>, String> {
    let mut w = setup(seed)?;
    let count = 6 + w.rng.next_range_u64(8) as usize;
    add_notes(&mut w, count)?;
    check_search(&mut w, seed, fault)?;
    export_sqlite_bytes(&w.col).map_err(err)
}

pub fn run_collection_maintenance(seed: u64) -> Result<(), String> {
    let a = check_seed(seed, Fault::None)?;
    let b = check_seed(seed, Fault::None)?;
    if a != b {
        return Err(format!(
            "seed {seed}: maintenance ops were not deterministic"
        ));
    }
    Ok(())
}

fn caught(fault: Fault, what: &str) -> Result<(), String> {
    if (0..16).any(|seed| check_seed(seed, fault).is_err()) {
        Ok(())
    } else {
        Err(format!("canary failed: {what} was not caught"))
    }
}

pub fn canary_maintenance_sibling_search_detected() -> Result<(), String> {
    caught(
        Fault::SiblingSearchMatchesManual,
        "is:buried-sibling matching manual buries",
    )
}
