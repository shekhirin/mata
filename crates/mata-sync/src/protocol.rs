//! JSON message bodies of the Mata Sync v11 dialect.
//!
//! Framing, endpoints, auth and status codes follow upstream Anki. Collection
//! rows travel as Schema v18 rows (`mata_core::Sync*Row`) instead of upstream's
//! legacy schema-11 JSON, and responses are supersets of upstream shapes where
//! the two can coexist (e.g. media `JsonResult` envelopes).

use mata_core::{CollectionChanges, GraveBatch, SanityCheckCounts, SyncChunkData};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{SyncError, SyncResult};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostKeyRequest {
    #[serde(rename = "u")]
    pub username: String,
    #[serde(rename = "p")]
    pub password: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostKeyResponse {
    pub key: String,
}

/// `/sync/meta` request. Upstream clients send only `v`/`cv`; Mata clients also
/// report their own collection markers so the server can flag clock skew.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaRequest {
    #[serde(rename = "v", default, skip_serializing_if = "Option::is_none")]
    pub version: Option<i64>,
    #[serde(rename = "cv", default, skip_serializing_if = "Option::is_none")]
    pub client_version: Option<String>,
    #[serde(rename = "mod", default, skip_serializing_if = "Option::is_none")]
    pub modified_ms: Option<i64>,
    #[serde(rename = "scm", default, skip_serializing_if = "Option::is_none")]
    pub schema_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usn: Option<i64>,
    #[serde(rename = "ts", default, skip_serializing_if = "Option::is_none")]
    pub current_time_secs: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaResponse {
    #[serde(rename = "mod")]
    pub modified_ms: i64,
    #[serde(rename = "scm")]
    pub schema_ms: i64,
    pub usn: i64,
    #[serde(rename = "ts")]
    pub current_time_secs: i64,
    #[serde(rename = "msg")]
    pub server_message: String,
    #[serde(rename = "cont")]
    pub should_continue: bool,
    /// Only used by pre-v11 clients; always 0.
    #[serde(rename = "hostNum")]
    pub host_number: u32,
    pub empty: bool,
    pub media_usn: i64,
    #[serde(rename = "v")]
    pub version: u32,
    /// Set when the client reported a schema stamp that differs from ours.
    #[serde(rename = "fullSync")]
    pub full_sync: bool,
    pub counts: SanityCheckCounts,
}

/// `/sync/start` request: the usn the client last synced at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StartRequest {
    pub client_usn: i64,
}

impl StartRequest {
    /// Accepts upstream `minUsn` as well as the `min_usn`/`usn` spellings Mata
    /// clients use. A client that names no usn has never synced (usn 0).
    pub fn from_json(body: &[u8]) -> SyncResult<Self> {
        let value = parse_object(body)?;
        let mut client_usn = 0;
        for key in ["minUsn", "min_usn", "usn"] {
            if let Some(raw) = value.get(key) {
                client_usn = raw
                    .as_i64()
                    .ok_or_else(|| SyncError::BadRequest(format!("{key} must be an integer")))?;
                break;
            }
        }
        if client_usn < -1 {
            return Err(SyncError::BadRequest(format!(
                "client usn {client_usn} is below -1"
            )));
        }
        Ok(Self { client_usn })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartResponse {
    /// Session key the client must echo in the `anki-sync` header.
    #[serde(rename = "s")]
    pub session_key: String,
    /// Server usn at session start; rows created in this session get `usn + 1`.
    pub usn: i64,
    pub graves: GraveBatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkResponse {
    #[serde(flatten)]
    pub chunk: SyncChunkData,
    /// Number of chunks served so far in this session.
    pub next_cursor: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SanityStatus {
    Ok,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SanityResponse {
    pub status: SanityStatus,
    pub ok: bool,
    #[serde(rename = "c")]
    pub client: SanityCheckCounts,
    #[serde(rename = "s")]
    pub server: SanityCheckCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishResponse {
    pub usn: i64,
    #[serde(rename = "mod")]
    pub modified_ms: i64,
}

pub type ApplyChangesRequest = CollectionChanges;
pub type ApplyChunkRequest = SyncChunkData;
pub type ApplyGravesRequest = GraveBatch;

/// Upstream media responses are `{"data": T, "err": ""}`; Mata flattens a few
/// convenience fields next to the envelope without breaking upstream parsing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaResult<T> {
    pub data: T,
    pub err: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaBeginData {
    pub usn: i64,
    /// Upstream returns the host key in place of the retired media session key.
    #[serde(rename = "sk")]
    pub host_key: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaBeginResponse {
    pub data: MediaBeginData,
    pub err: String,
    pub usn: i64,
    #[serde(rename = "sk")]
    pub host_key: String,
}

/// `[fname, usn, sha1-hex]`; an empty sha1 marks a deletion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaChange(pub String, pub i64, pub String);

impl MediaChange {
    pub fn fname(&self) -> &str {
        &self.0
    }
    pub fn usn(&self) -> i64 {
        self.1
    }
    pub fn sha1(&self) -> &str {
        &self.2
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaChangesResponse {
    pub data: Vec<MediaChange>,
    pub err: String,
    pub changes: Vec<MediaChange>,
}

/// `[processed, current_usn]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaUploadData(pub u64, pub i64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDownloadRequest {
    pub files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSanityResponse {
    /// `"OK"` or `"mediaSanity"` (upstream spelling of failure).
    pub data: String,
    pub err: String,
    pub ok: bool,
}

pub const MEDIA_SANITY_OK: &str = "OK";
pub const MEDIA_SANITY_FAILED: &str = "mediaSanity";

/// Reads an integer field that clients spell differently (`lastUsn`/`last_usn`).
pub fn integer_field(value: &Value, keys: &[&str]) -> SyncResult<Option<i64>> {
    for key in keys {
        if let Some(raw) = value.get(*key) {
            return raw
                .as_i64()
                .map(Some)
                .ok_or_else(|| SyncError::BadRequest(format!("{key} must be an integer")));
        }
    }
    Ok(None)
}

/// Parses a JSON object body; upstream sends `{}` for argument-less calls.
pub fn parse_object(body: &[u8]) -> SyncResult<Value> {
    let value: Value = serde_json::from_slice(body)?;
    if !value.is_object() {
        return Err(SyncError::BadRequest(
            "request body must be a JSON object".to_string(),
        ));
    }
    Ok(value)
}

pub fn parse_json<T: for<'de> Deserialize<'de>>(body: &[u8]) -> SyncResult<T> {
    Ok(serde_json::from_slice(body)?)
}
