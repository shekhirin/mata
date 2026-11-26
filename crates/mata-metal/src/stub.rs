use mata_scheduler::{ComputeBackend, MataError, MataResult, ModelBundle, QueryOutput, QueryRow};

/// Placeholder on targets without Metal; construction always fails.
pub struct MetalBackend {
    model_hash: String,
}

fn unavailable() -> MataError {
    MataError::NotFound("Metal GPU backend is only available on Apple targets".to_string())
}

impl MetalBackend {
    pub fn new(_bundle: &ModelBundle) -> MataResult<Self> {
        Err(unavailable())
    }
}

impl ComputeBackend for MetalBackend {
    fn name(&self) -> &'static str {
        "metal"
    }

    fn model_hash(&self) -> &str {
        &self.model_hash
    }

    fn score(&self, _rows: &[QueryRow]) -> MataResult<Vec<QueryOutput>> {
        Err(unavailable())
    }
}
