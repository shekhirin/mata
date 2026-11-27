//! Collection-level scheduling: RWKV-Instant ranking, answering under RWKV-Instant /
//! RWKV-Curve / FSRS-5, and writing `cards` + `revlog` through `mata-core`.

use std::collections::BTreeMap;

use mata_core::schema_proto::{decode_deck_kind, deck_kind};
use mata_core::{
    CardRecord, Collection, MataError, MataResult, ReviewCommit, ReviewKind, RevlogInterval,
};
use serde::{Deserialize, Serialize};

use crate::engine::{QueryCard, RwkvEngine};
use crate::features::CARD_TYPE_LEARNING_START;
use crate::fsrs::{FsrsMemoryState, FsrsScheduler};
use crate::history::{SchedTiming, canonical_history};
use crate::intervals::{answer_intervals, round_interval};
use crate::{
    ANKI_IVL_MAX_DAYS, CardScore, ComputeBackend, PROB_CLAMP, Rating, SCORE_BATCH_MAX,
    SchedulingMode,
};

const CARD_TYPE_NEW: i64 = 0;
const CARD_TYPE_LEARNING: i64 = 1;
const CARD_TYPE_REVIEW: i64 = 2;
const CARD_TYPE_RELEARNING: i64 = 3;
const QUEUE_REVIEW: i64 = 2;
const REVLOG_LEARN: i64 = 0;
const REVLOG_REVIEW: i64 = 1;
const REVLOG_RELEARN: i64 = 2;

/// Deck-options policy and the collection's day boundary.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SchedulerConfig {
    pub target_retention: f32,
    pub max_interval_days: u32,
    pub rollover_hour: u8,
    pub utc_offset_secs: i32,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self {
            target_retention: 0.9,
            max_interval_days: ANKI_IVL_MAX_DAYS,
            rollover_hour: 4,
            utc_offset_secs: 0,
        }
    }
}

impl SchedulerConfig {
    fn validate(&self) -> MataResult<()> {
        let t = self.target_retention;
        if !t.is_finite() || t <= 0.0 || t >= 1.0 {
            return Err(MataError::InvalidInput(format!(
                "target_retention {t} must be within (0, 1)"
            )));
        }
        if self.max_interval_days == 0 || self.max_interval_days > ANKI_IVL_MAX_DAYS {
            return Err(MataError::InvalidInput(format!(
                "max_interval_days {} must be within 1..={ANKI_IVL_MAX_DAYS}",
                self.max_interval_days
            )));
        }
        Ok(())
    }

    fn timing(&self, col: &Collection, now_ms: i64) -> MataResult<SchedTiming> {
        SchedTiming::for_collection(col, now_ms, self.rollover_hour, self.utc_offset_secs)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub card_id: i64,
    pub rating: Rating,
    pub mode: SchedulingMode,
    pub ivl: i64,
    pub due: i64,
    pub revlog_id: i64,
    /// RWKV-Curve intervals the four buttons offered (Again..Easy), if scheduled by the curve.
    pub button_intervals: Option<[u32; 4]>,
}

/// [`query_card`] for many cards at once: one pass over `cards` and `decks` instead of two
/// lookups per card, which dominated ranking a whole collection.
struct QueryCards {
    /// Card id → (note, home deck, queue).
    cards: BTreeMap<i64, (i64, i64, i64)>,
    /// Deck id → options preset; `None` for filtered decks.
    presets: BTreeMap<i64, Option<i64>>,
}

impl QueryCards {
    fn load(col: &Collection) -> MataResult<Self> {
        let conn = col.anki_connection();
        let mut stmt = conn.prepare("SELECT id, nid, did, odid, queue FROM cards")?;
        let mut cards = BTreeMap::new();
        for row in stmt.query_map([], |row| {
            let (did, odid): (i64, i64) = (row.get(2)?, row.get(3)?);
            Ok((row.get::<_, i64>(0)?, (row.get(1)?, if odid != 0 { odid } else { did }, row.get(4)?)))
        })? {
            let (id, card) = row?;
            cards.insert(id, card);
        }
        let mut stmt = conn.prepare("SELECT id, kind FROM decks")?;
        let mut presets = BTreeMap::new();
        for row in stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)))? {
            let (deck_id, kind) = row?;
            let preset = match decode_deck_kind(&kind)?.kind {
                Some(deck_kind::Kind::Normal(normal)) => Some(normal.config_id),
                _ => None,
            };
            presets.insert(deck_id, preset);
        }
        Ok(Self { cards, presets })
    }

    /// The card's queue and query ids, with [`query_card`]'s errors.
    fn query(&self, card_id: i64) -> MataResult<(i64, QueryCard)> {
        let &(note_id, deck_id, queue) = self
            .cards
            .get(&card_id)
            .ok_or_else(|| MataError::NotFound(format!("card {card_id}")))?;
        let preset_id = self
            .presets
            .get(&deck_id)
            .ok_or_else(|| MataError::NotFound(format!("deck {deck_id} of card {card_id}")))?
            .ok_or_else(|| {
                MataError::InvalidInput(format!(
                    "card {card_id} home deck {deck_id} is not a normal deck"
                ))
            })?;
        Ok((queue, QueryCard { card_id, note_id, deck_id, preset_id }))
    }
}

