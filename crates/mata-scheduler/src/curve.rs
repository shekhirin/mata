use mata_core::{Collection, MataError, MataResult};

use crate::history::CardHistory;
use crate::model::{self, Head, StateBatch};
use crate::review::{PendingReview, ReviewOutcome};
use crate::{ANKI_IVL_MAX_DAYS, ComputeBackend, Rating, SchedulingMode};

/// `RWKV-Curve`: calendar scheduling that solves the curve head for the day on which
/// predicted recall falls to `retention_target`.
pub struct RwkvCurveScheduler<'a> {
    backend: &'a dyn ComputeBackend,
    retention_target: f32,
    ivl_max_days: Option<i64>,
}

impl<'a> RwkvCurveScheduler<'a> {
    pub fn new(
        backend: &'a dyn ComputeBackend,
        retention_target: f32,
        ivl_max_days: Option<i64>,
    ) -> Self {
        Self {
            backend,
            retention_target,
            ivl_max_days,
        }
    }

    pub fn mode(&self) -> SchedulingMode {
        SchedulingMode::RwkvCurve
    }

    fn validate(&self) -> MataResult<i64> {
        let target = self.retention_target;
        if !target.is_finite() || target <= 0.0 || target >= 1.0 {
            return Err(MataError::InvalidInput(format!(
                "target_retention {target} must be within (0, 1)"
            )));
        }
        let ivl_max = self.ivl_max_days.unwrap_or(ANKI_IVL_MAX_DAYS);
        if !(1..=ANKI_IVL_MAX_DAYS).contains(&ivl_max) {
            return Err(MataError::InvalidInput(format!(
                "max_ivl {ivl_max} must be within 1..={ANKI_IVL_MAX_DAYS}"
            )));
        }
        Ok(ivl_max)
    }

    /// Intervals for all four answers, made non-decreasing in the answer (as Anki's
    /// schedulers do) so a better answer never yields a shorter interval.
    pub fn candidate_intervals(
        &self,
        col: &Collection,
        history: &CardHistory,
        now_epoch_ms: i64,
    ) -> MataResult<[i64; 4]> {
        let ivl_max = self.validate()?;
        PendingReview::validate(history, now_epoch_ms)?;
        let weights = self.backend.weights();
        let basis = model::feature_basis(weights.d_model());
        let base = history.state(col, weights, &basis)?;

        let mut flat = Vec::with_capacity(4 * model::state_len(weights));
        for rating in Rating::ALL {
            let pending = PendingReview {
                history,
                rating,
                now_epoch_ms,
            };
            flat.extend_from_slice(&pending.advanced_state(weights, &basis, &base).values);
        }
        let predictions =
            self.backend
                .predict(StateBatch::Explicit(&flat), &[0.0; 4], Head::Curve)?;
        assert_eq!(predictions.len(), 4);

        let mut ivls = [0_i64; 4];
        let mut floor = 1_i64;
        for (slot, prediction) in ivls.iter_mut().zip(&predictions) {
            let days = prediction.interval_days_for(self.retention_target);
            assert!(days.is_finite() && days >= 0.0);
            // `days` is finite and >= 0, so the saturating float->int cast only caps at ivl_max.
            let rounded = (days.round() as i64).max(floor).min(ivl_max);
            *slot = rounded;
            floor = rounded;
        }
        Ok(ivls)
    }

    pub fn schedule_review(
        &self,
        col: &mut Collection,
        card_id: i64,
        rating: Rating,
        now_epoch_ms: i64,
    ) -> MataResult<ReviewOutcome> {
        let history = CardHistory::load(col, card_id)?;
        let ivls = self.candidate_intervals(col, &history, now_epoch_ms)?;
        let weights = self.backend.weights();
        let basis = model::feature_basis(weights.d_model());
        let base = history.state(col, weights, &basis)?;
        let pending = PendingReview {
            history: &history,
            rating,
            now_epoch_ms,
        };
        let state = pending.advanced_state(weights, &basis, &base);
        pending.commit(col, weights, ivls[rating as usize - 1], &state)
    }
}
