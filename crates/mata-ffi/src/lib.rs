//! UniFFI bridge exposing Mata's Rust core to the SwiftUI apps (`MataCoreFFI.xcframework`).
//!
//! Every collection operation runs on one dedicated worker thread per collection (see
//! [`worker`]), so Swift may call from any thread and the embedded AnkiConnect server shares
//! the same owner as the UI.

mod ankiconnect;
mod clock;
mod collection;
mod error;
mod review;
mod sync;
mod types;
mod worker;

pub use ankiconnect::{AnkiConnectGuiCallbacks, AnkiConnectServer, AnkiConnectSettings};
pub use collection::MataCollection;
pub use error::MataFfiError;
pub use review::{IntervalPreview, Rating, ReviewResult, ReviewSession, SchedulerKind, UndoInfo};
pub use sync::{SyncProgress, SyncProgressListener, SyncSettings, SyncStage};
pub use types::{
    CardInfo, CardKind, CardQueue, CardTemplateInfo, DeckInfo, DeleteNotesSummary, FieldValue,
    ImportSummary, MataVersions, NewNoteInput, NoteInfo, NotetypeInfo, PackageKind, RenderedCard,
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

#[cfg(test)]
mod tests;
