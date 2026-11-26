//! Deterministic spaced-repetition scheduling for Mata: `JSchoreels/anki-rwkv`-style RWKV
//! models (`RWKV-Instant` default, `RWKV-Curve`) plus the FSRS-5 fallback.
//!
//! The recurrent state is always advanced by the canonical pure-Rust math in [`model`], so
//! state blobs persisted in `mata_state.db` are bit-identical across devices and backends.
//! [`ComputeBackend`] implementations (CPU here, Metal in `mata-metal`) only accelerate the
//! batched read-out (query forward pass + head + forgetting curve).

mod cpu;
mod curve;
mod fsrs;
mod history;
mod instant;
pub mod model;
mod review;
mod weights;

pub use cpu::{CpuBackend, validate_states};
pub use curve::RwkvCurveScheduler;
pub use fsrs::{
    FSRS_STABILITY_MIN_DAYS, FSRS5_DECAY, FSRS5_DEFAULT_WEIGHTS, FSRS5_FACTOR, FSRS5_WEIGHT_COUNT,
    FsrsMemoryState, FsrsScheduler, FsrsStep,
};
pub use history::{RWKV_SCOPE_CARD, RWKV_SCOPE_CARD_LEGACY};
pub use instant::{RwkvInstantScheduler, commit_instant_review};
pub use mata_core::{MataError, MataResult};
pub use model::{Head, Prediction, RecurrentState, StateBatch};
pub use review::ReviewOutcome;
pub use weights::{
    D_MODEL_MAX, LayerWeights, N_LAYER_MAX, T24_RANK_MAX, WEIGHT_PACKAGE_BYTES_MAX, WeightMatrix,
    WeightPackage, WeightSummary,
};

use serde::{Deserialize, Serialize};

/// Largest batch a single `ComputeBackend` call accepts (caller policy). One batch covers the
/// largest collections Mata targets (~1M cards); bigger requests must be chunked by the caller
/// so a single GPU command buffer stays well inside the platform GPU watchdog window.
pub const SCORE_BATCH_MAX: usize = 1 << 20;

/// Anki's maximum review interval (`deck_config.maxIvl` default and hard ceiling), in days.
pub const ANKI_IVL_MAX_DAYS: i64 = 36_500;

/// Default scheduling mode in Mata is `RwkvInstant` (dynamic GPU-ranked lowest-R queue).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SchedulingMode {
    #[default]
    RwkvInstant,
    RwkvCurve,
    Fsrs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum Rating {
    Again = 1,
    Hard = 2,
    Good = 3,
    Easy = 4,
}

impl Rating {
    pub const ALL: [Rating; 4] = [Rating::Again, Rating::Hard, Rating::Good, Rating::Easy];

    /// Maps an Anki `revlog.ease` value; `0` (manual reschedule) and out-of-range values are
    /// not answers and yield `None`.
    pub fn from_ease(ease: i64) -> Option<Rating> {
        match ease {
            1 => Some(Rating::Again),
            2 => Some(Rating::Hard),
            3 => Some(Rating::Good),
            4 => Some(Rating::Easy),
            _ => None,
        }
    }

    pub fn ease(self) -> i64 {
        i64::from(self as u8)
    }
}

/// Supported `JSchoreels/anki-rwkv` binary weight formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WeightFormat {
    F32,
    Int8,
    T24,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardScore {
    pub card_id: i64,
    /// Predicted probability of recall at the queried timestamp, strictly in `[0.0, 1.0]`.
    pub retrievability: f32,
}

impl CardScore {
    pub fn new(card_id: i64, retrievability: f32) -> Self {
        assert!(retrievability.is_finite(), "retrievability must be finite");
        assert!(
            (0.0..=1.0).contains(&retrievability),
            "retrievability must be within [0.0, 1.0]"
        );
        Self {
            card_id,
            retrievability,
        }
    }
}

/// Pluggable compute backend (Metal GPU on Apple targets, pure-Rust CPU fallback on server/CI).
pub trait ComputeBackend {
    fn name(&self) -> &'static str;

    fn weights(&self) -> &WeightPackage;

    /// Runs the query forward pass from each state, evaluates `head`, and returns the
    /// forgetting-curve parameters plus `R(elapsed_days)` per card.
    fn predict(
        &self,
        states: StateBatch<'_>,
        elapsed_days: &[f32],
        head: Head,
    ) -> MataResult<Vec<Prediction>>;

    /// Scores cards without review history (cold-start zero state) with the `RWKV-Instant` head.
    fn score_batch(&self, card_ids: &[i64], elapsed_days: &[f32]) -> MataResult<Vec<CardScore>> {
        validate_batch(card_ids.len(), elapsed_days)?;
        let predictions = self.predict(StateBatch::Zero, elapsed_days, Head::Instant)?;
        assert_eq!(
            predictions.len(),
            card_ids.len(),
            "backend returned wrong batch length"
        );
        Ok(card_ids
            .iter()
            .zip(&predictions)
            .map(|(&card_id, p)| CardScore::new(card_id, p.retrievability))
            .collect())
    }
}

/// Pluggable spaced-repetition scheduler (`RwkvInstantScheduler`, `RwkvCurveScheduler`).
pub trait Scheduler {
    fn mode(&self) -> SchedulingMode;
    fn rank_due_cards(
        &self,
        candidate_card_ids: &[i64],
        now_epoch_ms: i64,
    ) -> MataResult<Vec<CardScore>>;
}

/// Validates a scoring batch before any backend work: shared by every `ComputeBackend` so CPU
/// and GPU reject identical inputs with identical errors.
pub fn validate_batch(card_count: usize, elapsed_days: &[f32]) -> MataResult<()> {
    if card_count != elapsed_days.len() {
        return Err(MataError::InvalidInput(format!(
            "batch length mismatch: {card_count} cards but {} elapsed_days",
            elapsed_days.len()
        )));
    }
    if card_count > SCORE_BATCH_MAX {
        return Err(MataError::BoundExceeded {
            name: "score_batch_cards",
            limit: SCORE_BATCH_MAX,
        });
    }
    validate_elapsed_days(elapsed_days)
}

pub(crate) fn validate_elapsed_days(elapsed_days: &[f32]) -> MataResult<()> {
    for (index, &days) in elapsed_days.iter().enumerate() {
        if !days.is_finite() {
            return Err(MataError::InvalidInput(format!(
                "elapsed_days[{index}] is not finite"
            )));
        }
        if days < 0.0 {
            return Err(MataError::InvalidInput(format!(
                "elapsed_days[{index}] = {days} is negative"
            )));
        }
    }
    Ok(())
}
