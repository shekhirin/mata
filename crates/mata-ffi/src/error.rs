use mata_core::MataError;

/// Errors surfaced to Swift as `MataFfiError` cases with a human-readable `message`.
///
/// Variants mirror the categories a client can act on (fix input, refresh, retry, report);
/// storage internals (SQLite, serde, protobuf) are collapsed into `Storage` because Swift
/// cannot recover from them differently.
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum MataFfiError {
    #[error("invalid input: {message}")]
    InvalidInput { message: String },
    #[error("not found: {message}")]
    NotFound { message: String },
    #[error("duplicate: {message}")]
    Duplicate { message: String },
    #[error("bound exceeded: {message}")]
    BoundExceeded { message: String },
    #[error("template error: {message}")]
    Template { message: String },
    #[error("storage error: {message}")]
    Storage { message: String },
    #[error("io error: {message}")]
    Io { message: String },
    /// The collection worker or AnkiConnect server has stopped (or panicked).
    #[error("unavailable: {message}")]
    Unavailable { message: String },
    /// The capability exists in the API but is not implemented yet (e.g. sync before M4).
    #[error("unsupported: {message}")]
    Unsupported { message: String },
}

impl MataFfiError {
    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::InvalidInput {
            message: message.into(),
        }
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound {
            message: message.into(),
        }
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::Unavailable {
            message: message.into(),
        }
    }
}

impl From<MataError> for MataFfiError {
    fn from(err: MataError) -> Self {
        let message = err.to_string();
        match err {
            MataError::InvalidInput(_) | MataError::SchemaViolation(_) => {
                Self::InvalidInput { message }
            }
            MataError::NotFound(_) => Self::NotFound { message },
            MataError::DuplicateNote { .. } => Self::Duplicate { message },
            MataError::BoundExceeded { .. } => Self::BoundExceeded { message },
            MataError::Template(_) => Self::Template { message },
            MataError::Storage(_) | MataError::Serialization(_) => Self::Storage { message },
            MataError::Io(_) => Self::Io { message },
        }
    }
}

impl From<std::io::Error> for MataFfiError {
    fn from(err: std::io::Error) -> Self {
        Self::Io {
            message: err.to_string(),
        }
    }
}

pub type FfiResult<T> = Result<T, MataFfiError>;
