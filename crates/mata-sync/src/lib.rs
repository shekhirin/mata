use serde::{Deserialize, Serialize};

/// Official Anki Sync protocol version supported by Mata client & server.
pub const ANKI_SYNC_PROTOCOL_VERSION: u32 = 11;

/// Maximum uncompressed sync chunk payload size (4 MiB).
pub const SYNC_CHUNK_BYTES_MAX: usize = 4 * 1024 * 1024;

/// Lifecycle state machine for an Anki Sync v11 session.
/// Each variant carries only the data valid in that phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncSession {
    Idle,
    Authenticated {
        host_key: String,
    },
    MetaExchanged {
        host_key: String,
        server_usn: i64,
        client_usn: i64,
        server_mod_ms: i64,
        client_mod_ms: i64,
    },
    Chunking {
        host_key: String,
        session_key: String,
        chunks_applied: u32,
    },
    SanityChecking {
        host_key: String,
        session_key: String,
    },
    Finished {
        new_usn: i64,
        synced_mod_ms: i64,
    },
    Aborted {
        reason: String,
    },
}
