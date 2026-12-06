//! UniFFI bridge exposing Mata's Rust core to the SwiftUI apps (`MataCoreFFI.xcframework`).
//!
//! Every collection operation runs on one dedicated worker thread per collection (see
//! [`worker`]), so Swift may call from any thread and the embedded AnkiConnect server shares
//! the same owner as the UI.

use std::sync::Arc;

mod ankiconnect;
mod audio;
mod backup;
mod clock;
mod collection;
mod error;
pub mod estimate;
mod layer;
pub mod replay;
mod review;
mod scheduling;
#[cfg(feature = "simulation")]
pub mod simulation;
mod sync;
mod types;
mod worker;

pub use ankiconnect::{AnkiConnectGuiCallbacks, AnkiConnectServer, AnkiConnectSettings};
pub use audio::{
    AudioCandidate, AudioHttpFetch, AudioSourceConfig, AudioSourceResult, WordAudioTarget,
    find_word_audio,
};
pub use backup::{
    BackupCounts, BackupDecision, BackupDeckShrink, BackupFinding, BackupInfo, BackupPhase,
    BackupReport, BackupResolution, BlockedBackup,
};
pub use collection::{MataCollection, StudyOverview, StudyStep};
pub use error::MataFfiError;
pub use layer::{
    CardHiddenState, ConflictSubject, ConflictValue, FieldKindInfo, GroupFieldInfo, NoteLinkInfo,
    NoteLinkKind, NoteRevisionInfo, NotetypeFieldInfo, ReviewStepCounts, ScalarKindInfo,
    SyncConflictInfo,
};
pub use review::{IntervalPreview, LeechAction, NextCard, ReviewResult, ReviewSession, UndoInfo};
pub use scheduling::{
    ModelInfo, QueueCounts, QueueKind, QueuedCard, Rating, SchedulerPrepareListener, StudyScope,
};
pub use sync::{
    CollectionSyncOutcome, FeatureSupport, FullSyncDirection, HttpHeader, HttpResponse, LayerSync,
    ServerFeatures, StudyDayInfo, StudyDaysInfo, StudyDaysSync, SyncCancellation,
    SyncHttpTransport, SyncProgress, SyncProgressListener, SyncReport, SyncSettings, SyncStage,
};
pub use types::{
    BrowserSortField, CanAddNoteStatus, CardBrowsePage, CardBrowserRowInfo, CardDetailInfo,
    CardFlag, CardInfo, CardKind, CardQueue, CardTemplateInfo, DeckInfo, DeleteNotesSummary,
    DueKind, FieldValue, FindReplaceSummary, ImportSummary, MataVersions, NewNoteInput,
    NoteBrowsePage, NoteBrowserRowInfo, NoteInfo, NotetypeInfo, PackageKind, RemoveDecksSummary,
    RenderedCard, ReviewLogEntry, SearchMode, SortOrder, VocabRefreshInfo,
};

uniffi::setup_scaffolding!();

/// Protocol and schema versions this build speaks.
#[uniffi::export]
pub fn mata_versions() -> MataVersions {
    MataVersions {
        anki_schema: mata_core::ANKI_SCHEMA_VERSION,
        anki_sync_protocol: mata_sync::ANKI_SYNC_PROTOCOL_VERSION,
        ankiconnect_api: mata_ankiconnect::ANKICONNECT_API_VERSION,
    }
}

/// Kept for existing callers; prefer [`mata_versions`].
#[uniffi::export]
pub fn core_schema_version() -> i64 {
    mata_core::ANKI_SCHEMA_VERSION
}

/// Logs in to a sync server and returns the host key to store (e.g. in the Keychain) and
/// pass in [`SyncSettings`]. `transport` is required for HTTPS servers such as AnkiWeb.
#[uniffi::export]
pub async fn sync_login(
    endpoint: String,
    username: String,
    password: String,
    transport: Option<Arc<dyn SyncHttpTransport>>,
) -> Result<String, MataFfiError> {
    sync::on_thread("mata-sync-login", move || {
        sync::login(&endpoint, &username, &password, transport)
    })
    .await
}

/// Where the sync server's backup of this account stands. Mata servers only; others
/// answer [`BackupReport::Unsupported`]. Touches no collection.
#[uniffi::export]
pub async fn sync_backup_status(
    settings: SyncSettings,
    transport: Option<Arc<dyn SyncHttpTransport>>,
) -> Result<BackupReport, MataFfiError> {
    sync::on_thread("mata-backup-status", move || {
        backup::status(&settings, transport)
    })
    .await
}

/// Decides on the snapshot `snapshot_id` that the server holds for review.
#[uniffi::export]
pub async fn sync_resolve_backup(
    settings: SyncSettings,
    snapshot_id: String,
    resolution: BackupResolution,
    transport: Option<Arc<dyn SyncHttpTransport>>,
) -> Result<BackupDecision, MataFfiError> {
    sync::on_thread("mata-backup-resolve", move || {
        backup::resolve(&settings, &snapshot_id, resolution, transport)
    })
    .await
}

#[cfg(test)]
mod layer_tests;
#[cfg(test)]
mod tests;