/// The ids the model needs for `card_id`: note, home deck and its options preset.
pub fn query_card(col: &Collection, card_id: i64) -> MataResult<(CardRecord, QueryCard)> {
    let card = col
        .get_card(card_id)?
        .ok_or_else(|| MataError::NotFound(format!("card {card_id}")))?;
    let deck_id = if card.odid != 0 { card.odid } else { card.deck_id };
    let kind: Vec<u8> = col
        .anki_connection()
        .query_row("SELECT kind FROM decks WHERE id = ?1", [deck_id], |row| row.get(0))
        .map_err(|_| MataError::NotFound(format!("deck {deck_id} of card {card_id}")))?;
    let preset_id = match decode_deck_kind(&kind)?.kind {
        Some(deck_kind::Kind::Normal(normal)) => normal.config_id,
        _ => {
            return Err(MataError::InvalidInput(format!(
                "card {card_id} home deck {deck_id} is not a normal deck"
            )));
        }
    };
    let query = QueryCard {
        card_id,
        note_id: card.note_id,
        deck_id,
        preset_id,
    };
    Ok((card, query))
}

/// RWKV-Instant: scores studyable candidates at `now_ms` and orders them by lowest predicted
/// recall (ties by card id). Suspended and buried cards (`queue < 0`) are skipped.
pub fn rank_instant(
    col: &Collection,
    engine: &mut RwkvEngine,
    backend: &dyn ComputeBackend,
    candidates: &[i64],
    now_ms: i64,
    config: &SchedulerConfig,
) -> MataResult<Vec<CardScore>> {
    config.validate()?;
    if candidates.len() > SCORE_BATCH_MAX {
        return Err(MataError::BoundExceeded {
            name: "score_batch_cards",
            limit: SCORE_BATCH_MAX,
        });
    }
    if backend.model_hash() != engine.model_hash() {
        return Err(MataError::InvalidInput(
            "compute backend and engine run different models".to_string(),
        ));
    }
    let timing = config.timing(col, now_ms)?;
    engine.sync(col, &timing)?;
    let cards = QueryCards::load(col)?;
    let mut rows = Vec::with_capacity(candidates.len());
    for &card_id in candidates {
        let (queue, query) = cards.query(card_id)?;
        if queue < 0 {
            continue;
        }
        if let Some(memory) = engine.card_memory_last(card_id)
            && now_ms < memory
        {
            return Err(MataError::InvalidInput(format!(
                "now_epoch_ms {now_ms} precedes card {card_id}'s last review {memory}"
            )));
        }
        rows.push(engine.query(col, &query, now_ms, &timing)?);
    }
    let mut ranked: Vec<CardScore> = backend
        .score(&rows)?
        .into_iter()
        .map(|out| CardScore {
            card_id: out.card_id,
            retrievability: out.retrievability.clamp(PROB_CLAMP, 1.0 - PROB_CLAMP),
        })
        .collect();
    ranked.sort_by(|a, b| {
        a.retrievability
            .total_cmp(&b.retrievability)
            .then(a.card_id.cmp(&b.card_id))
    });
    Ok(ranked)
}

