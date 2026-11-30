//! JSON bodies of `/sync/hostKey` and Media Sync, plus parsing helpers.
//! Collection sync messages live in [`crate::wire`].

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

/// Upstream media responses are `{"data": T, "err": ""}`; legacy clients
/// require `err` even when empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaResult<T> {
    pub data: T,
    #[serde(default)]
    pub err: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaBeginData {
    pub usn: i64,
    /// Upstream returns the host key in place of the retired media session key.
    #[serde(rename = "sk")]
    pub host_key: String,
}

pub type MediaBeginResponse = MediaResult<MediaBeginData>;

/// `msync/begin` body (upstream `SyncBeginRequest`). Legacy multipart clients sent
/// the version in the wrapper; header clients must send a non-empty `v`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaBeginRequest {
    #[serde(rename = "v", default)]
    pub client_version: String,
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

pub type MediaChangesResponse = MediaResult<Vec<MediaChange>>;

/// `[processed, current_usn]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaUploadData(pub u64, pub i64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDownloadRequest {
    pub files: Vec<String>,
}

/// `data` is `"OK"` or `"mediaSanity"` (upstream's spelling of failure).
pub type MediaSanityResponse = MediaResult<String>;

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
