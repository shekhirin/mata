use mata_core::MataError;
use thiserror::Error;

/// Typed failures of the Sync v11 / Media Sync protocol, each mapping onto the
/// HTTP status code upstream Anki clients expect.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error("bad request: {0}")]
    BadRequest(String),

    /// No host key was presented at all.
    #[error("missing host key")]
    Unauthorized,

    /// Credentials or host key were presented but are not valid.
    #[error("invalid credentials")]
    Forbidden,

    /// The request does not fit the current session phase (upstream uses 409).
    #[error("conflict: {0}")]
    Conflict(String),

    #[error("payload exceeds {limit} bytes")]
    PayloadTooLarge { limit: usize },

    #[error("not found: {0}")]
    NotFound(String),

    /// Upstream answers an unsupported sync version with 501, which old
    /// clients turn into an "upgrade required" message.
    #[error("not implemented: {0}")]
    NotImplemented(String),

    #[error("internal error: {0}")]
    Internal(String),
}

pub type SyncResult<T> = Result<T, SyncError>;

impl SyncError {
    pub fn status(&self) -> u16 {
        match self {
            Self::BadRequest(_) => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound(_) => 404,
            Self::Conflict(_) => 409,
            Self::PayloadTooLarge { .. } => 413,
            Self::Internal(_) => 500,
            Self::NotImplemented(_) => 501,
        }
    }

    /// Classifies a core failure raised while applying peer-supplied data.
    ///
    /// Upstream answers such failures with HTTP 400 so the client knows a
    /// database check plus full sync is required; storage errors here are
    /// almost always referential problems in the peer's data, not server faults.
    pub fn from_peer_data(err: MataError) -> Self {
        match err {
            MataError::BoundExceeded { limit, .. } => Self::PayloadTooLarge { limit },
            other => Self::BadRequest(other.to_string()),
        }
    }
}

impl From<MataError> for SyncError {
    fn from(err: MataError) -> Self {
        match err {
            MataError::BoundExceeded { limit, .. } => Self::PayloadTooLarge { limit },
            MataError::Storage(e) => Self::Internal(e.to_string()),
            MataError::Io(e) => Self::Internal(e.to_string()),
            other => Self::BadRequest(other.to_string()),
        }
    }
}

impl From<rusqlite::Error> for SyncError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Internal(err.to_string())
    }
}

impl From<serde_json::Error> for SyncError {
    fn from(err: serde_json::Error) -> Self {
        Self::BadRequest(format!("invalid json: {err}"))
    }
}
