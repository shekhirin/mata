//! Anki Sync v11 (`/sync/*`) and Media Sync (`/msync/*`): wire framing, the
//! server-side session state machines, and a transport-agnostic client.
//!
//! Everything here is deterministic and sans-IO: time and randomness are
//! injected, and network I/O goes through [`SyncTransport`], so `mata-sim` can
//! drive real client/server code over a fault-injecting in-memory transport.

pub mod auth;
pub mod client;
pub mod collection;
pub mod error;
pub mod framing;
pub mod media;
pub mod memory;
pub mod protocol;
pub mod server;

/// Official Anki Sync protocol version supported by Mata client & server.
pub const ANKI_SYNC_PROTOCOL_VERSION: u32 = 11;

pub use mata_core::{SYNC_CHUNK_BYTES_MAX, SYNC_DB_BYTES_MAX};

pub use auth::{AccountRegistry, RegistrationPolicy};
pub use client::{SyncClient, SyncOutcome, SyncTransport, TransportError};
pub use collection::CollectionSyncServer;
pub use error::{SyncError, SyncResult};
pub use framing::{SyncEndpoint, SyncHeader, SyncRequest, SyncResponse};
pub use media::MediaIndex;
pub use server::{UserContext, UserSyncState};
