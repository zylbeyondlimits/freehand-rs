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

/// Canonical hyphenated lowercase form of a session UUID for cache-affinity headers and
/// `prompt_cache_key`. Non-UUID ids pass through unchanged: dropping the affinity signal
/// entirely would be worse than sending a non-canonical one.
pub fn canonical_session_id(session_id: &str) -> String {
    uuid::Uuid::parse_str(session_id)
        .map(|u| u.hyphenated().to_string())
        .unwrap_or_else(|_| session_id.to_string())
}

/// Whether prompt-caching affinity is enabled (default true; explicitly `false` disables).
pub fn prompt_cache_enabled(cfg: &Value) -> bool {
    cfg.get("prompt_cache_key")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// Lowercase host of an api_base URL, empty when unparseable.
pub fn api_host(api_base: &str) -> String {
    url::Url::parse(api_base)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default()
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
    fn add_note_for_model(
        &self,
        items: &mut Vec<Value>,
        text: &str,
        _model: &str,
        _api_base: &str,
    ) {
        self.add_note(items, text);
    }
    fn tool_result(&self, call_id: &str, output: &str) -> Value;
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize;
    fn digest(&self, resp: &Value, keep_reasoning: bool) -> Digest;
    fn open_calls(&self, items: &[Value]) -> Vec<String>;
    fn strip_images(&self, items: &mut [Value]) -> usize;
    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize;
    async fn send(&self, req: ProviderRequest) -> std::result::Result<Value, ProviderError>;
}

fn sanitize_tool_id(id: &str) -> String {
    let valid: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(64)
        .collect();
    if !valid.is_empty() && valid.len() <= 64 {
        return valid;
    }
    format!("toolu_{}", &crate::fs_util::sha256_hex(id.as_bytes())[..32])
}

/// Convert provider-native Responses items to Anthropic messages. Unknown reasoning-only items are dropped;
/// encrypted reasoning is intentionally not representable in Anthropic's signed-thinking format.
/// Convert transcript items between provider API formats. Reasoning items are dropped on
/// any cross-protocol move: they only verify for the model that wrote them. Returns None
/// when either protocol name is unknown.
pub fn convert(items: &[Value], src: &str, dst: &str) -> Option<Vec<Value>> {
    fn strip_reasoning(items: Vec<Value>) -> Vec<Value> {
        items
            .into_iter()
            .filter(|it| it.get("type").and_then(Value::as_str) != Some("reasoning"))
            .map(|mut it| {
                // Anthropic thinking blocks have no meaning off-protocol either.
                if let Some(content) = it.get_mut("content").and_then(Value::as_array_mut) {
                    content.retain(|b| {
                        let t = b.get("type").and_then(Value::as_str).unwrap_or("");
                        t != "thinking" && t != "redacted_thinking"
                    });
                }
                it
            })
            .collect()
    }
    if src == dst {
        return if matches!(src, RESPONSES | ANTHROPIC | CHAT) {
            Some(items.to_vec())
        } else {
            None
        };
    }
    let to_resp: fn(&[Value]) -> Vec<Value> = match src {
        RESPONSES => |i| i.to_vec(),
        ANTHROPIC => anthropic_to_responses,
        CHAT => chat_to_responses,
        _ => return None,
    };
    let from_resp: fn(&[Value]) -> Vec<Value> = match dst {
        RESPONSES => |i| i.to_vec(),
        ANTHROPIC => responses_to_anthropic,
        CHAT => responses_to_chat,
        _ => return None,
    };
    Some(strip_reasoning(from_resp(&to_resp(items))))
}

pub fn responses_to_anthropic(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        match it.get("type").and_then(Value::as_str) {
            Some("reasoning") => continue,
            Some("function_call") => {
                let input: Value = serde_json::from_str(
                    it.get("arguments").and_then(Value::as_str).unwrap_or("{}"),
                )
                .unwrap_or_else(|_| json!({}));
                out.push(json!({"role":"assistant","content":[{"type":"tool_use","id":sanitize_tool_id(it.get("call_id").and_then(Value::as_str).unwrap_or("")),"name":it.get("name").cloned().unwrap_or(Value::Null),"input":input}]}));
            }
            Some("function_call_output") => {
                out.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":sanitize_tool_id(it.get("call_id").and_then(Value::as_str).unwrap_or("")),"content":it.get("output").cloned().unwrap_or(Value::Null)}]}));
            }
            _ => {
                let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
                let content = it.get("content").cloned().unwrap_or(Value::Null);
                let blocks = if let Some(arr) = content.as_array() {
                    arr.iter().filter_map(|p| match p.get("type").and_then(Value::as_str) {
                        Some("input_text") | Some("output_text") | Some("text") => Some(json!({"type":"text","text":p.get("text").cloned().unwrap_or(Value::Null)})),
                        Some("input_image") => {
                            let url = p.get("image_url").and_then(Value::as_str).unwrap_or("");
                            data_url(url).map(|(media, data)| json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}}))
                        }
                        _ => None,
                    }).collect::<Vec<_>>()
                } else {
                    vec![json!({"type":"text","text":content.as_str().unwrap_or("")})]
                };
                if !blocks.is_empty() {
                    out.push(json!({"role":role,"content":blocks}));
                }
            }
        }
    }
    // Anthropic expects parallel tool uses in one assistant message and parallel tool results
    // in one user message; fold adjacent same-role block messages together.
    let mut merged: Vec<Value> = Vec::new();
    for msg in out {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let mergeable = !role.is_empty() && msg.get("content").and_then(Value::as_array).is_some();
        if mergeable
            && let Some(last) = merged.last_mut()
            && last.get("role").and_then(Value::as_str) == Some(role)
            && let (Some(a), Some(b)) = (
                last.get_mut("content").and_then(Value::as_array_mut),
                msg.get("content").and_then(Value::as_array),
            )
        {
            a.extend(b.iter().cloned());
            continue;
        }
        merged.push(msg);
    }
    merged
}

