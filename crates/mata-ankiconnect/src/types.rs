use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::error::AnkiConnectError;
use crate::{ANKICONNECT_API_VERSION, ANKICONNECT_MIN_VERSION};

/// Standard AnkiConnect JSON-RPC request envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnkiConnectRequest {
    pub action: String,
    pub version: u32,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub key: Option<Value>,
}

impl AnkiConnectRequest {
    /// Parses and validates a raw JSON value into an `AnkiConnectRequest`.
    ///
    /// When `default_version` is `Some(v)` (used for sub-actions inside `multi`),
    /// an omitted `version` field inherits `v`. Top-level HTTP requests pass `None`
    /// so missing or non-integer `version` is rejected explicitly.
    pub fn from_value(
        value: &Value,
        default_version: Option<u32>,
    ) -> Result<Self, AnkiConnectError> {
        let Some(obj) = value.as_object() else {
            return Err(AnkiConnectError::InvalidRequest(
                "request payload must be a JSON object".to_string(),
            ));
        };

        let Some(action_val) = obj.get("action") else {
            return Err(AnkiConnectError::InvalidRequest(
                "missing required field 'action'".to_string(),
            ));
        };
        let Some(action) = action_val.as_str() else {
            return Err(AnkiConnectError::InvalidRequest(
                "field 'action' must be a string".to_string(),
            ));
        };
        if action.trim().is_empty() {
            return Err(AnkiConnectError::InvalidRequest(
                "field 'action' cannot be empty".to_string(),
            ));
        }

        let version = match obj.get("version") {
            Some(ver_val) => {
                let Some(ver_u64) = ver_val.as_u64() else {
                    return Err(AnkiConnectError::InvalidRequest(
                        "field 'version' must be an integer".to_string(),
                    ));
                };
                let Ok(ver_u32) = u32::try_from(ver_u64) else {
                    return Err(AnkiConnectError::InvalidRequest(
                        "field 'version' is out of range".to_string(),
                    ));
                };
                ver_u32
            }
            None => match default_version {
                Some(v) => v,
                None => {
                    return Err(AnkiConnectError::InvalidRequest(
                        "missing required field 'version'".to_string(),
                    ));
                }
            },
        };

        if !(ANKICONNECT_MIN_VERSION..=ANKICONNECT_API_VERSION).contains(&version) {
            return Err(AnkiConnectError::UnsupportedVersion(version));
        }

        let key = match obj.get("key") {
            None | Some(Value::Null) => None,
            Some(Value::String(k)) => Some(Value::String(k.clone())),
            Some(_) => {
                return Err(AnkiConnectError::InvalidRequest(
                    "field 'key' must be a string or null".to_string(),
                ));
            }
        };

        let params = match obj.get("params") {
            None | Some(Value::Null) => None,
            Some(Value::Object(_)) => obj.get("params").cloned(),
            Some(_) => {
                return Err(AnkiConnectError::InvalidRequest(
                    "field 'params' must be an object or null".to_string(),
                ));
            }
        };

        Ok(Self {
            action: action.to_string(),
            version,
            params,
            key,
        })
    }
}

/// Standard AnkiConnect JSON-RPC response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnkiConnectResponse {
    pub result: Value,
    pub error: Option<String>,
}

impl AnkiConnectResponse {
    pub fn ok(result: Value) -> Self {
        Self {
            result,
            error: None,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            result: Value::Null,
            error: Some(message.into()),
        }
    }
}

/// Helper deserializing either a single element or an array of elements.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    pub fn into_vec(self) -> Vec<T> {
        match self {
            Self::One(item) => vec![item],
            Self::Many(items) => items,
        }
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: Deserializer<'de>,
{
    let opt = Option::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteInput {
    pub deck_name: String,
    pub model_name: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub fields: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub options: Option<NoteOptionsInput>,
    #[serde(default)]
    pub audio: Option<OneOrMany<MediaAttachmentInput>>,
    #[serde(default)]
    pub picture: Option<OneOrMany<MediaAttachmentInput>>,
    #[serde(default)]
    pub video: Option<OneOrMany<MediaAttachmentInput>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteOptionsInput {
    #[serde(default)]
    pub allow_duplicate: Option<bool>,
    #[serde(default)]
    pub duplicate_scope: Option<String>,
    #[serde(default)]
    pub duplicate_scope_options: Option<DuplicateScopeOptionsInput>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateScopeOptionsInput {
    #[serde(default)]
    pub deck_name: Option<String>,
    #[serde(default)]
    pub check_children: Option<bool>,
    #[serde(default)]
    pub check_all_models: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaAttachmentInput {
    pub filename: String,
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub fields: Option<OneOrMany<String>>,
    #[serde(default)]
    pub skip_hash: Option<String>,
    #[serde(default)]
    pub delete_existing: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateNoteInput {
    pub id: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub fields: BTreeMap<String, String>,
    #[serde(default)]
    pub audio: Option<OneOrMany<MediaAttachmentInput>>,
    #[serde(default)]
    pub picture: Option<OneOrMany<MediaAttachmentInput>>,
    #[serde(default)]
    pub video: Option<OneOrMany<MediaAttachmentInput>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanAddErrorDetail {
    pub can_add: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldInfoDto {
    pub value: String,
    pub order: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteInfoDto {
    pub note_id: i64,
    pub profile: String,
    pub model_name: String,
    pub tags: Vec<String>,
    pub fields: BTreeMap<String, FieldInfoDto>,
    #[serde(rename = "mod")]
    pub mod_secs: i64,
    pub cards: Vec<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CardInfoDto {
    pub card_id: i64,
    pub note: i64,
    pub deck_name: String,
    pub model_name: String,
    pub question: String,
    pub answer: String,
    pub css: String,
    pub ord: i64,
    pub field_order: i64,
    pub fields: BTreeMap<String, FieldInfoDto>,
    pub template: String,
    pub interval: i64,
    pub factor: i64,
    pub reps: i64,
    pub lapses: i64,
    #[serde(rename = "type")]
    pub card_type: i64,
    pub queue: i64,
    pub due: i64,
    pub left: i64,
    #[serde(rename = "mod")]
    pub mod_secs: i64,
    pub reviews: i64,
    pub next_reviews: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardTemplateInput {
    #[serde(default, alias = "name")]
    #[serde(rename = "Name")]
    pub name: Option<String>,
    #[serde(alias = "front")]
    #[serde(rename = "Front")]
    pub front: String,
    #[serde(alias = "back")]
    #[serde(rename = "Back")]
    pub back: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateModelParams {
    pub model_name: String,
    pub in_order_fields: Vec<String>,
    pub card_templates: Vec<CardTemplateInput>,
    #[serde(default)]
    pub css: Option<String>,
    #[serde(default)]
    pub is_cloze: Option<bool>,
}
