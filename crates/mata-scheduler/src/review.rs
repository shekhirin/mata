use mata_core::{Collection, MataError, MataResult, ReviewCommit, RwkvStateRecord};
use serde::{Deserialize, Serialize};

use crate::Rating;
use crate::history::{CardHistory, RWKV_SCOPE_CARD, today_day};
use crate::model::{self, RecurrentState, Scratch};
use crate::weights::WeightPackage;

/// Anki `revlog.type` values written by Mata reviews.
const REVLOG_TYPE_LEARN: i64 = 0;
const REVLOG_TYPE_REVIEW: i64 = 1;
const CARD_TYPE_NEW: i64 = 0;
const CARD_TYPE_REVIEW: i64 = 2;
const QUEUE_REVIEW: i64 = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewOutcome {
    pub card_id: i64,
    pub rating: Rating,
    pub ivl: i64,
    pub due: i64,
    pub revlog_id: i64,
}

/// A review about to be committed: the history it extends and the answer.
pub(crate) struct PendingReview<'a> {
    pub history: &'a CardHistory,
    pub rating: Rating,
    pub now_epoch_ms: i64,
}

impl PendingReview<'_> {
    pub fn validate(history: &CardHistory, now_epoch_ms: i64) -> MataResult<()> {
        if let Some(last) = history.last_review_ms()
            && now_epoch_ms < last
        {
            return Err(MataError::InvalidInput(format!(
                "now_epoch_ms {now_epoch_ms} precedes the card's last review {last}"
            )));
        }
        Ok(())
    }

    /// State after appending this review to `base` (the state after all recorded reviews).
    pub fn advanced_state(
        &self,
        weights: &WeightPackage,
        basis: &[f32],
        base: &RecurrentState,
    ) -> RecurrentState {
        let token =
            self.history
                .token_at(self.history.events.len(), self.rating, self.now_epoch_ms, 0);
        let mut state = base.clone();
        let mut scratch = Scratch::new(weights);
        model::step(weights, basis, &mut state.values, &token, &mut scratch);
        state
    }

    /// Writes `cards`, `revlog` and the new recurrent state atomically (with an undo checkpoint).
    pub fn commit(
        &self,
        col: &mut Collection,
        weights: &WeightPackage,
        ivl: i64,
        state: &RecurrentState,
    ) -> MataResult<ReviewOutcome> {
        assert!(ivl >= 1, "review interval must be at least one day");
        let card = &self.history.card;
        let due = today_day(col, self.now_epoch_ms)? + ivl;
        let lapsed = self.rating == Rating::Again && card.card_type == CARD_TYPE_REVIEW;
        let review = ReviewCommit {
            card_id: card.id,
            now_epoch_ms: self.now_epoch_ms,
            ease: self.rating.ease(),
            rev_type: if card.card_type == CARD_TYPE_NEW {
                REVLOG_TYPE_LEARN
            } else {
                REVLOG_TYPE_REVIEW
            },
            // The answer time is unknown to the scheduler; replay uses the same value.
            time_ms: 0,
            next_card_type: CARD_TYPE_REVIEW,
            next_queue: QUEUE_REVIEW,
            next_due: due,
            next_ivl: ivl,
            next_factor: card.factor,
            next_reps: card.reps + 1,
            next_lapses: card.lapses + i64::from(lapsed),
            next_left: 0,
        };
        // `last_revlog_id` assumes the revlog id equals `now`; if the id generator has to
        // bump it, the cache misses on next load and the state is rebuilt from revlog.
        let record = RwkvStateRecord {
            scope_kind: RWKV_SCOPE_CARD,
            scope_id: card.id,
            model_hash: weights.model_hash().to_string(),
            last_revlog_id: self.now_epoch_ms,
            state_blob: model::encode_state(weights, state),
        };
        let revlog = col.commit_review(review, Some(&record))?;
        assert_eq!(revlog.card_id, card.id);
        Ok(ReviewOutcome {
            card_id: card.id,
            rating: self.rating,
            ivl,
            due,
            revlog_id: revlog.id,
        })
    }
}
