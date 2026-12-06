use std::io::{Read, Write};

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
///
/// Every field is required, as in upstream's `SyncHeader`: its server answers a header
/// missing one with 400 before any route runs, and every client sends all four (empty
/// strings where it has nothing, as `hostKey` before login).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncHeader {
    #[serde(rename = "v")]
    pub version: u8,
    #[serde(rename = "k")]
    pub host_key: String,
    #[serde(rename = "c")]
    pub client_version: String,
    #[serde(rename = "s")]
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
    /// Mata's own: the study counts devices recorded after their answers
    /// (`mata_core::replay_check`), for the server to replay against.
    ReplayCheckpoints,
}

impl SyncEndpoint {
    pub const ALL: [Self; 22] = [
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
        Self::ReplayCheckpoints,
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
            Self::ReplayCheckpoints => "mata/v1/replay-checkpoints",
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

/// [`decode_body`] as a stream: copies the decoded body of `raw` into `out` and returns
/// its length, holding no more than the decoder's window in memory. A full upload is
/// spooled this way instead of being buffered whole.
///
/// A [`SyncError`] that `raw` reports through `std::io::Error::other` (the transport
/// gave up, or the encoded body passed its own bound) is returned as is.
pub fn spool_body(raw: impl Read, out: &mut impl Write, limit: usize) -> SyncResult<u64> {
    let mut raw = raw;
    let mut magic = [0u8; ZSTD_MAGIC.len()];
    let mut seen = 0;
    // A short read only says that much has arrived, so keep reading to tell a zstd
    // frame from a raw body.
    while seen < magic.len() {
        let n = raw
            .read(&mut magic[seen..])
            .map_err(|err| spool_error("reading body", err))?;
        if n == 0 {
            break;
        }
        seen += n;
    }
    let read_cap = u64::try_from(limit)
        .map_err(|_| SyncError::Internal(format!("body limit {limit} does not fit in u64")))?
        .saturating_add(1);
    let body = std::io::Cursor::new(&magic[..seen]).chain(raw);
    let copied = if magic[..seen] == ZSTD_MAGIC {
        let decoder = zstd::stream::read::Decoder::new(body)
            .map_err(|err| SyncError::BadRequest(format!("decoding zstd body: {err}")))?;
        copy_spooled(decoder.take(read_cap), out, "decoding zstd body")?
    } else {
        copy_spooled(body.take(read_cap), out, "reading body")?
    };
    if copied > read_cap.saturating_sub(1) {
        return Err(SyncError::PayloadTooLarge { limit });
    }
    out.flush()
        .map_err(|err| SyncError::Internal(format!("spooling body: {err}")))?;
    Ok(copied)
}

/// Copies like `std::io::copy`, telling read failures (the peer's) from write failures
/// (the spool's, a server fault).
fn copy_spooled(mut from: impl Read, out: &mut impl Write, reading: &str) -> SyncResult<u64> {
    let mut buf = vec![0u8; zstd::zstd_safe::DCtx::out_size()];
    let mut total: u64 = 0;
    loop {
        let n = match from.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(spool_error(reading, err)),
        };
        let chunk = buf
            .get(..n)
            .ok_or_else(|| SyncError::Internal("reader overran its buffer".to_string()))?;
        out.write_all(chunk)
            .map_err(|err| SyncError::Internal(format!("spooling body: {err}")))?;
        total =
            total.saturating_add(u64::try_from(n).map_err(|e| SyncError::Internal(e.to_string()))?);
    }
}

fn spool_error(what: &str, err: std::io::Error) -> SyncError {
    if err.get_ref().is_some_and(|inner| inner.is::<SyncError>()) {
        return match err.into_inner().map(|inner| inner.downcast::<SyncError>()) {
            Some(Ok(sync)) => *sync,
            _ => SyncError::Internal(format!("{what}: lost the transport's error")),
        };
    }
    SyncError::BadRequest(format!("{what}: {err}"))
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

    /// Hands out at most `step` bytes per read, then fails with `then` if given.
    struct Trickle<'a> {
        data: &'a [u8],
        step: usize,
        then: Option<SyncError>,
    }

