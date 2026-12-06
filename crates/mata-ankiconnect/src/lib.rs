pub mod dispatcher;
pub mod duplicate;
pub mod error;
pub mod media;
pub mod server;
pub mod types;

/// Standard AnkiConnect default localhost port expected by Yomitan and browser extensions.
pub const ANKICONNECT_DEFAULT_PORT: u16 = 8765;

/// Lowest AnkiConnect JSON-RPC API version supported by Mata.
pub const ANKICONNECT_MIN_VERSION: u32 = 5;

/// Highest AnkiConnect JSON-RPC API version supported by Mata.
pub const ANKICONNECT_API_VERSION: u32 = 6;

/// Maximum HTTP POST body size accepted by AnkiConnect (136 MiB: accommodates
/// 100 MiB base64 media payloads while rejecting 140 MiB oversized bodies).
pub const ANKICONNECT_BODY_BYTES_MAX: usize = 136 * 1024 * 1024;

/// Maximum nesting depth permitted for `multi` batches.
pub const MULTI_DEPTH_MAX: usize = 8;

/// Maximum total sub-actions permitted inside a single `multi` batch tree.
pub const MULTI_ACTIONS_MAX: usize = 1024;

/// Maximum bounded queue capacity for the dedicated owning worker channel.
pub const ANKICONNECT_QUEUE_CAPACITY_MAX: usize = 256;

pub use dispatcher::{
    AnkiConnectConfig, AnkiConnectContext, AnkiConnectDispatcher, GuiHooks, SUPPORTED_ACTIONS,
    SyncTrigger,
};
pub use error::AnkiConnectError;
pub use media::{HttpMediaSourceFetcher, MediaSourceFetcher, MockMediaSourceFetcher};
pub use server::{
    AnkiConnectBackend, AnkiConnectServerConfig, AnkiConnectWorkerHandle, router, serve,
    serve_with_shutdown,
};
pub use types::{
    AnkiConnectRequest, AnkiConnectResponse, CanAddErrorDetail, CardInfoDto, CardTemplateInput,
    CreateModelParams, DuplicateScopeOptionsInput, FieldInfoDto, MediaAttachmentInput, NoteInfoDto,
    NoteInput, NoteOptionsInput, OneOrMany, UpdateNoteInput,
};
