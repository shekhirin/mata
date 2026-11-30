use std::io::Read;

use mata_core::{SYNC_CHUNK_BYTES_MAX, SYNC_DB_BYTES_MAX};
use serde::{Deserialize, Serialize};

use crate::ANKI_SYNC_PROTOCOL_VERSION;
use crate::error::{SyncError, SyncResult};

/// HTTP header carrying the JSON-encoded [`SyncHeader`] on every v11 request.
pub const SYNC_HEADER_NAME: &str = "anki-sync";

/// Response header upstream servers set to the uncompressed body length.
pub const ORIGINAL_SIZE_HEADER_NAME: &str = "anki-original-size";

// The header encodes the protocol version as a single byte.
const HEADER_VERSION: u8 = {
    assert!(ANKI_SYNC_PROTOCOL_VERSION <= u8::MAX as u32);
    ANKI_SYNC_PROTOCOL_VERSION as u8
};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

/// The `anki-sync` request header: `{"v": version, "k": host key, "c": client, "s": session}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncHeader {
    #[serde(rename = "v")]
    pub version: u8,
    #[serde(rename = "k", default)]
    pub host_key: String,
    #[serde(rename = "c", default)]
    pub client_version: String,
    #[serde(rename = "s", default)]
    pub session_key: String,
}

impl SyncHeader {
    pub fn new(host_key: &str, client_version: &str, session_key: &str) -> Self {
        Self {
            version: HEADER_VERSION,
            host_key: host_key.to_string(),
            client_version: client_version.to_string(),
            session_key: session_key.to_string(),
        }
    }

    /// Parses and version-checks a raw header value.
    ///
    /// Versions below 11 use the legacy multipart/gzip framing, which Mata does
    /// not implement, so only v11 is accepted.
    pub fn parse(raw: &str) -> SyncResult<Self> {
        let header: Self = serde_json::from_str(raw)
            .map_err(|err| SyncError::BadRequest(format!("bad sync header: {err}")))?;
        if u32::from(header.version) != ANKI_SYNC_PROTOCOL_VERSION {
            return Err(SyncError::BadRequest(format!(
                "unsupported sync version: {}",
                header.version
            )));
        }
        Ok(header)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// Every sync endpoint (`/sync/*` and `/msync/*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SyncEndpoint {
    HostKey,
    Meta,
    Start,
    ApplyGraves,
    ApplyChanges,
    Chunk,
    ApplyChunk,
    SanityCheck2,
    Finish,
    Abort,
    Upload,
    Download,
    MediaBegin,
    MediaChanges,
    MediaUploadChanges,
    MediaDownloadFiles,
    MediaSanity,
    /// Mata's own extension, beside the Anki protocol: exchanges the study days devices
    /// recorded (`mata_core::study_days`). Anki servers answer it 404.
    StudyDays,
    /// Mata's own: the Mata layer exchange (`mata_core::format::exchange`): schema changes
    /// replayed instead of full syncs, and the layer's synced tables. Anki servers answer
    /// it 404.
    Layer,
    /// Mata's own: where the server's backup of this account stands (`backup::BackupStatus`).
    BackupStatus,
    /// Mata's own: a decision on a backup snapshot waiting for approval.
    BackupResolve,
}

impl SyncEndpoint {
    pub const ALL: [Self; 21] = [
        Self::HostKey,
        Self::Meta,
        Self::Start,
        Self::ApplyGraves,
        Self::ApplyChanges,
        Self::Chunk,
        Self::ApplyChunk,
        Self::SanityCheck2,
        Self::Finish,
        Self::Abort,
        Self::Upload,
        Self::Download,
        Self::MediaBegin,
        Self::MediaChanges,
        Self::MediaUploadChanges,
        Self::MediaDownloadFiles,
        Self::MediaSanity,
        Self::StudyDays,
        Self::Layer,
        Self::BackupStatus,
        Self::BackupResolve,
    ];

    /// URL path relative to the server root, e.g. `sync/meta`.
    pub fn path(self) -> &'static str {
        match self {
            Self::HostKey => "sync/hostKey",
            Self::Meta => "sync/meta",
            Self::Start => "sync/start",
            Self::ApplyGraves => "sync/applyGraves",
            Self::ApplyChanges => "sync/applyChanges",
            Self::Chunk => "sync/chunk",
            Self::ApplyChunk => "sync/applyChunk",
            Self::SanityCheck2 => "sync/sanityCheck2",
            Self::Finish => "sync/finish",
            Self::Abort => "sync/abort",
            Self::Upload => "sync/upload",
            Self::Download => "sync/download",
            Self::MediaBegin => "msync/begin",
            Self::MediaChanges => "msync/mediaChanges",
            Self::MediaUploadChanges => "msync/uploadChanges",
            Self::MediaDownloadFiles => "msync/downloadFiles",
            Self::MediaSanity => "msync/mediaSanity",
            Self::StudyDays => "mata/v1/study-days",
            Self::Layer => "mata/v1/layer",
            Self::BackupStatus => "mata/v1/backup-status",
            Self::BackupResolve => "mata/v1/backup-resolve",
        }
    }

    pub fn from_path(path: &str) -> Option<Self> {
        let trimmed = path.trim_start_matches('/');
        Self::ALL.into_iter().find(|e| e.path() == trimmed)
    }

