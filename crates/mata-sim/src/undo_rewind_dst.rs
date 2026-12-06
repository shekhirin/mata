//! RWKV engine O(1) LIFO undo rewind.
//!
//! Invariant: undoing any sequence of answers committed through `RwkvEngine::commit_review`
//! (including multi-level LIFO undos, brand-new card undos back to an empty history, and
//! undos after benign non-history writes like flagging a card) rewinds the engine in place
//! without triggering a history rebuild (`start_sync` returns `Done(UpToDate)` immediately),
//! leaves the persisted sidecar cache consistent (`UpToDate` for a fresh engine), and
//! produces bit-identical `RWKV-Instant` recall scores to a fresh full replay.

use mata_core::collection::TemplateSpec;
use mata_core::{Collection, DeterministicClock, DeterministicRng, MataResult, NewNote, Rng};
use mata_scheduler::{
    CardScore, Rating, RwkvEngine, SchedTiming, SchedulerConfig, SyncOutcome, SyncStart,
    canonical_history, rank_instant, review_card,
};

use crate::sync_dst::{sim_bundle, sim_cpu};

const BASE_MS: i64 = 1_700_000_000_000;
const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 24 * HOUR_MS;

type UndoFn = fn(&mut RwkvEngine, &mut Collection, &SchedTiming) -> MataResult<bool>;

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

fn check(seed: u64, undo: UndoFn) -> Result<(), String> {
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
                    let target = cards[rng.next_range_u64(cards.len() as u64) as usize];
                    let flag = (rng.next_range_u64(7) + 1) as i64;
                    col.anki_connection()
                        .execute("UPDATE cards SET flags = ?1 WHERE id = ?2", (flag, target))
                        .map_err(err("flag card"))?;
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
                review_card(&mut col, &mut engine, card, rating, at, 2_000, &config)
                    .map_err(err("review"))?;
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
    check(seed, engine_undo)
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
    for seed in 0..8 {
        if check(seed, raw_col_undo).is_err() {
            return Ok(());
        }
    }
    Err(
        "canary_rwkv_undo_without_rewind_detected: raw collection undo without engine rewind passed"
            .into(),
    )
}
