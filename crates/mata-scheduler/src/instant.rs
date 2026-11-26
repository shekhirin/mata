use mata_core::{Collection, MataResult};

use crate::fsrs::{FsrsMemoryState, FsrsScheduler};
use crate::history::{CardHistory, days_between};
use crate::model::{self, Head, StateBatch};
use crate::review::{PendingReview, ReviewOutcome};
use crate::{CardScore, ComputeBackend, Rating, SCORE_BATCH_MAX, Scheduler, SchedulingMode};

/// `RWKV-Instant` (default): no calendar queue; eligible cards are served lowest predicted
/// recall first.
pub struct RwkvInstantScheduler<'a> {
    col: &'a Collection,
    backend: &'a dyn ComputeBackend,
}

impl<'a> RwkvInstantScheduler<'a> {
    pub fn new(col: &'a Collection, backend: &'a dyn ComputeBackend) -> Self {
        Self { col, backend }
    }
}

/// Suspended (`-1`) and buried (`-2`, `-3`) cards are never offered for study.
fn is_studyable(queue: i64) -> bool {
    queue >= 0
}

impl Scheduler for RwkvInstantScheduler<'_> {
    fn mode(&self) -> SchedulingMode {
        SchedulingMode::RwkvInstant
    }

    fn rank_due_cards(
        &self,
        candidate_card_ids: &[i64],
        now_epoch_ms: i64,
    ) -> MataResult<Vec<CardScore>> {
        if candidate_card_ids.len() > SCORE_BATCH_MAX {
            return Err(mata_core::MataError::BoundExceeded {
                name: "score_batch_cards",
                limit: SCORE_BATCH_MAX,
            });
        }
        let weights = self.backend.weights();
        let basis = model::feature_basis(weights.d_model());

        let mut card_ids = Vec::with_capacity(candidate_card_ids.len());
        let mut states = Vec::with_capacity(candidate_card_ids.len() * model::state_len(weights));
        let mut elapsed = Vec::with_capacity(candidate_card_ids.len());
        for &card_id in candidate_card_ids {
            let history = CardHistory::load(self.col, card_id)?;
            if !is_studyable(history.card.queue) {
                continue;
            }
            PendingReview::validate(&history, now_epoch_ms)?;
            let state = history.state(self.col, weights, &basis)?;
            card_ids.push(card_id);
            states.extend_from_slice(&state.values);
            elapsed.push(match history.last_review_ms() {
                Some(last) => days_between(last, now_epoch_ms),
                None => 0.0,
            });
        }

        let predictions =
            self.backend
                .predict(StateBatch::Explicit(&states), &elapsed, Head::Instant)?;
        assert_eq!(predictions.len(), card_ids.len());
        let mut ranked: Vec<CardScore> = card_ids
            .iter()
            .zip(&predictions)
            .map(|(&card_id, p)| CardScore::new(card_id, p.retrievability))
            .collect();
        ranked.sort_by(|a, b| {
            a.retrievability
                .total_cmp(&b.retrievability)
                .then(a.card_id.cmp(&b.card_id))
        });
        Ok(ranked)
    }
}

/// Answers a card under `RWKV-Instant`: advances the RWKV state and writes a shadow FSRS
/// `cards.due`/`cards.ivl` so official Anki clients that sync the collection still see a
/// coherent calendar schedule.
pub fn commit_instant_review(
    col: &mut Collection,
    backend: &dyn ComputeBackend,
    fsrs: &FsrsScheduler,
    card_id: i64,
    rating: Rating,
    now_epoch_ms: i64,
) -> MataResult<ReviewOutcome> {
    let history = CardHistory::load(col, card_id)?;
    PendingReview::validate(&history, now_epoch_ms)?;
    let shadow = shadow_fsrs_interval(fsrs, &history, rating, now_epoch_ms)?;

    let weights = backend.weights();
    let basis = model::feature_basis(weights.d_model());
    let base = history.state(col, weights, &basis)?;
    let pending = PendingReview {
        history: &history,
        rating,
        now_epoch_ms,
    };
    let state = pending.advanced_state(weights, &basis, &base);
    pending.commit(col, weights, shadow, &state)
}

fn shadow_fsrs_interval(
    fsrs: &FsrsScheduler,
    history: &CardHistory,
    rating: Rating,
    now_epoch_ms: i64,
) -> MataResult<i64> {
    let mut memory: Option<FsrsMemoryState> = None;
    let mut previous_ms: Option<i64> = None;
    let answers = history
        .events
        .iter()
        .map(|e| (e.grade, e.revlog_id))
        .chain(std::iter::once((rating, now_epoch_ms)));
    let mut interval_days = 1.0;
    for (grade, at_ms) in answers {
        let elapsed = previous_ms.map_or(0.0, |prev| days_between(prev, at_ms));
        let step = fsrs.step(memory, grade, elapsed)?;
        memory = Some(step.memory_state);
        interval_days = step.interval_days;
        previous_ms = Some(at_ms);
    }
    assert!(interval_days >= 1.0 && interval_days.is_finite());
    Ok((interval_days as i64).min(crate::ANKI_IVL_MAX_DAYS))
}
