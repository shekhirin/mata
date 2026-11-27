use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::error::AnkiConnectError;

/// Standard AnkiConnect JSON-RPC request envelope.
///
/// `version` is whatever integer the client sent (upstream checks no range); it only
/// selects the reply shape: `<= 4` answers successes with the bare result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnkiConnectRequest {
    pub action: String,
    pub version: i64,
    #[serde(default)]
    pub params: Option<Value>,
    #[serde(default)]
    pub key: Option<Value>,
}

/// Upstream's version when a request names none (the pre-envelope API).
pub const LEGACY_DEFAULT_VERSION: i64 = 4;

/// Highest version whose successful replies are the bare result, without the envelope.
pub const BARE_RESULT_VERSION_MAX: i64 = 4;

/// JavaScript's `Number.MAX_SAFE_INTEGER`: upstream accepts an integral float version
/// only up to here, where every float is still an exact integer.
const FLOAT_INTEGER_MAX: f64 = 9_007_199_254_740_991.0;

/// Upstream's `legacy.integer`: decimal strings and integral floats become integers;
/// anything else (including booleans) is not one.
pub(crate) fn legacy_integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if let Some(u) = n.as_u64() {
                Some(i64::try_from(u).unwrap_or(i64::MAX))
            } else {
                let f = n.as_f64()?;
                (f.fract() == 0.0 && f.abs() <= FLOAT_INTEGER_MAX).then_some(f as i64)
            }
        }
        Value::String(s) => {
            let t = s.trim();
            let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
            if digits.is_empty() || digits.len() > 19 || !digits.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            // 19 digits can exceed i64; only `<= 4` matters downstream, so saturate.
            Some(
                t.parse::<i128>()
                    .ok()?
                    .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64,
            )
        }
        _ => None,
    }
}

impl AnkiConnectRequest {
    /// A top-level HTTP request: upstream's `legacy_request` envelope normalization, then
    /// its JSON schema (`action` a non-empty string).
    pub fn from_value(value: &Value) -> Result<Self, AnkiConnectError> {
        let mut req = Self::from_legacy(value)?;
        let obj = value.as_object().ok_or_else(Self::not_object)?;
        match obj.get("action") {
            None => {
                return Err(AnkiConnectError::InvalidRequest(
                    "'action' is a required property".to_string(),
                ));
            }
            Some(Value::String(a)) if !a.is_empty() => req.action = a.clone(),
            Some(Value::String(_)) => {
                return Err(AnkiConnectError::InvalidRequest(
                    "'action' should be non-empty".to_string(),
                ));
            }
            Some(other) => {
                return Err(AnkiConnectError::InvalidRequest(format!(
                    "{other} is not of type 'string'"
                )));
            }
        }
        Ok(req)
    }

    /// A `multi` sub-request: the same envelope normalization, but no schema; an action
    /// that is not a string resolves to no action (`unsupported action`).
    pub fn from_multi_item(value: &Value) -> Result<Self, AnkiConnectError> {
        Self::from_legacy(value)
    }

    fn not_object() -> AnkiConnectError {
        AnkiConnectError::InvalidRequest("Legacy requests must be objects.".to_string())
    }

    fn from_legacy(value: &Value) -> Result<Self, AnkiConnectError> {
        let obj = value.as_object().ok_or_else(Self::not_object)?;
        let version = match obj.get("version") {
            None | Some(Value::Null) => LEGACY_DEFAULT_VERSION,
            Some(v) => legacy_integer(v).ok_or_else(|| {
                AnkiConnectError::InvalidRequest("version must be an integer.".to_string())
            })?,
        };
        let params = match obj.get("params") {
            None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
            Some(Value::Array(a)) if a.is_empty() => Value::Object(serde_json::Map::new()),
            Some(p @ Value::Object(_)) => p.clone(),
            Some(_) => {
                return Err(AnkiConnectError::InvalidRequest(
                    "params must be an object.".to_string(),
                ));
            }
        };
        Ok(Self {
            action: obj
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            version,
            params: Some(params),
            key: obj.get("key").cloned().filter(|k| !k.is_null()),
        })
    }
}

/// Standard AnkiConnect JSON-RPC response envelope. A success to a request of version
/// `<= 4` serializes as the bare result, as upstream answers the pre-envelope API.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct AnkiConnectResponse {
    pub result: Value,
    pub error: Option<String>,
    #[serde(skip)]
    pub bare: bool,
}

impl Serialize for AnkiConnectResponse {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        if self.bare && self.error.is_none() {
            return self.result.serialize(serializer);
        }
        let mut st = serializer.serialize_struct("AnkiConnectResponse", 2)?;
        st.serialize_field("result", &self.result)?;
        st.serialize_field("error", &self.error)?;
        st.end()
    }
}

impl AnkiConnectResponse {
    pub fn ok(result: Value) -> Self {
        Self {
            result,
            error: None,
            bare: false,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            result: Value::Null,
            error: Some(message.into()),
            bare: false,
        }
    }

    /// The reply shape `version` asks for.
    pub fn for_version(mut self, version: i64) -> Self {
        self.bare = version <= BARE_RESULT_VERSION_MAX;
        self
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
    /// Absent (not null) when the note can be added, as upstream answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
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
