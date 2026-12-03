pub mod anthropic;
pub mod chat;
pub mod responses;
pub mod sse;

use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

pub const RESPONSES: &str = crate::config::RESPONSES;
pub const ANTHROPIC: &str = crate::config::ANTHROPIC;
pub const CHAT: &str = crate::config::CHAT;
pub const IMAGE_REMOVED: &str =
    "[harness] an attached image was removed because the API rejected it as invalid image data]";

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("HTTP {status}: {body}")]
    Http {
        status: u16,
        body: String,
        retry_after: Option<f64>,
    },
    #[error("stream failure {code:?}: {body}")]
    StreamFailure {
        code: Option<String>,
        body: String,
        retry_after: Option<f64>,
    },
    #[error("{0}")]
    StreamInterrupted(String),
    #[error("{0}")]
    Network(String),
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}

impl ProviderError {
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            _ => None,
        }
    }
    pub fn body(&self) -> &str {
        match self {
            Self::Http { body, .. } | Self::StreamFailure { body, .. } => body,
            Self::StreamInterrupted(s) | Self::Network(s) | Self::Other(s) => s,
            Self::Cancelled => "cancelled",
        }
    }
    pub fn code(&self) -> Option<String> {
        match self {
            Self::StreamFailure { code, .. } => code.clone(),
            Self::Http { body, .. } => error_code(body),
            _ => None,
        }
    }
    pub fn retry_after(&self) -> Option<f64> {
        match self {
            Self::Http { retry_after, .. } | Self::StreamFailure { retry_after, .. } => {
                *retry_after
            }
            _ => None,
        }
    }
}

pub fn error_code(body: &str) -> Option<String> {
    let data: Value = serde_json::from_str(body).ok()?;
    let err = data.get("error")?;
    if let Some(obj) = err.as_object() {
        obj.get("code")
            .or_else(|| obj.get("type"))
            .and_then(Value::as_str)
            .map(str::to_string)
    } else {
        err.as_str()
            .map(str::to_string)
            .or_else(|| data.get("code").and_then(Value::as_str).map(str::to_string))
    }
}

pub type RequestRecordSender = UnboundedSender<(Value, String, Option<Vec<usize>>)>;
pub type SteerInbox = Arc<Mutex<VecDeque<(String, Vec<Value>)>>>;

#[derive(Clone)]
pub struct ProviderRequest {
    pub cfg: Value,
    pub items: Vec<Value>,
    pub prompt: String,
    pub tools: Vec<Value>,
    pub session_id: String,
    pub token: Option<String>,
    pub credential_kind: String,
    pub cancel: CancellationToken,
    pub stream_tx: Option<UnboundedSender<(String, Value)>>,
    pub request_tx: Option<RequestRecordSender>,
    pub request_ends: Vec<usize>,
    pub steer_inbox: Option<SteerInbox>,
    pub steerable_interface: bool,
}

impl ProviderRequest {
    pub fn emit(&self, kind: &str, data: Value) {
        if self.cancel.is_cancelled() {
            return;
        }
        if let Some(tx) = &self.stream_tx {
            let _ = tx.send((kind.to_string(), data));
        }
    }
    pub fn record_request(&self, body: &Value, key: &str, cache_points: Option<Vec<usize>>) {
        if let Some(tx) = &self.request_tx {
            let _ = tx.send((body.clone(), key.to_string(), cache_points));
        }
    }
}

pub type Digest = (Vec<Value>, Vec<Value>, String);

#[async_trait]
pub trait Provider: Send + Sync {
    fn name(&self) -> &'static str;
    fn api_base(&self) -> &'static str;
    fn api_key_env(&self) -> &'static str;
    fn image_part(&self) -> &'static str;
    fn user(&self, parts: &[Value]) -> Value;
    fn note(&self, text: &str) -> Value;
    fn add_note(&self, items: &mut Vec<Value>, text: &str) {
        items.push(self.note(text));
    }
    fn tool_result(&self, call_id: &str, output: &str) -> Value;
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize;
    fn digest(&self, resp: &Value, keep_reasoning: bool) -> Digest;
    fn open_calls(&self, items: &[Value]) -> Vec<String>;
    fn strip_images(&self, items: &mut [Value]) -> usize;
    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize;
    async fn send(&self, req: ProviderRequest) -> std::result::Result<Value, ProviderError>;
}

pub fn get(name: Option<&str>) -> Box<dyn Provider> {
    match name.unwrap_or(RESPONSES) {
        ANTHROPIC => Box::new(anthropic::AnthropicProvider),
        CHAT => Box::new(chat::ChatProvider),
        _ => Box::new(responses::ResponsesProvider),
    }
}

pub fn text_parts(parts: &Value) -> String {
    if let Some(s) = parts.as_str() {
        return s.to_string();
    }
    parts
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let kind = p.get("type").and_then(Value::as_str);
                    if matches!(kind, Some("text" | "output_text")) {
                        p.get("text").and_then(Value::as_str).map(str::to_string)
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn plain(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    content
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    let kind = p.get("type").and_then(Value::as_str);
                    if matches!(kind, Some("text" | "input_text" | "output_text")) {
                        p.get("text").and_then(Value::as_str).map(str::to_string)
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn deployment(model: &str, accounts: Option<&Value>) -> String {
    if let Some(map) = accounts.and_then(Value::as_object) {
        for (prefix, account) in map {
            if let Some(account) = account.as_str()
                && !prefix.is_empty()
                && !account.is_empty()
                && model.starts_with(prefix)
                && model.len() > prefix.len()
            {
                return format!(
                    "{}/{}@{}",
                    prefix.trim_end_matches('-'),
                    &model[prefix.len()..],
                    account
                );
            }
        }
    }
    model.to_string()
}

pub fn api_key(env_name: Option<&str>) -> Option<String> {
    env_name.and_then(crate::auth::api_key)
}

pub fn data_url(url: &str) -> Option<(String, String)> {
    if !url.starts_with("data:") || !url.contains(";base64,") {
        return None;
    }
    let rest = &url[5..];
    let (head, data) = rest.split_once(";base64,")?;
    Some((head.to_string(), data.to_string()))
}

pub fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let raw = headers.get("retry-after")?.to_str().ok()?;
    if let Ok(v) = raw.parse::<f64>() {
        return if v.is_finite() {
            Some(v.max(0.0))
        } else {
            None
        };
    }
    if let Ok(dt) = httpdate::parse_http_date(raw) {
        let delta = dt
            .duration_since(std::time::SystemTime::now())
            .ok()?
            .as_secs_f64();
        return Some(delta.max(0.0));
    }
    None
}

// Small internal module so this crate does not depend on OpenSSL-backed date parsing.
mod httpdate {
    use std::time::SystemTime;
    pub fn parse_http_date(raw: &str) -> Result<SystemTime, ()> {
        let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) else {
            return Err(());
        };
        Ok(dt.into())
    }
}

pub fn responses_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    content
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|p| {
                    if p.get("type").and_then(Value::as_str) == Some("output_text") {
                        p.get("text").and_then(Value::as_str).map(str::to_string)
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn unknown_tool_result(call_id: Option<&str>) -> Value {
    json!({"call_id": call_id, "name": "bash", "arguments": "{}"})
}
