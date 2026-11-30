use mata_core::{MataError, MediaIndexError};
use thiserror::Error;

/// Typed errors produced by the AnkiConnect JSON-RPC dispatcher and HTTP layer.
///
/// Every variant formats into a deterministic, human-readable error message
/// suitable for the `{"result": null, "error": "..."}` AnkiConnect envelope.
#[derive(Debug, Error)]
pub enum AnkiConnectError {
    #[error("{0}")]
    InvalidRequest(String),

    #[error("unsupported API version {0} (supported versions: 5, 6)")]
    UnsupportedVersion(u32),

    #[error("valid api key must be provided")]
    Unauthorized,

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    Duplicate(String),

    #[error("{0}")]
    EmptyNote(String),

    #[error("{0}")]
    InvalidMedia(String),

    /// Upstream would store both names; they are one file on case- or
    /// normalization-insensitive filesystems (macOS, iOS, Windows), so the second write
    /// would silently replace the first's content and media sync would lose one of them.
    #[error(
        "media file name {name:?} differs from existing {existing:?} only by letter case or Unicode normalization"
    )]
    MediaNameCollision { name: String, existing: String },

    #[error("bound exceeded: {name} limit {limit}")]
    BoundExceeded { name: &'static str, limit: usize },

    #[error("sync remote is not configured")]
    SyncNotConfigured,

    #[error("{0}")]
    Storage(String),
}

impl From<MediaIndexError> for AnkiConnectError {
    fn from(err: MediaIndexError) -> Self {
        match err {
            MediaIndexError::NameCollision(collision) => Self::MediaNameCollision {
                name: collision.name,
                existing: collision.existing,
            },
            MediaIndexError::NotNfc { .. } => Self::InvalidMedia(err.to_string()),
            MediaIndexError::Core(core) => core.into(),
        }
    }
}

impl From<MataError> for AnkiConnectError {
    fn from(err: MataError) -> Self {
        match err {
            MataError::InvalidInput(msg) => Self::InvalidRequest(msg),
            MataError::SchemaViolation(msg) => Self::Storage(msg),
            MataError::NotFound(msg) => Self::NotFound(msg),
            MataError::DuplicateNote { .. } => {
                Self::Duplicate("cannot create note because it is a duplicate".to_string())
            }
            MataError::BoundExceeded { name, limit } => Self::BoundExceeded { name, limit },
            MataError::Template(msg) => Self::InvalidRequest(format!("template error: {msg}")),
            MataError::Storage(sql_err) => Self::Storage(sql_err.to_string()),
            MataError::Serialization(json_err) => Self::InvalidRequest(json_err.to_string()),
            MataError::Io(io_err) => Self::Storage(io_err.to_string()),
            MataError::MediaNameCollision(collision) => Self::MediaNameCollision {
                name: collision.name,
                existing: collision.existing,
            },
        }
    }
}
