//! The sync server's backup of this account (`mata_sync::backup`), as Mata servers report
//! it under `/mata/v1/backup-*`. Touches no collection: the backup is the server's, and
//! the apps only show it and pass on a decision.

use std::sync::Arc;

use mata_sync::SyncClient;
use mata_sync::backup::{self, BackupStatusOutcome, Finding};
use mata_sync::client::ClientError;

use crate::error::FfiResult;
use crate::sync::{self, SyncHttpTransport, SyncSettings};

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct BackupCounts {
    pub notes: u64,
    pub cards: u64,
    pub reviews: u64,
}

impl From<backup::Counts> for BackupCounts {
    fn from(c: backup::Counts) -> Self {
        Self {
            notes: c.notes,
            cards: c.cards,
            reviews: c.reviews,
        }
    }
}

/// Why the server holds a snapshot back instead of uploading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum BackupFinding {
    /// The snapshot is empty and the backup is not.
    EmptiesCollection,
    ReviewsLost {
        before: u64,
        after: u64,
    },
    NotesShrank {
        before: u64,
        after: u64,
    },
    CardsShrank {
        before: u64,
        after: u64,
    },
}

impl From<&Finding> for BackupFinding {
    fn from(f: &Finding) -> Self {
        match *f {
            Finding::EmptiesCollection => Self::EmptiesCollection,
            Finding::ReviewsLost { before, after } => Self::ReviewsLost { before, after },
            Finding::NotesShrank { before, after } => Self::NotesShrank { before, after },
            Finding::CardsShrank { before, after } => Self::CardsShrank { before, after },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct BackupDeckShrink {
    pub deck: String,
    pub before: u64,
    /// 0 for a deck that is gone.
    pub after: u64,
}

/// A snapshot waiting for a decision. Pass `snapshot_id` back to [`resolve_backup`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct BlockedBackup {
    pub snapshot_id: String,
    pub snapshot: BackupCounts,
    pub findings: Vec<BackupFinding>,
    pub shrunk_decks: Vec<BackupDeckShrink>,
    pub blocked_at_ms: i64,
}

impl From<backup::BlockedView> for BlockedBackup {
    fn from(b: backup::BlockedView) -> Self {
        Self {
            snapshot_id: b.snapshot_id,
            snapshot: b.snapshot.into(),
            findings: b.findings.iter().map(BackupFinding::from).collect(),
            shrunk_decks: b
                .shrunk_decks
                .into_iter()
                .map(|d| BackupDeckShrink {
                    deck: d.deck,
                    before: d.before,
                    after: d.after,
                })
                .collect(),
            blocked_at_ms: b.blocked_at_ms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum BackupPhase {
    /// The server has no backup account for this user.
    NotConfigured,
    Idle,
    /// Uploads nothing until someone decides.
    NeedsReview {
        blocked: BlockedBackup,
    },
    /// Approved; the server's next run uploads it.
    Approved {
        blocked: BlockedBackup,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct BackupInfo {
    pub phase: BackupPhase,
    /// The backup account (an AnkiWeb login).
    pub backup_user: Option<String>,
    /// What the backup holds, as of the last verified upload.
    pub backup: Option<BackupCounts>,
    pub last_success_ms: Option<i64>,
    pub last_failure: Option<String>,
    pub last_failure_ms: Option<i64>,
    pub next_run_ms: Option<i64>,
    pub running: bool,
}

impl From<backup::BackupStatus> for BackupInfo {
    fn from(s: backup::BackupStatus) -> Self {
        let phase = match s.phase {
            backup::StatusPhase::NotConfigured => BackupPhase::NotConfigured,
            backup::StatusPhase::Idle { .. } => BackupPhase::Idle,
            backup::StatusPhase::Blocked { snapshot } => BackupPhase::NeedsReview {
                blocked: snapshot.into(),
            },
            backup::StatusPhase::Approved { snapshot } => BackupPhase::Approved {
                blocked: snapshot.into(),
            },
        };
        Self {
            phase,
            backup_user: s.backup_user,
            backup: s.backup.map(Into::into),
            last_success_ms: s.last_success_ms,
            last_failure_ms: s.last_failure.as_ref().map(|f| f.at_ms),
            last_failure: s.last_failure.map(|f| f.message),
            next_run_ms: s.next_run_ms,
            running: s.running,
        }
    }
}

// UniFFI passes enum payloads by value; boxing is not an option across the bridge.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum BackupReport {
    /// Not a Mata sync server (AnkiWeb, upstream's server): there is no backup to show.
    Unsupported,
    Status {
        info: BackupInfo,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum BackupResolution {
    /// Replace the backup with the snapshot anyway.
    Upload,
    /// Leave the backup as it is.
    Keep,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum BackupDecision {
    Accepted {
        info: BackupInfo,
    },
    /// The snapshot is no longer the one waiting (a newer one replaced it, or another
    /// device decided first); nothing changed. Show the status again.
    Superseded,
}

fn client(settings: &SyncSettings) -> SyncClient {
    SyncClient::from_host_key(&settings.host_key, sync::client_version())
}

pub(crate) fn status(
    settings: &SyncSettings,
    transport: Option<Arc<dyn SyncHttpTransport>>,
) -> FfiResult<BackupReport> {
    let http = sync::Http::new(transport)?;
    let mut t = sync::Transport::new(
        &http,
        &settings.endpoint,
        None,
        None,
        sync::TraceParent::new(),
    )?;
    match client(settings).backup_status(&mut t) {
        Ok(BackupStatusOutcome::Unsupported) => Ok(BackupReport::Unsupported),
        Ok(BackupStatusOutcome::Status(status)) => Ok(BackupReport::Status {
            info: (*status).into(),
        }),
        Err(err) => Err(sync::map_client_error(err, None, t.failure.take())),
    }
}

pub(crate) fn resolve(
    settings: &SyncSettings,
    snapshot_id: &str,
    resolution: BackupResolution,
    transport: Option<Arc<dyn SyncHttpTransport>>,
) -> FfiResult<BackupDecision> {
    let http = sync::Http::new(transport)?;
    let mut t = sync::Transport::new(
        &http,
        &settings.endpoint,
        None,
        None,
        sync::TraceParent::new(),
    )?;
    let resolution = match resolution {
        BackupResolution::Upload => backup::Resolution::Upload,
        BackupResolution::Keep => backup::Resolution::Keep,
    };
    match client(settings).resolve_backup(&mut t, snapshot_id, resolution) {
        Ok(status) => Ok(BackupDecision::Accepted {
            info: status.into(),
        }),
        Err(ClientError::Http { status: 409, .. }) => Ok(BackupDecision::Superseded),
        Err(err) => Err(sync::map_client_error(err, None, t.failure.take())),
    }
}