/// The RWKV review state (`card_type` input) and `revlog.type` of answering `card` now.
/// Normal decks never record `Filtered`: upstream clamps an early review's due to today.
fn answer_kind(card: &CardRecord) -> (i64, ReviewKind) {
    match card.card_type {
        CARD_TYPE_NEW => (CARD_TYPE_LEARNING_START, ReviewKind::Learning),
        CARD_TYPE_LEARNING => (REVLOG_LEARN + 1, ReviewKind::Learning),
        CARD_TYPE_RELEARNING => (REVLOG_RELEARN + 1, ReviewKind::Relearning),
        _ => (REVLOG_REVIEW + 1, ReviewKind::Review),
    }
}

/// FSRS-5 interval after replaying the card's canonical answers plus this one.
fn fsrs_interval(
    col: &Collection,
    fsrs: &FsrsScheduler,
    card_id: i64,
    rating: Rating,
    now_ms: i64,
    timing: &SchedTiming,
) -> MataResult<i64> {
    let answers: Vec<(Rating, i64)> = canonical_history(col)?
        .into_iter()
        .filter(|row| row.card_id == card_id)
        .filter_map(|row| Rating::from_ease(i64::from(row.ease)).map(|r| (r, row.review_id)))
        .chain(std::iter::once((rating, now_ms)))
        .collect();
    let mut memory: Option<FsrsMemoryState> = None;
    let mut previous: Option<i64> = None;
    let mut interval = 1.0;
    for (grade, at_ms) in answers {
        let elapsed = previous.map_or(0, |prev| (timing.day_offset(at_ms) - timing.day_offset(prev)).max(0));
        let step = fsrs.step(memory, grade, elapsed as f32)?;
        memory = Some(step.memory_state);
        interval = step.interval_days;
        previous = Some(at_ms);
    }
    Ok(interval as i64)
}

#[allow(clippy::too_many_arguments)]
fn review_commit(
    col: &Collection,
    card: &CardRecord,
    rating: Rating,
    kind: ReviewKind,
    now_ms: i64,
    duration_ms: i64,
    ivl: i64,
    timing: &SchedTiming,
) -> MataResult<(ReviewCommit, i64)> {
    assert!(ivl >= 1, "review interval must be at least one day");
    let due = timing.days_elapsed + ivl;
    // RWKV and FSRS modes move every answer straight to review, so only `lastIvl` can be
    // a (re)learning step: one left by an official client or an older Mata.
    let last_ivl = col
        .answered_state_interval(card)?
        .maybe_as_days(timing.secs_until_rollover(now_ms));
    let revlog_ivl = RevlogInterval::Days(u32::try_from(ivl).unwrap_or(u32::MAX));
    let lapsed = rating == Rating::Again && card.card_type == CARD_TYPE_REVIEW;
    let review = ReviewCommit {
        card_id: card.id,
        now_epoch_ms: now_ms,
        ease: rating.ease(),
        kind,
        time_ms: duration_ms,
        revlog_ivl,
        revlog_last_ivl: last_ivl,
        next_card_type: CARD_TYPE_REVIEW,
        next_queue: QUEUE_REVIEW,
        next_due: due,
        next_ivl: ivl,
        next_factor: card.factor,
        next_reps: card.reps + 1,
        next_lapses: card.lapses + i64::from(lapsed),
        next_left: 0,
    };
    Ok((review, due))
}

