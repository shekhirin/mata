//! Anki Sync v11 surface. Types only for now: the client lands with M4 (`mata-sync`).

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SyncSettings {
    /// Sync server base URL (AnkiWeb, `anki-sync-server`, or `mata-server`).
    pub endpoint: String,
    pub username: String,
    pub password: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum SyncStage {
    Connecting,
    Changes,
    FullUpload,
    FullDownload,
    Media,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct SyncProgress {
    pub stage: SyncStage,
    pub completed: u64,
    /// `None` while the total is unknown (e.g. before the server reports chunk counts).
    pub total: Option<u64>,
}

/// Progress updates during `MataCollection::sync`, delivered on a background thread.
#[uniffi::export(with_foreign)]
pub trait SyncProgressListener: Send + Sync {
    fn on_progress(&self, progress: SyncProgress);
}