    impl Read for Trickle<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.data.is_empty() {
                return match self.then.take() {
                    Some(err) => Err(std::io::Error::other(err)),
                    None => Ok(0),
                };
            }
            let n = self.step.min(buf.len()).min(self.data.len());
            let (head, rest) = self.data.split_at(n);
            buf[..n].copy_from_slice(head);
            self.data = rest;
            Ok(n)
        }
    }

    #[test]
    fn spooled_bodies_match_decoded_bodies_and_their_bounds() -> SyncResult<()> {
        let payload: Vec<u8> = (0..100_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let framed = encode_body(&payload)?;
        for raw in [&framed[..], &payload[..]] {
            // One byte per read splits the zstd magic, which must still be recognized.
            for step in [1, 3, raw.len()] {
                let mut out = Vec::new();
                let len = spool_body(
                    Trickle {
                        data: raw,
                        step,
                        then: None,
                    },
                    &mut out,
                    payload.len(),
                )?;
                assert_eq!(
                    len,
                    u64::try_from(payload.len()).map_err(|e| SyncError::Internal(e.to_string()))?
                );
                assert_eq!(out, decode_body(raw, payload.len())?);
            }
            let mut out = Vec::new();
            assert!(matches!(
                spool_body(raw, &mut out, payload.len() - 1),
                Err(SyncError::PayloadTooLarge { limit }) if limit == payload.len() - 1
            ));
        }
        let mut out = Vec::new();
        assert_eq!(spool_body(&b""[..], &mut out, 1)?, 0);
        assert!(matches!(
            spool_body(&ZSTD_MAGIC[..], &mut out, 1),
            Err(SyncError::BadRequest(_))
        ));
        Ok(())
    }

    #[test]
    fn spooling_passes_the_transports_error_through() -> SyncResult<()> {
        let framed = encode_body(b"partial")?;
        let mut out = Vec::new();
        let raw = Trickle {
            data: &framed[..framed.len() / 2],
            step: 2,
            then: Some(SyncError::PayloadTooLarge { limit: 9 }),
        };
        assert!(matches!(
            spool_body(raw, &mut out, 1024),
            Err(SyncError::PayloadTooLarge { limit: 9 })
        ));
        let raw = Trickle {
            data: b"raw body",
            step: 2,
            then: Some(SyncError::BadRequest("gone".to_string())),
        };
        assert!(
            matches!(spool_body(raw, &mut out, 1024), Err(SyncError::BadRequest(m)) if m == "gone")
        );
        Ok(())
    }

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

    /// The deliberate divergences from upstream in divergences.json (`gate: false`):
    /// upstream serves the decodable prefix of a cut frame and ignores bytes after the
    /// frame; Mata refuses both.
    #[test]
    fn zstd_cut_frames_and_trailing_bytes_are_refused() -> SyncResult<()> {
        let framed = encode_body(&[7u8; 2048])?;
        for cut in [framed.len() - 1, framed.len() / 2] {
            match decode_body(&framed[..cut], 4096) {
                Err(SyncError::BadRequest(m)) => assert!(m.contains("incomplete frame"), "{m}"),
                other => panic!("cut at {cut}: {other:?}"),
            }
        }
        let mut trailing = framed.clone();
        trailing.extend_from_slice(b"junk");
        assert!(matches!(
            decode_body(&trailing, 4096),
            Err(SyncError::BadRequest(_))
        ));
        let mut two = framed.clone();
        two.extend_from_slice(&encode_body(b"x")?);
        assert_eq!(
            decode_body(&two, 4096)?.len(),
            2049,
            "concatenated frames are one body"
        );
        Ok(())
    }

    #[test]
    fn header_rejects_legacy_versions() {
        assert!(SyncHeader::parse(r#"{"v":11,"k":"a","c":"x","s":""}"#).is_ok());
        assert!(SyncHeader::parse(r#"{"v":10,"k":"a","c":"x","s":""}"#).is_err());
        assert!(SyncHeader::parse("{not json").is_err());
    }

    #[test]
    fn header_requires_every_field_like_upstream() {
        for missing in [
            r#"{"v":11,"c":"x","s":""}"#,
            r#"{"v":11,"k":"a","s":""}"#,
            r#"{"v":11,"k":"a","c":"x"}"#,
        ] {
            assert!(SyncHeader::parse(missing).is_err(), "{missing}");
        }
    }

    #[test]
    fn endpoint_paths_roundtrip() {
        for e in SyncEndpoint::ALL {
            assert_eq!(SyncEndpoint::from_path(e.path()), Some(e));
        }
        assert_eq!(SyncEndpoint::from_path("sync/nonexistent"), None);
    }
}
