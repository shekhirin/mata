//! Anki Sync v11 (`/sync/*`) and Media Sync (`/msync/*`), plus Mata's own `/mata/v1/*`
//! extension: wire framing, the server-side session state machines, a
//! transport-agnostic client, and one-way backup to another sync server.
//!
//! Everything here is deterministic and sans-IO: time and randomness are
//! injected, and network I/O goes through [`SyncTransport`], so `mata-sim` can
//! drive real client/server code over a fault-injecting in-memory transport.

pub mod auth;
pub mod backup;
pub mod client;
pub mod collection;
pub mod error;
pub mod framing;
pub mod media;
pub mod memory;
pub mod protocol;
pub mod server;
pub mod wire;

/// Official Anki Sync protocol version supported by Mata client & server.
pub const ANKI_SYNC_PROTOCOL_VERSION: u32 = 11;

/// Upstream Anki release whose Sync v11 wire shapes Mata's client matches (verified
/// against rslib at that version). AnkiWeb gates clients on the version in the
/// client-version strings, so this is what Mata reports there; Mata's own identity
/// travels in the build-hash slot (see `ClientVersion::upstream`).
pub const UPSTREAM_ANKI_VERSION: &str = "26.08.1";

pub use mata_core::{SYNC_CHUNK_BYTES_MAX, SYNC_DB_BYTES_MAX};

pub use auth::AccountRegistry;
pub use client::{
    ClientVersion, LayerOutcome, MediaProgress, MirrorMediaState, ReplayCheckpointsOutcome,
    StudyDaysOutcome, SyncClient, SyncOutcome, SyncTransport, TransportError,
};
pub use collection::CollectionSyncServer;
pub use error::{SyncError, SyncResult};
pub use framing::{SyncEndpoint, SyncHeader, SyncRequest, SyncResponse};
pub use media::MediaIndex;
pub use server::{UserContext, UserSyncState};
