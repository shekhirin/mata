//! RWKV engine O(1) LIFO undo rewind.
//!
//! Invariant: undoing any sequence of answers committed through `RwkvEngine::commit_review`
//! (including multi-level LIFO undos, brand-new card undos back to an empty history, and
//! benign non-history writes like flagging a card between the last sync and an answer or
//! between an answer and its undo) rewinds the engine in place
//! without triggering a history rebuild (`start_sync` returns `Done(UpToDate)` immediately),
//! leaves the persisted sidecar cache consistent (`UpToDate` for a fresh engine), and
//! produces bit-identical `RWKV-Instant` recall scores to a fresh full replay.

use mata_core::collection::TemplateSpec;
use mata_core::{
    Collection, DeterministicClock, DeterministicRng, MataResult, NewNote, ReviewCommit,
    ReviewKind, RevlogInterval, Rng,
};
use mata_scheduler::{
    CardScore, Rating, RwkvEngine, SchedTiming, SchedulerConfig, SyncOutcome, SyncStart,
    canonical_history, rank_instant,
};

use crate::sync_dst::{sim_bundle, sim_cpu};

const BASE_MS: i64 = 1_700_000_000_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

type UndoFn = fn(&mut RwkvEngine, &mut Collection, &SchedTiming) -> MataResult<bool>;
type AnswerFn = fn(&mut RwkvEngine, &mut Collection, i64, Rating, i64) -> Result<(), String>;

/// How the checked study loop answers and undoes, so canaries can swap in a broken one.
#[derive(Clone, Copy)]
struct Ops {
    answer: AnswerFn,
    undo: UndoFn,
}

fn err<E: std::fmt::Display>(ctx: &str) -> impl FnOnce(E) -> String + '_ {
    move |e| format!("{ctx}: {e}")
}

fn collection(cards: usize) -> Result<(Collection, Vec<i64>), String> {
    let clock = DeterministicClock::new(BASE_MS);
    let mut col = Collection::open_in_memory(&clock).map_err(err("open"))?;
    let deck_a = col.create_deck("UndoA", &clock).map_err(err("deck a"))?;
    let deck_b = col.create_deck("UndoB", &clock).map_err(err("deck b"))?;
    let nt = col
        .create_notetype(
            "Basic",
            &["Front".to_string(), "Back".to_string()],
            &[TemplateSpec {
                name: "Card 1".into(),
                qfmt: "{{Front}}".into(),
                afmt: "{{Back}}".into(),
            }],
            &clock,
        )
        .map_err(err("notetype"))?;
    let mut rng = DeterministicRng::from_seed(19);
    let mut ids = Vec::with_capacity(cards);
    for i in 0..cards {
        let deck_id = if i % 2 == 0 { deck_a.id } else { deck_b.id };
        let fields = [format!("front-{i}"), format!("back-{i}")];
        let (_, added) = col
            .add_note(
                &NewNote {
                    deck_id,
                    notetype_id: nt.id,
                    fields: &fields,
                    tags: &[],
                    allow_duplicate: true,
                },
                &DeterministicClock::new(BASE_MS + i as i64),
                &mut rng,
            )
            .map_err(err("add note"))?;
        ids.push(added.first().ok_or("note added no card")?.id);
    }
    Ok((col, ids))
}

fn score_bits(scores: &[CardScore]) -> Vec<(i64, u32)> {
    scores
        .iter()
        .map(|s| (s.card_id, s.retrievability.to_bits()))
        .collect()
}

fn engine_undo(
    engine: &mut RwkvEngine,
    col: &mut Collection,
    timing: &SchedTiming,
) -> MataResult<bool> {
    Ok(engine.undo_last_review(col, timing)?.rewound)
}

fn engine_answer(
    engine: &mut RwkvEngine,
    col: &mut Collection,
    card: i64,
    rating: Rating,
    at: i64,
) -> Result<(), String> {
    // Commits the way the app does: straight through the engine without syncing it first,
    // so a write since the engine's last sync (a flag toggle) sits between them.
    // `review_card` syncs first and would absorb that write, hiding the bug.
    let config = SchedulerConfig::default();
    let timing = SchedTiming::for_collection(col, at, config.rollover_hour, config.utc_offset_secs)
        .map_err(err("answer timing"))?;
    let record = col
        .get_card(card)
        .map_err(err("get card"))?
        .ok_or_else(|| format!("card {card} missing"))?;
    let kind = match record.card_type {
        0 | 1 => ReviewKind::Learning,
        3 => ReviewKind::Relearning,
        _ => ReviewKind::Review,
    };
    let last_ivl = col
        .answered_state_interval(&record)
        .map_err(err("last ivl"))?
        .maybe_as_days(timing.secs_until_rollover(at));
    let ivl = 1 + rating.ease();
    let lapsed = rating == Rating::Again && record.card_type == 2;
    let review = ReviewCommit {
        card_id: card,
        now_epoch_ms: at,
        ease: rating.ease(),
        kind,
        time_ms: 2_000,
        revlog_ivl: RevlogInterval::Days(ivl as u32),
        revlog_last_ivl: last_ivl,
        next_card_type: 2,
        next_queue: 2,
        next_due: timing.days_elapsed + ivl,
        next_ivl: ivl,
        next_factor: record.factor,
        next_reps: record.reps + 1,
        next_lapses: record.lapses + i64::from(lapsed),
        next_left: 0,
    };
    engine
        .commit_review(col, review, &timing)
        .map_err(err("commit review"))?;
    Ok(())
}

