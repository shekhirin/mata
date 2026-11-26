use thiserror::Error;

pub type MataResult<T> = Result<T, MataError>;

#[derive(Debug, Error)]
pub enum MataError {
    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("schema violation: {0}")]
    SchemaViolation(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("duplicate note in deck {deck_id}: field checksum {checksum}")]
    DuplicateNote { deck_id: i64, checksum: i64 },

    #[error("bound exceeded: {name} limit {limit}")]
    BoundExceeded { name: &'static str, limit: usize },

    #[error("template error: {0}")]
    Template(String),

    #[error("storage error: {0}")]
    Storage(#[from] rusqlite::Error),

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}
