use mata_core::{MataError, MataResult};

use crate::model::{self, Head, Prediction, Scratch, StateBatch};
use crate::weights::WeightPackage;
use crate::{ComputeBackend, SCORE_BATCH_MAX, validate_elapsed_days};

/// Pure-Rust reference backend (servers, CI, and the parity oracle for GPU backends).
pub struct CpuBackend {
    weights: WeightPackage,
    basis: Vec<f32>,
}

impl CpuBackend {
    pub fn new(weights: WeightPackage) -> Self {
        let basis = model::feature_basis(weights.d_model());
        Self { weights, basis }
    }

    pub fn basis(&self) -> &[f32] {
        &self.basis
    }
}

/// Checks an explicit-state batch shape; shared with GPU backends.
pub fn validate_states(
    weights: &WeightPackage,
    states: StateBatch<'_>,
    cards: usize,
) -> MataResult<()> {
    if cards > SCORE_BATCH_MAX {
        return Err(MataError::BoundExceeded {
            name: "score_batch_cards",
            limit: SCORE_BATCH_MAX,
        });
    }
    if let StateBatch::Explicit(values) = states {
        let expected = cards * model::state_len(weights);
        if values.len() != expected {
            return Err(MataError::InvalidInput(format!(
                "state batch has {} floats, expected {expected}",
                values.len()
            )));
        }
    }
    Ok(())
}

impl ComputeBackend for CpuBackend {
    fn name(&self) -> &'static str {
        "cpu"
    }

    fn weights(&self) -> &WeightPackage {
        &self.weights
    }

    fn predict(
        &self,
        states: StateBatch<'_>,
        elapsed_days: &[f32],
        head: Head,
    ) -> MataResult<Vec<Prediction>> {
        validate_states(&self.weights, states, elapsed_days.len())?;
        validate_elapsed_days(elapsed_days)?;

        let len = model::state_len(&self.weights);
        let zero = vec![0.0_f32; len];
        let mut query_state = vec![0.0_f32; len];
        let mut scratch = Scratch::new(&self.weights);
        let mut out = Vec::with_capacity(elapsed_days.len());
        for (index, &elapsed) in elapsed_days.iter().enumerate() {
            let state = match states {
                StateBatch::Zero => &zero[..],
                StateBatch::Explicit(values) => &values[index * len..(index + 1) * len],
            };
            out.push(model::predict_one(
                &self.weights,
                &self.basis,
                state,
                elapsed,
                head,
                &mut query_state,
                &mut scratch,
            ));
        }
        Ok(out)
    }
}
