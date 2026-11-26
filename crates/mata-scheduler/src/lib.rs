use mata_core::MataResult;
use serde::{Deserialize, Serialize};

/// Default scheduling mode in Mata is `RwkvInstant` (dynamic GPU-ranked lowest-R queue).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SchedulingMode {
    #[default]
    RwkvInstant,
    RwkvCurve,
    Fsrs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum Rating {
    Again = 1,
    Hard = 2,
    Good = 3,
    Easy = 4,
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
        assert!(
            retrievability.is_finite() && (0.0..=1.0).contains(&retrievability),
            "retrievability must be finite and within [0.0, 1.0]"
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
    fn score_batch(&self, card_ids: &[i64], elapsed_days: &[f32]) -> MataResult<Vec<CardScore>>;
}

/// Pluggable spaced-repetition scheduler (`RwkvScheduler`, `FsrsScheduler`).
pub trait Scheduler {
    fn mode(&self) -> SchedulingMode;
    fn rank_due_cards(&self, candidate_card_ids: &[i64], now_epoch_ms: i64) -> MataResult<Vec<CardScore>>;
}