pub fn anthropic_to_responses(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        if it.get("role").and_then(Value::as_str) == Some("assistant") {
            for b in it
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => out.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":b.get("text").cloned().unwrap_or(Value::Null)}]})),
                    Some("tool_use") => out.push(json!({"type":"function_call","call_id":b.get("id").cloned().unwrap_or(Value::Null),"name":b.get("name").cloned().unwrap_or(Value::Null),"arguments":serde_json::to_string(b.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_|"{}".into())})),
                    _ => {}
                }
            }
        } else {
            let mut results = Vec::new();
            let mut other = Vec::new();
            for b in it
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    results.push(b);
                } else {
                    other.push(b);
                }
            }
            for b in results {
                out.push(json!({"type":"function_call_output","call_id":b.get("tool_use_id").cloned().unwrap_or(Value::Null),"output":b.get("content").cloned().unwrap_or(Value::Null)}));
            }
            if !other.is_empty() {
                let parts = other.into_iter().filter_map(|b| match b.get("type").and_then(Value::as_str) {
                    Some("text") => Some(json!({"type":"input_text","text":b.get("text").cloned().unwrap_or(Value::Null)})),
                    Some("image") => {
                        let source = b.get("source")?;
                        let media = source.get("media_type").and_then(Value::as_str)?;
                        let data = source.get("data").and_then(Value::as_str)?;
                        Some(json!({"type":"input_image","image_url":format!("data:{media};base64,{data}")}))
                    }
                    _ => None,
                }).collect::<Vec<_>>();
                if !parts.is_empty() {
                    out.push(json!({"type":"message","role":"user","content":parts}));
                }
            }
        }
    }
    out
}

pub fn responses_to_chat(items: &[Value]) -> Vec<Value> {
    chat::to_chat(items, true, false, false)
}

pub fn chat_to_responses(items: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for it in items {
        match it.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                let content = it.get("content").cloned().unwrap_or(Value::Null);
                if !plain(&content).is_empty() { out.push(json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":plain(&content)}]})); }
                if let Some(calls) = it.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        out.push(json!({"type":"function_call","call_id":c.get("id").cloned().unwrap_or(Value::Null),"name":c.get("function").and_then(|f|f.get("name")).cloned().unwrap_or(Value::Null),"arguments":c.get("function").and_then(|f|f.get("arguments")).and_then(Value::as_str).unwrap_or("{}")}));
                    }
                }
            }
            Some("tool") => out.push(json!({"type":"function_call_output","call_id":it.get("tool_call_id").cloned().unwrap_or(Value::Null),"output":it.get("content").cloned().unwrap_or(Value::Null)})),
            Some("user") | Some("system") | Some("developer") => {
                let content = it.get("content").cloned().unwrap_or(Value::Null);
                let parts = if let Some(arr) = content.as_array() {
                    arr.iter().filter_map(|p| match p.get("type").and_then(Value::as_str) {
                        Some("text") => Some(json!({"type":"input_text","text":p.get("text").cloned().unwrap_or(Value::Null)})),
                        Some("image_url") => Some(json!({"type":"input_image","image_url":p.get("image_url").and_then(|u|u.get("url")).cloned().unwrap_or(Value::Null)})),
                        _ => None,
                    }).collect::<Vec<_>>()
                } else { vec![json!({"type":"input_text","text":content.as_str().unwrap_or("")})] };
                let role = if it.get("role").and_then(Value::as_str) == Some("system") { "developer" } else { "user" };
                out.push(json!({"type":"message","role":role,"content":parts}));
            }
            _ => {}
        }
    }
    out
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
