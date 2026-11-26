use mata_scheduler::{
    ComputeBackend, Head, MataError, MataResult, Prediction, StateBatch, WeightPackage,
};

/// Placeholder on targets without Metal; construction always fails.
pub struct MetalBackend {
    weights: WeightPackage,
}

impl MetalBackend {
    pub fn new(_weights: WeightPackage) -> MataResult<Self> {
        Err(MataError::NotFound(
            "Metal GPU backend is only available on Apple targets".to_string(),
        ))
    }
}

impl ComputeBackend for MetalBackend {
    fn name(&self) -> &'static str {
        "metal"
    }

    fn weights(&self) -> &WeightPackage {
        &self.weights
    }

    fn predict(
        &self,
        _states: StateBatch<'_>,
        _elapsed_days: &[f32],
        _head: Head,
    ) -> MataResult<Vec<Prediction>> {
        Err(MataError::NotFound(
            "Metal GPU backend is only available on Apple targets".to_string(),
        ))
    }
}