    /// Largest decompressed request body accepted for this endpoint.
    ///
    /// Full collection and media uploads may carry a whole database; every other
    /// message must fit in one sync chunk.
    pub fn body_bytes_max(self) -> usize {
        match self {
            Self::Upload | Self::MediaUploadChanges => SYNC_DB_BYTES_MAX,
            _ => SYNC_CHUNK_BYTES_MAX,
        }
    }

    pub fn is_media(self) -> bool {
        matches!(
            self,
            Self::MediaBegin
                | Self::MediaChanges
                | Self::MediaUploadChanges
                | Self::MediaDownloadFiles
                | Self::MediaSanity
        )
    }
}

/// Decodes a request or response body: zstd frames are decompressed (bounded by
/// `limit`), anything else is taken verbatim.
///
/// Upstream v11 always compresses; raw bodies are tolerated for simple clients,
/// and a raw body that is not valid for the endpoint fails later with 400.
pub fn decode_body(raw: &[u8], limit: usize) -> SyncResult<Vec<u8>> {
    if !raw.starts_with(&ZSTD_MAGIC) {
        if raw.len() > limit {
            return Err(SyncError::PayloadTooLarge { limit });
        }
        return Ok(raw.to_vec());
    }
    let decoder = zstd::stream::read::Decoder::new(raw)
        .map_err(|err| SyncError::BadRequest(format!("decoding zstd body: {err}")))?;
    let mut out = Vec::new();
    // Read one byte past the limit so an oversized body is detected without
    // ever buffering more than `limit + 1` bytes of a decompression bomb.
    let read_cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    decoder
        .take(read_cap)
        .read_to_end(&mut out)
        .map_err(|err| SyncError::BadRequest(format!("decoding zstd body: {err}")))?;
    if out.len() > limit {
        return Err(SyncError::PayloadTooLarge { limit });
    }
    Ok(out)
}

pub fn encode_body(data: &[u8]) -> SyncResult<Vec<u8>> {
    zstd::stream::encode_all(data, zstd::DEFAULT_COMPRESSION_LEVEL)
        .map_err(|err| SyncError::Internal(format!("encoding zstd body: {err}")))
}

/// A framed HTTP-level request: endpoint, header, and the on-the-wire body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRequest {
    pub endpoint: SyncEndpoint,
    /// `None` models a request that arrived without an `anki-sync` header.
    pub header: Option<SyncHeader>,
    pub body: Vec<u8>,
}

/// A framed HTTP-level response. Successful bodies are zstd-compressed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncResponse {
    pub status: u16,
    pub body: Vec<u8>,
    /// Uncompressed length for successful responses (`anki-original-size`).
    pub original_size: Option<usize>,
    /// `Location` of a redirect. AnkiWeb answers `meta` with 308 Permanent Redirect to move
    /// an account to another sync host; transports must hand it back, not follow it.
    pub location: Option<String>,
}

impl SyncResponse {
    pub fn ok(payload: &[u8]) -> Self {
        match encode_body(payload) {
            Ok(body) => Self {
                status: 200,
                body,
                original_size: Some(payload.len()),
                location: None,
            },
            Err(err) => Self::error(&err),
        }
    }

    pub fn ok_json<T: Serialize>(value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(bytes) => Self::ok(&bytes),
            Err(err) => Self::error(&SyncError::Internal(err.to_string())),
        }
    }

    /// Upstream answers errors with a plain-text, uncompressed body.
    pub fn error(err: &SyncError) -> Self {
        Self {
            status: err.status(),
            body: err.to_string().into_bytes(),
            original_size: None,
            location: None,
        }
    }

    pub fn from_result(result: SyncResult<Self>) -> Self {
        result.unwrap_or_else(|err| Self::error(&err))
    }

    /// Decompressed body of a successful response.
    pub fn payload(&self, limit: usize) -> SyncResult<Vec<u8>> {
        decode_body(&self.body, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zstd_roundtrip_and_bomb_bound() -> SyncResult<()> {
        let payload = br#"{"v":11}"#;
        let framed = encode_body(payload)?;
        assert_eq!(decode_body(&framed, 64)?, payload);

        let bomb = encode_body(&vec![0u8; 4096])?;
        assert!(matches!(
            decode_body(&bomb, 1024),
            Err(SyncError::PayloadTooLarge { limit: 1024 })
        ));
        assert!(matches!(
            decode_body(&[0x28, 0xB5, 0x2F, 0xFD, 0, 1, 2], 64),
            Err(SyncError::BadRequest(_))
        ));
        Ok(())
    }

    #[test]
    fn header_rejects_legacy_versions() {
        assert!(SyncHeader::parse(r#"{"v":11,"k":"a","c":"x","s":""}"#).is_ok());
        assert!(SyncHeader::parse(r#"{"v":10,"k":"a","c":"x","s":""}"#).is_err());
        assert!(SyncHeader::parse("{not json").is_err());
    }

    #[test]
    fn endpoint_paths_roundtrip() {
        for e in SyncEndpoint::ALL {
            assert_eq!(SyncEndpoint::from_path(e.path()), Some(e));
        }
        assert_eq!(SyncEndpoint::from_path("sync/nonexistent"), None);
    }
}
