use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Standard AnkiConnect default localhost port expected by Yomitan and browser extensions.
pub const ANKICONNECT_DEFAULT_PORT: u16 = 8765;

/// Highest AnkiConnect JSON-RPC API version supported by Mata.
pub const ANKICONNECT_API_VERSION: u32 = 6;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnkiConnectRequest {
    pub action: String,
    pub version: u32,
    #[serde(default)]
    pub params: Option<Value>,
}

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
