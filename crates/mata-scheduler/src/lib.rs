//! Deterministic spaced-repetition scheduling for Mata.
//!
//! Mata runs `JSchoreels/anki-rwkv` models natively: it loads the reference's export
//! bundles ([`ModelBundle`]), reproduces its feature encoding and forward pass
//! ([`SrsModel`]), replays the collection's canonical review history ([`RwkvEngine`]) and
//! schedules with `RWKV-Instant` (default: lowest predicted recall first) or `RWKV-Curve`
//! (calendar intervals from the forgetting curve). FSRS-5 is the fallback when no model is
//! installed and the source of shadow `due`/`ivl` under RWKV-Instant.
//!
//! [`ComputeBackend`] implementations only batch the query read-out; recurrent state is
//! always advanced by the CPU path so persisted state is identical on every device.

mod bundle;
mod engine;
mod features;
mod fsrs;
mod history;
mod id_rng_table;
mod intervals;
mod math;
mod model;
mod schedule;
#[doc(hidden)]
pub mod synthetic;
mod weights;

pub use bundle::{
    ArchitectureSpec, BUNDLE_FORMAT, BUNDLE_SPEC_VERSION, BundleError, BundleErrorKind,
    BundleSummary, ModelBundle, StreamSpec,
};
pub use engine::{
    CardMemory, CommittedReview, HistoryCursor, QueryCard, QueryRow, RWKV_SCOPE_CARD, RWKV_SCOPE_DECK,
    RWKV_SCOPE_GLOBAL, RWKV_SCOPE_NOTE, RWKV_SCOPE_PRESET, Rebuild, RwkvEngine, SyncOutcome, SyncStart,
};
pub use features::{CARD_TYPE_LEARNING_START, FeatureState, ReviewInput};
pub use fsrs::{
    FSRS_STABILITY_MIN_DAYS, FSRS5_DECAY, FSRS5_DEFAULT_WEIGHTS, FSRS5_FACTOR, FSRS5_WEIGHT_COUNT,
    FsrsMemoryState, FsrsScheduler, FsrsStep,
};
pub use history::{HistoryRow, SchedTiming, canonical_history, card_history, review_inputs};
pub use intervals::{
    S90_TARGET_RETENTION, answer_intervals, interval_days, round_interval, unrounded_interval,
};
pub use mata_core::{MataError, MataResult};
pub use model::{
    FlatModel, LayerState, ModuleState, ReviewCurve, ReviewHeads, STREAM_CARD, STREAM_DECK,
    STREAM_NOTE, STREAM_PRESET, STREAM_USER, SrsModel, StreamStates, TimeState,
};
pub use schedule::{
    ReviewOutcome, SchedulerConfig, query_card, rank_instant, review_card, review_card_fsrs,
};
pub use weights::{WEIGHT_FILE_BYTES_MAX, WeightPrecision};

use serde::{Deserialize, Serialize};

/// Largest batch a single [`ComputeBackend::score`] call accepts (caller policy): one batch
/// covers the largest collections Mata targets (~1M cards) while bounding a GPU dispatch.
pub const SCORE_BATCH_MAX: usize = 1 << 20;

/// Anki's maximum review interval (`deck_config.maxIvl` default and hard ceiling), in days.
pub const ANKI_IVL_MAX_DAYS: u32 = 36_500;

/// Probability clamp the reference applies to the instant head (`prob_clamp`).
pub const PROB_CLAMP: f32 = 1e-5;

/// Scheduling mode; RWKV-Instant is Mata's default.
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

    /// Maps an Anki `revlog.ease`; `0` (manual reschedule) and others are not answers.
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CardScore {
    pub card_id: i64,
    /// RWKV-Instant recall probability (`1 - P(Again)`), clamped to `[1e-5, 1 - 1e-5]`.
    pub retrievability: f32,
}

/// One scored query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryOutput {
    pub card_id: i64,
    /// `1 - P(Again)`, clamped like the reference (`prob_clamp`).
    pub retrievability: f32,
    pub button_probabilities: [f32; 4],
    pub curve: ReviewCurve,
}

/// Batched query scoring (Metal GPU on Apple targets, the CPU reference elsewhere).
pub trait ComputeBackend {
    fn name(&self) -> &'static str;

    /// SHA-256 of the weight file the backend runs.
    fn model_hash(&self) -> &str;

    /// Scores every row; outputs are in row order.
    fn score(&self, rows: &[QueryRow]) -> MataResult<Vec<QueryOutput>>;
}

/// Validates a scoring batch before backend work, so every backend rejects identical inputs
/// with identical errors.
pub fn validate_rows(model: &SrsModel, rows: &[QueryRow]) -> MataResult<()> {
    if rows.len() > SCORE_BATCH_MAX {
        return Err(MataError::BoundExceeded {
            name: "score_batch_cards",
            limit: SCORE_BATCH_MAX,
        });
    }
    let layers = model.module_layers();
    for row in rows {
        if row.features.len() != bundle::CARD_FEATURES
            || row.features.iter().any(|v| !v.is_finite())
        {
            return Err(MataError::InvalidInput(format!(
                "card {}: features must be {} finite values",
                row.card_id,
                bundle::CARD_FEATURES
            )));
        }
        for (stream, state) in row.states.iter().enumerate() {
            if let Some(state) = state {
                let valid_shape = state.layers.len() == layers[stream]
                    && state.layers.iter().all(|l| {
                        l.time.x_shift.len() == bundle::D_MODEL
                            && l.time.matrix.len()
                                == bundle::HEADS * bundle::HEAD_SIZE * bundle::HEAD_SIZE
                            && l.channel_shift.as_ref().is_none_or(|c| c.len() == bundle::D_MODEL)
                    });
                if !valid_shape {
                    return Err(MataError::InvalidInput(format!(
                        "card {}: state of stream {stream} does not match the model",
                        row.card_id
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Pure-Rust reference backend: servers, CI, and the parity oracle for GPU backends.
pub struct CpuBackend {
    model: SrsModel,
    model_hash: String,
}

impl CpuBackend {
    pub fn new(bundle: &ModelBundle) -> MataResult<Self> {
        Ok(Self {
            model: SrsModel::new(bundle)?,
            model_hash: bundle.model_hash().to_string(),
        })
    }

    pub fn model(&self) -> &SrsModel {
        &self.model
    }
}

impl ComputeBackend for CpuBackend {
    fn name(&self) -> &'static str {
        "cpu"
    }

    fn model_hash(&self) -> &str {
        &self.model_hash
    }

    fn score(&self, rows: &[QueryRow]) -> MataResult<Vec<QueryOutput>> {
        validate_rows(&self.model, rows)?;
        rows.iter()
            .map(|row| {
                let states: StreamStates<'_> = std::array::from_fn(|i| row.states[i].as_deref());
                let heads = self.model.review(&row.features, states)?;
                Ok(QueryOutput {
                    card_id: row.card_id,
                    retrievability: heads.retrievability.clamp(PROB_CLAMP, 1.0 - PROB_CLAMP),
                    button_probabilities: heads.button_probabilities,
                    curve: heads.curve,
                })
            })
            .collect()
    }
}
