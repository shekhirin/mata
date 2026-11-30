use thiserror::Error;

use crate::format::media::{MediaIndexError, MediaNameCollision};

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

    /// A media name that case- or normalization-insensitive filesystems store as an
    /// existing file; see [`crate::format::media`].
    #[error(
        "media file name {:?} differs from existing {:?} only by letter case or Unicode normalization",
        .0.name, .0.existing
    )]
    MediaNameCollision(MediaNameCollision),
}

impl From<MediaIndexError> for MataError {
    fn from(err: MediaIndexError) -> Self {
        match err {
            MediaIndexError::NameCollision(collision) => Self::MediaNameCollision(collision),
            MediaIndexError::NotNfc { .. } => Self::InvalidInput(err.to_string()),
            MediaIndexError::Core(core) => core,
        }
    }
}