fn flag_random_card(
    rng: &mut DeterministicRng,
    col: &Collection,
    cards: &[i64],
) -> Result<(), String> {
    let target = cards[rng.next_range_u64(cards.len() as u64) as usize];
    let flag = (rng.next_range_u64(7) + 1) as i64;
    col.anki_connection()
        .execute("UPDATE cards SET flags = ?1 WHERE id = ?2", (flag, target))
        .map_err(err("flag card"))?;
    Ok(())
}

fn check(seed: u64, ops: Ops) -> Result<(), String> {
    let Ops { answer, undo } = ops;
    let mut rng = DeterministicRng::from_seed(seed ^ 0x554E_444F_0000_0001);
    let bundle = sim_bundle()?;
    let cpu = sim_cpu()?;
    let config = SchedulerConfig::default();

    for round in 0..3 {
        let (mut col, cards) = collection(3 + rng.next_range_u64(4) as usize)?;
        let mut engine = RwkvEngine::new(bundle).map_err(err("engine"))?;
        let mut at = BASE_MS + HOUR_MS;
        let timing =
            SchedTiming::for_collection(&col, at, config.rollover_hour, config.utc_offset_secs)
                .map_err(err("timing"))?;
        engine.sync(&col, &timing).map_err(err("initial sync"))?;

        let mut undoable = 0usize;
        for step in 0..12 {
            let do_undo = undoable > 0 && rng.next_range_u64(3) == 0;
            if do_undo {
                // Occasionally perform a benign non-history write (flag toggle) before undo.
                if rng.next_range_u64(3) == 0 {
                    flag_random_card(&mut rng, &col, &cards)?;
                }
                let undo_timing = SchedTiming::for_collection(
                    &col,
                    at,
                    config.rollover_hour,
                    config.utc_offset_secs,
                )
                .map_err(err("undo timing"))?;
                let rewound = undo(&mut engine, &mut col, &undo_timing).map_err(err("undo"))?;
                undoable -= 1;
                if !rewound {
                    return Err(format!(
                        "seed {seed} round {round} step {step}: undo failed to rewind in place"
                    ));
                }
                match engine
                    .start_sync(&col, &undo_timing)
                    .map_err(err("start_sync after undo"))?
                {
                    SyncStart::Done(SyncOutcome::UpToDate) => {}
                    SyncStart::Done(other) => {
                        return Err(format!(
                            "seed {seed} round {round} step {step}: expected UpToDate after undo, got {other:?}"
                        ));
                    }
                    SyncStart::Rebuild(_) => {
                        return Err(format!(
                            "seed {seed} round {round} step {step}: undo triggered a full rebuild"
                        ));
                    }
                }

                // Live engine must match a full replay from scratch bit-for-bit.
                let live = rank_instant(&col, &mut engine, cpu, &cards, at, &config)
                    .map_err(err("live rank"))?;
                let mut replayed = RwkvEngine::new(bundle).map_err(err("replayed engine"))?;
                let rows = canonical_history(&col).map_err(err("canonical_history"))?;
                replayed
                    .replay(&rows, &undo_timing)
                    .map_err(err("replay"))?;
                // Verify sidecar-resumed fresh engine also sees UpToDate and matches bit-for-bit.
                let mut from_sidecar = RwkvEngine::new(bundle).map_err(err("sidecar engine"))?;
                match from_sidecar
                    .start_sync(&col, &undo_timing)
                    .map_err(err("sidecar start_sync"))?
                {
                    SyncStart::Done(SyncOutcome::UpToDate) => {}
                    SyncStart::Done(other) => {
                        return Err(format!(
                            "seed {seed} round {round} step {step}: sidecar expected UpToDate, got {other:?}"
                        ));
                    }
                    SyncStart::Rebuild(_) => {
                        return Err(format!(
                            "seed {seed} round {round} step {step}: sidecar triggered rebuild after undo"
                        ));
                    }
                }
                let sidecar_scores =
                    rank_instant(&col, &mut from_sidecar, cpu, &cards, at, &config)
                        .map_err(err("sidecar rank"))?;
                if score_bits(&live) != score_bits(&sidecar_scores) {
                    return Err(format!(
                        "seed {seed} round {round} step {step}: live {live:?} != sidecar {sidecar_scores:?}"
                    ));
                }
                let replayed_scores = rank_instant(&col, &mut replayed, cpu, &cards, at, &config)
                    .map_err(err("replayed rank"))?;
                if score_bits(&live) != score_bits(&replayed_scores) {
                    return Err(format!(
                        "seed {seed} round {round} step {step}: live {live:?} != replayed {replayed_scores:?}"
                    ));
                }
                if engine.cursor() != replayed.cursor() {
                    return Err(format!(
                        "seed {seed} round {round} step {step}: cursor {:?} != replayed {:?}",
                        engine.cursor(),
                        replayed.cursor()
                    ));
                }
            } else {
                // Keep answers within the same day or cross day boundaries (up to 2 days).
                at += 1_000 + rng.next_range_u64((2 * DAY_MS) as u64) as i64;
                let card = cards[rng.next_range_u64(cards.len() as u64) as usize];
                let rating = Rating::ALL[rng.next_range_u64(4) as usize];
                let step_timing = SchedTiming::for_collection(
                    &col,
                    at,
                    config.rollover_hour,
                    config.utc_offset_secs,
                )
                .map_err(err("step timing"))?;
                engine
                    .sync(&col, &step_timing)
                    .map_err(err("pre-review sync"))?;
                // The study screen flags the shown card without rebuilding the queue, so a
                // write can land between the engine's last sync and the answer.
                if rng.next_range_u64(3) == 0 {
                    flag_random_card(&mut rng, &col, &cards)?;
                }
                answer(&mut engine, &mut col, card, rating, at)?;
                undoable += 1;
            }
        }

        // Drain all remaining undo checkpoints back to 0 reviews on the final day.
        while undoable > 0 {
            let drain_timing =
                SchedTiming::for_collection(&col, at, config.rollover_hour, config.utc_offset_secs)
                    .map_err(err("drain timing"))?;
            let rewound = undo(&mut engine, &mut col, &drain_timing).map_err(err("drain undo"))?;
            undoable -= 1;
            if !rewound {
                return Err(format!(
                    "seed {seed} round {round}: drain undo failed to rewind in place"
                ));
            }
            if !matches!(
                engine
                    .start_sync(&col, &drain_timing)
                    .map_err(err("drain start_sync"))?,
                SyncStart::Done(SyncOutcome::UpToDate)
            ) {
                return Err(format!(
                    "seed {seed} round {round}: drain undo did not stay UpToDate"
                ));
            }
        }
    }
    Ok(())
}

