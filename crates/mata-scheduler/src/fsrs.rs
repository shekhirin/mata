//! FSRS-5 (19 parameters), matching `open-spaced-repetition/fsrs-rs` v5 semantics.

use mata_core::{MataError, MataResult};
use serde::{Deserialize, Serialize};

use crate::Rating;

pub const FSRS5_WEIGHT_COUNT: usize = 19;

pub const FSRS5_DEFAULT_WEIGHTS: [f64; FSRS5_WEIGHT_COUNT] = [
    0.40255, 1.18385, 3.173, 15.69105, 7.1949, 0.5345, 1.4604, 0.0046, 1.54575, 0.1192, 1.01925,
    1.9395, 0.11, 0.29605, 2.2698, 0.2315, 2.9898, 0.51655, 0.6621,
];

pub const FSRS5_DECAY: f64 = -0.5;
/// `0.9^(1/DECAY) − 1`, so that `R(S) = 0.9`.
pub const FSRS5_FACTOR: f64 = 19.0 / 81.0;

/// fsrs-rs `S_MIN`: stability floor keeping the power curve well-defined.
pub const FSRS_STABILITY_MIN_DAYS: f64 = 0.01;

const DIFFICULTY_MIN: f64 = 1.0;
const DIFFICULTY_MAX: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FsrsMemoryState {
    pub stability: f64,
    pub difficulty: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FsrsStep {
    pub memory_state: FsrsMemoryState,
    /// Retrievability at the moment of this review (`1.0` for the first review).
    pub retrievability: f64,
    /// Next interval for `desired_retention`, rounded to whole days and at least one day.
    pub interval_days: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FsrsScheduler {
    weights: [f64; FSRS5_WEIGHT_COUNT],
    desired_retention: f64,
}

impl FsrsScheduler {
    pub fn default_with_retention(desired_retention: f32) -> Self {
        Self {
            weights: FSRS5_DEFAULT_WEIGHTS,
            desired_retention: f64::from(desired_retention),
        }
    }

    pub fn with_weights(weights: &[f32], desired_retention: f32) -> MataResult<Self> {
        if weights.len() != FSRS5_WEIGHT_COUNT {
            return Err(MataError::InvalidInput(format!(
                "FSRS-5 requires {FSRS5_WEIGHT_COUNT} weights, got {}",
                weights.len()
            )));
        }
        let mut out = [0.0_f64; FSRS5_WEIGHT_COUNT];
        for (index, (&w, slot)) in weights.iter().zip(out.iter_mut()).enumerate() {
            if !w.is_finite() {
                return Err(MataError::InvalidInput(format!(
                    "FSRS weight w[{index}] is not finite"
                )));
            }
            *slot = f64::from(w);
        }
        for (index, &s0) in out[..4].iter().enumerate() {
            if s0 <= 0.0 {
                return Err(MataError::InvalidInput(format!(
                    "FSRS initial stability w[{index}] = {s0} must be positive"
                )));
            }
        }
        Ok(Self {
            weights: out,
            desired_retention: f64::from(desired_retention),
        })
    }

    pub fn weights(&self) -> &[f64; FSRS5_WEIGHT_COUNT] {
        &self.weights
    }

    pub fn retrievability(elapsed_days: f64, stability: f64) -> f64 {
        (1.0 + FSRS5_FACTOR * elapsed_days / stability).powf(FSRS5_DECAY)
    }

    pub fn interval_days(&self, stability: f64) -> f64 {
        let raw = stability / FSRS5_FACTOR * (self.desired_retention.powf(1.0 / FSRS5_DECAY) - 1.0);
        raw.round().max(1.0)
    }

    /// Applies one review. `elapsed_days` is ignored for the first review (`state == None`);
    /// `elapsed_days == 0` selects the FSRS-5 same-day stability formula.
    pub fn step(
        &self,
        state: Option<FsrsMemoryState>,
        rating: Rating,
        elapsed_days: f32,
    ) -> MataResult<FsrsStep> {
        let retention = self.desired_retention;
        if !retention.is_finite() || retention <= 0.0 || retention >= 1.0 {
            return Err(MataError::InvalidInput(format!(
                "desired_retention {retention} must be within (0, 1)"
            )));
        }
        if !elapsed_days.is_finite() || elapsed_days < 0.0 {
            return Err(MataError::InvalidInput(format!(
                "elapsed_days {elapsed_days} must be finite and non-negative"
            )));
        }
        let g = f64::from(rating as u8);
        let w = &self.weights;

        let (memory_state, retrievability) = match state {
            None => {
                let stability = w[rating as usize - 1].max(FSRS_STABILITY_MIN_DAYS);
                (
                    FsrsMemoryState {
                        stability,
                        difficulty: self.initial_difficulty(g),
                    },
                    1.0,
                )
            }
            Some(prev) => {
                if !prev.stability.is_finite() || prev.stability <= 0.0 {
                    return Err(MataError::InvalidInput(format!(
                        "memory state stability {} must be positive",
                        prev.stability
                    )));
                }
                let t = f64::from(elapsed_days);
                let r = Self::retrievability(t, prev.stability);
                let stability = self
                    .next_stability(prev, rating, t, r)
                    .max(FSRS_STABILITY_MIN_DAYS);
                let difficulty = self.next_difficulty(prev.difficulty, g);
                (
                    FsrsMemoryState {
                        stability,
                        difficulty,
                    },
                    r,
                )
            }
        };

        assert!(memory_state.stability.is_finite());
        assert!(memory_state.stability >= FSRS_STABILITY_MIN_DAYS);
        assert!((DIFFICULTY_MIN..=DIFFICULTY_MAX).contains(&memory_state.difficulty));
        Ok(FsrsStep {
            memory_state,
            retrievability,
            interval_days: self.interval_days(memory_state.stability),
        })
    }

    fn initial_difficulty(&self, g: f64) -> f64 {
        let w = &self.weights;
        (w[4] - (w[5] * (g - 1.0)).exp() + 1.0).clamp(DIFFICULTY_MIN, DIFFICULTY_MAX)
    }

    fn next_difficulty(&self, d: f64, g: f64) -> f64 {
        let w = &self.weights;
        let damped = d - w[6] * (g - 3.0) * (10.0 - d) / 9.0;
        let reverted = w[7] * self.initial_difficulty(4.0) + (1.0 - w[7]) * damped;
        reverted.clamp(DIFFICULTY_MIN, DIFFICULTY_MAX)
    }

    fn next_stability(&self, prev: FsrsMemoryState, rating: Rating, t: f64, r: f64) -> f64 {
        let w = &self.weights;
        let s = prev.stability;
        let d = prev.difficulty;
        if t <= 0.0 {
            return s * (w[17] * (f64::from(rating as u8) - 3.0 + w[18])).exp();
        }
        match rating {
            Rating::Again => {
                let forget = w[11]
                    * d.powf(-w[12])
                    * ((s + 1.0).powf(w[13]) - 1.0)
                    * (w[14] * (1.0 - r)).exp();
                forget.min(s)
            }
            Rating::Hard | Rating::Good | Rating::Easy => {
                let hard_penalty = if rating == Rating::Hard { w[15] } else { 1.0 };
                let easy_bonus = if rating == Rating::Easy { w[16] } else { 1.0 };
                let growth = w[8].exp()
                    * (11.0 - d)
                    * s.powf(-w[9])
                    * ((w[10] * (1.0 - r)).exp() - 1.0)
                    * hard_penalty
                    * easy_bonus;
                s * (1.0 + growth)
            }
        }
    }
}