/// Answers `card_id` under RWKV-Instant (FSRS shadow `due`/`ivl`) or RWKV-Curve (curve
/// interval at the target retention), commits it, and advances the engine.
#[allow(clippy::too_many_arguments)]
pub fn review_card(
    col: &mut Collection,
    engine: &mut RwkvEngine,
    mode: SchedulingMode,
    card_id: i64,
    rating: Rating,
    now_ms: i64,
    duration_ms: i64,
    config: &SchedulerConfig,
) -> MataResult<ReviewOutcome> {
    config.validate()?;
    if duration_ms < 0 {
        return Err(MataError::InvalidInput("duration_ms must be non-negative".to_string()));
    }
    let timing = config.timing(col, now_ms)?;
    engine.sync(col, &timing)?;
    let (card, query) = query_card(col, card_id)?;
    if let Some(last) = engine.card_memory_last(card_id)
        && now_ms < last
    {
        return Err(MataError::InvalidInput(format!(
            "now_epoch_ms {now_ms} precedes card {card_id}'s last review {last}"
        )));
    }
    let (card_type, kind) = answer_kind(&card);
    let (ivl, button_intervals) = match mode {
        SchedulingMode::RwkvCurve => {
            let heads = engine.answer_previews(
                col,
                &query,
                now_ms,
                duration_ms,
                card_type,
                &timing,
            )?;
            let curves = [&heads[0].curve, &heads[1].curve, &heads[2].curve, &heads[3].curve];
            let days = answer_intervals(curves, config.target_retention, config.max_interval_days)
                .ok_or_else(|| MataError::InvalidInput("invalid curve policy".to_string()))?;
            let buttons = days.map(|d| round_interval(d, config.max_interval_days));
            (i64::from(buttons[rating as usize - 1]), Some(buttons))
        }
        SchedulingMode::RwkvInstant => {
            let fsrs = FsrsScheduler::default_with_retention(config.target_retention);
            let ivl = fsrs_interval(col, &fsrs, card_id, rating, now_ms, &timing)?;
            (ivl.clamp(1, i64::from(config.max_interval_days)), None)
        }
        SchedulingMode::Fsrs => {
            return Err(MataError::InvalidInput(
                "FSRS mode does not use the RWKV engine; call review_card_fsrs".to_string(),
            ));
        }
    };
    let (review, due) = review_commit(col, &card, rating, kind, now_ms, duration_ms, ivl, &timing)?;
    let committed = engine.commit_review(col, review, &timing)?;
    if !committed.followed {
        engine.sync(col, &timing)?;
    }
    let revlog_id = committed.revlog.id;
    Ok(ReviewOutcome {
        card_id,
        rating,
        mode,
        ivl,
        due,
        revlog_id,
        button_intervals,
    })
}

/// Answers `card_id` under plain FSRS-5 (no model needed).
pub fn review_card_fsrs(
    col: &mut Collection,
    fsrs: &FsrsScheduler,
    card_id: i64,
    rating: Rating,
    now_ms: i64,
    duration_ms: i64,
    config: &SchedulerConfig,
) -> MataResult<ReviewOutcome> {
    config.validate()?;
    let timing = config.timing(col, now_ms)?;
    let (card, _) = query_card(col, card_id)?;
    let (_, kind) = answer_kind(&card);
    let ivl = fsrs_interval(col, fsrs, card_id, rating, now_ms, &timing)?
        .clamp(1, i64::from(config.max_interval_days));
    let (review, due) = review_commit(col, &card, rating, kind, now_ms, duration_ms, ivl, &timing)?;
    // States are validated against the history fingerprint, not undo snapshots: an undo
    // removes the revlog row and the next sync rebuilds.
    let revlog_id = col.commit_review(review, None)?.id;
    Ok(ReviewOutcome {
        card_id,
        rating,
        mode: SchedulingMode::Fsrs,
        ivl,
        due,
        revlog_id,
        button_intervals: None,
    })
}