pub fn run_rwkv_undo_rewind(seed: u64) -> Result<(), String> {
    check(
        seed,
        Ops {
            answer: engine_answer,
            undo: engine_undo,
        },
    )
}

/// The bug this pins: calling `col.undo_last_review()` without rewinding `RwkvEngine`
/// leaves the engine out of sync so the next queue build starts a rebuild and falls back
/// to calendar-due order.
pub fn canary_rwkv_undo_without_rewind_detected() -> Result<(), String> {
    fn raw_col_undo(
        _engine: &mut RwkvEngine,
        col: &mut Collection,
        _timing: &SchedTiming,
    ) -> MataResult<bool> {
        let _ = col.undo_last_review()?;
        Ok(true)
    }
    caught(
        Ops {
            answer: engine_answer,
            undo: raw_col_undo,
        },
        "canary_rwkv_undo_without_rewind_detected: raw collection undo without engine rewind passed",
    )
}

/// The bug this pins: an answer the engine does not follow (as when a flag written after
/// its last sync made it refuse the answer) reaches it through the next sync instead, which
/// drops every undo snapshot, so undoing that answer rebuilds the whole history and the
/// queue falls back to calendar-due order meanwhile.
pub fn canary_rwkv_answer_unfollowed_detected() -> Result<(), String> {
    fn unfollowed_answer(
        _engine: &mut RwkvEngine,
        col: &mut Collection,
        card: i64,
        rating: Rating,
        at: i64,
    ) -> Result<(), String> {
        let mut bystander = RwkvEngine::new(sim_bundle()?).map_err(err("bystander engine"))?;
        engine_answer(&mut bystander, col, card, rating, at)
    }
    caught(
        Ops {
            answer: unfollowed_answer,
            undo: engine_undo,
        },
        "canary_rwkv_answer_unfollowed_detected: undo of an unfollowed answer passed",
    )
}

fn caught(ops: Ops, message: &str) -> Result<(), String> {
    for seed in 0..8 {
        if check(seed, ops).is_err() {
            return Ok(());
        }
    }
    Err(message.into())
}
