use super::sse::{self, SseDecoder};
use super::{ANTHROPIC, Provider, ProviderError, ProviderRequest, data_url};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::sync::OnceLock;

async fn idle_next(
    stream: &mut (
             impl futures_util::Stream<Item = std::result::Result<bytes::Bytes, reqwest::Error>> + Unpin
         ),
    idle_ms: u64,
) -> Option<std::result::Result<bytes::Bytes, String>> {
    // A stalled stream must not hang the turn forever; the idle timeout resets on every chunk.
    match tokio::time::timeout(std::time::Duration::from_millis(idle_ms), stream.next()).await {
        Ok(item) => item.map(|r| r.map_err(|e| e.to_string())),
        Err(_) => Some(Err(format!("stream idle for {idle_ms} ms"))),
    }
}

pub struct AnthropicProvider;

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| reqwest::Client::builder().build().expect("reqwest client"))
}

const CACHE_BREAKPOINTS: usize = 4;

const NO_ADAPTIVE_THINKING: &[&str] = &[
    "claude-haiku-4-5",
    "claude-sonnet-4-5",
    "claude-opus-4-5",
    "claude-opus-4-1",
    "claude-opus-4-0",
    "claude-sonnet-4-0",
    "claude-3",
];

fn adaptive(model: &str) -> bool {
    let low = crate::config::base_model(model).to_ascii_lowercase();
    low.starts_with("claude-") && !NO_ADAPTIVE_THINKING.iter().any(|x| low.starts_with(x))
}

/// Models that accept mid-conversation `role: "system"` messages at all. Whether they may
/// actually go on the wire also depends on the endpoint — gateways never see them.
pub fn takes_system(model: &str) -> bool {
    let lower = crate::config::base_model(model).to_ascii_lowercase();
    lower.starts_with("claude-opus-4")
        || lower.starts_with("claude-sonnet-4")
        || lower.starts_with("claude-haiku-4")
        || lower.starts_with("claude-fable-")
        || lower.starts_with("claude-opus-5")
        || lower.starts_with("claude-sonnet-5")
        || lower.starts_with("claude-haiku-5")
        || lower.starts_with("claude-fable-5")
        || lower.starts_with("claude-mythos")
        || regex::Regex::new(r"^claude-(?:opus|sonnet|haiku|fable)-(?:[6-9]|\d{2,})")
            .unwrap()
            .is_match(&lower)
}

fn max_tokens(model: &str) -> u64 {
    if adaptive(model) { 128000 } else { 64000 }
}

impl AnthropicProvider {
    fn unsigned(b: &Value) -> bool {
        match b.get("type").and_then(Value::as_str) {
            Some("thinking") => b
                .get("signature")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty),
            Some("redacted_thinking") => b
                .get("data")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty),
            _ => false,
        }
    }

    /// `x-session-id` always; `session_id` as well on gateways/proxies. api.anthropic.com
    /// itself ignores the second.
    pub fn affinity_header_plan(host: &str) -> Vec<&'static str> {
        let mut out = vec!["x-session-id"];
        if host != "api.anthropic.com" {
            out.push("session_id");
        }
        out
    }

    pub fn sendable(items: &[Value]) -> Vec<Value> {
        let mut out = Vec::new();
        for it in items {
            let mut x = it.clone();
            if x.get("type").and_then(Value::as_str) == Some("reasoning") {
                continue;
            }
            if let Some(content) = x.get_mut("content").and_then(Value::as_array_mut) {
                content.retain(|b| {
                    !Self::unsigned(b)
                        && !(b.get("type").and_then(Value::as_str) == Some("text")
                            && b.get("text")
                                .and_then(Value::as_str)
                                .is_some_and(str::is_empty))
                });
            }
            let empty = x
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|a| a.is_empty());
            if !empty {
                out.push(x);
            }
        }
        out
    }

    fn cacheable(message: &Value) -> bool {
        let role = message.get("role").and_then(Value::as_str);
        if !matches!(role, Some("user" | "assistant")) {
            return false;
        }
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return false;
        };
        let Some(last) = content.last() else {
            return false;
        };
        let kind = last.get("type").and_then(Value::as_str);
        !matches!(kind, Some("thinking" | "redacted_thinking"))
            && !(kind == Some("text")
                && last
                    .get("text")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty))
            && last.get("cache_control").is_none()
    }

    /// Choose message indexes for ephemeral cache breakpoints. `budget` is the number of
    /// breakpoints still available after the fixed ones on the system block and the tools
    /// array; breakpoints already inside `messages` count against it too. Candidates are the
    /// recorded ends of earlier requests plus the tail of the current request itself, so the
    /// newest prefix is always cached for the next turn.
    pub fn cache_points(ends: &[usize], messages: &[Value], budget: usize) -> Vec<usize> {
        let used = messages
            .iter()
            .map(|m| {
                m.get("content")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter(|b| b.get("cache_control").is_some())
                            .count()
                    })
                    .unwrap_or(0)
            })
            .sum::<usize>();
        let remaining = budget.saturating_sub(used);
        let mut points = Vec::new();
        let mut unique: Vec<usize> = ends.to_vec();
        unique.push(messages.len());
        unique.sort_unstable();
        unique.dedup();
        for end in unique.into_iter().rev() {
            if points.len() >= remaining {
                break;
            }
            if messages.is_empty() {
                break;
            }
            let mut i = end.saturating_sub(1).min(messages.len() - 1) as isize;
            while i >= 0 && !Self::cacheable(&messages[i as usize]) {
                i -= 1;
            }
            if i >= 0 && !points.contains(&(i as usize)) {
                points.push(i as usize);
            }
        }
        points.sort_unstable();
        points
    }

    pub fn mark_cache_points(messages: &[Value], points: &[usize]) -> Vec<Value> {
        let mut out = messages.to_vec();
        for point in points {
            if let Some(message) = out.get_mut(*point)
                && let Some(content) = message.get_mut("content").and_then(Value::as_array_mut)
                && let Some(last) = content.last_mut()
            {
                last["cache_control"] = json!({"type":"ephemeral"});
            }
        }
        out
    }

    pub fn body(req: &ProviderRequest) -> Value {
        Self::body_with_points(req).0
    }

    fn body_with_points(req: &ProviderRequest) -> (Value, Vec<usize>) {
        let cfg = &req.cfg;
        let model = cfg
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("claude-opus-5-5");
        let mut messages = Self::sendable(&req.items);
        // Mid-conversation system messages only survive on the wire when BOTH the endpoint
        // is api.anthropic.com itself AND the model takes them: gateways (Kiro, Bedrock,
        // LiteLLM) reject them, hoist them into the top-level system prompt, or reorder them
        // across turns, any of which destroys the KV prefix cache. Everywhere else they ride
        // as ordinary user text blocks.
        let direct = super::api_host(
            cfg.get("api_base")
                .and_then(Value::as_str)
                .unwrap_or("https://api.anthropic.com"),
        ) == "api.anthropic.com";
        let system_role = direct && takes_system(model);
        for i in 0..messages.len() {
            let valid_system = system_role
                && (i + 1 == messages.len()
                    || messages[i + 1].get("role").and_then(Value::as_str) == Some("assistant"));
            if messages[i].get("role").and_then(Value::as_str) == Some("system") && !valid_system {
                messages[i]["role"] = json!("user");
            }
        }
        // Fixed breakpoints: one on the system block, one on the last tool entry. They are
        // part of the wire body itself (not the recorded cache_points, which only cover the
        // message list), so the trace rebuild stays byte-exact without special-casing.
        let fixed = usize::from(!req.prompt.is_empty()) + usize::from(!req.tools.is_empty());
        let budget = CACHE_BREAKPOINTS.saturating_sub(fixed);
        let points = Self::cache_points(&req.request_ends, &messages, budget);
        let messages = Self::mark_cache_points(&messages, &points);
        let adapt = adaptive(model);
        let system = if req.prompt.is_empty() {
            json!("")
        } else {
            json!([{"type":"text","text":req.prompt,"cache_control":{"type":"ephemeral"}}])
        };
        let mut body = json!({
            "model": model,
            "max_tokens": cfg.get("max_output_tokens").and_then(Value::as_u64).unwrap_or_else(||max_tokens(model)),
            "system": system,
            "messages": messages,
            "stream": cfg.get("stream").and_then(Value::as_bool).unwrap_or(true),
        });
        if !req.tools.is_empty() {
            let mut tools = Vec::new();
            for t in &req.tools {
                let mut x = json!({"name":t.get("name").cloned().unwrap_or(Value::Null),"description":t.get("description").cloned().unwrap_or(Value::Null),"input_schema":t.get("parameters").cloned().unwrap_or_else(||json!({"type":"object","properties":{}}))});
                // Eager input streaming is only valid for adaptive-thinking models.
                if adapt {
                    x["eager_input_streaming"] = json!(true);
                }
                if let Some(obj) = x.as_object_mut() {
                    obj.retain(|_, v| !v.is_null());
                }
                tools.push(x);
            }
            if let Some(last) = tools.last_mut() {
                last["cache_control"] = json!({"type":"ephemeral"});
            }
            body["tools"] = json!(tools);
            if cfg.get("parallel_tool_calls").and_then(Value::as_bool) == Some(false) {
                body["tool_choice"] = json!({"type":"auto","disable_parallel_tool_use":true});
            }
        }
        let effort_raw = cfg
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .unwrap_or("medium");
        let effort_off = matches!(effort_raw, "none" | "off");
        if adapt {
            if !effort_off {
                body["thinking"] = json!({"type":"adaptive"});
                if cfg.get("reasoning_summary").is_some() {
                    body["thinking"]["display"] = json!("summarized");
                }
                body["output_config"] = json!({"effort":effort_raw});
            }
        } else {
            if let Some(e) = cfg
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .filter(|e| !matches!(*e, "none" | "off"))
            {
                let budget = if e == "low" {
                    2048
                } else if e == "medium" {
                    8192
                } else {
                    16384
                };
                body["thinking"] = json!({"type":"enabled","budget_tokens":budget});
            }
        }
        if let Some(extra) = cfg.get("request_extra").and_then(Value::as_object) {
            for (k, v) in extra {
                body[k] = v.clone();
            }
        }
        (body, points)
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &'static str {
        ANTHROPIC
    }
    fn api_base(&self) -> &'static str {
        "https://api.anthropic.com"
    }
    fn api_key_env(&self) -> &'static str {
        "ANTHROPIC_API_KEY"
    }
    fn image_part(&self) -> &'static str {
        "an image block"
    }

    fn user(&self, parts: &[Value]) -> Value {
        let content=parts.iter().map(|p|match p.get("type").and_then(Value::as_str){
            Some("input_text")=>json!({"type":"text","text":p.get("text").cloned().unwrap_or(Value::Null)}),
            Some("input_image")=>{
                let url=p.get("image_url").and_then(Value::as_str).unwrap_or("");
                if let Some((media,data))=data_url(url) { json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}}) }
                else { json!({"type":"text","text":"[image omitted: only base64 data URLs can be sent to Anthropic]"}) }
            },
            _=>p.clone(),
        }).collect::<Vec<_>>();
        json!({"role":"user","content":content})
    }
    fn note(&self, text: &str) -> Value {
        json!({"role":"user","content":[{"type":"text","text":text}]})
    }
    fn add_note_for_model(&self, items: &mut Vec<Value>, text: &str, model: &str, api_base: &str) {
        // Gateways never receive mid-conversation system messages, so the transcript does
        // not grow them either: keeping the note in plain user form from the start avoids a
        // wire/transcript shape mismatch on every later turn.
        // An unset api_base means the provider default — api.anthropic.com itself.
        let effective = if api_base.trim().is_empty() {
            "https://api.anthropic.com"
        } else {
            api_base
        };
        let direct = super::api_host(effective) == "api.anthropic.com";
        let takes_system = direct && takes_system(model);
        let existing_system = items
            .last()
            .filter(|i| i.get("role").and_then(Value::as_str) == Some("system"))
            .and_then(|i| i.get("content"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if takes_system && let Some(existing) = existing_system {
            let merged = format!("{existing}\n{text}");
            if let Some(i) = items.last_mut() {
                i["content"] = json!(merged);
            }
        } else if takes_system
            && items
                .last()
                .and_then(|i| i.get("role"))
                .and_then(Value::as_str)
                == Some("user")
        {
            items.push(json!({"role":"system","content":text}));
        } else {
            items.push(self.note(text));
        }
    }
    fn tool_result(&self, call_id: &str, output: &str) -> Value {
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":call_id,"content":output}]})
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        let answered: std::collections::HashSet<String> = items
            .iter()
            .flat_map(|i| {
                i.get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            })
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            .filter_map(|b| {
                b.get("tool_use_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        let mut out = Vec::new();
        let mut pending = Vec::new();
        let mut added = 0;
        for it in items.iter().chain([&Value::Null]) {
            let has_tool_result = !it.is_null()
                && it
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|a| {
                        a.iter()
                            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                    });
            if !pending.is_empty() && !has_tool_result {
                let blocks = pending
                    .drain(..)
                    .map(|c: String| json!({"type":"tool_result","tool_use_id":c,"content":text}))
                    .collect::<Vec<_>>();
                added += blocks.len();
                out.push(json!({"role":"user","content":blocks}));
            }
            if !it.is_null() {
                out.push(it.clone());
            }
            if let Some(arr) = it.get("content").and_then(Value::as_array) {
                for b in arr {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use")
                        && let Some(id) = b.get("id").and_then(Value::as_str)
                        && !answered.contains(id)
                    {
                        pending.push(id.to_string());
                    }
                }
            }
        }
        *items = out;
        added
    }

    fn digest(&self, resp: &Value, keep_reasoning: bool) -> super::Digest {
        let mut kept = Vec::new();
        let mut text = String::new();
        for b in resp
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => text += b.get("text").and_then(Value::as_str).unwrap_or(""),
                Some("thinking") | Some("redacted_thinking") if !keep_reasoning => continue,
                _ => {}
            }
            kept.push(b);
        }
        let calls=resp.get("content").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter(|b|b.get("type").and_then(Value::as_str)==Some("tool_use")).map(|b|json!({"call_id":b.get("id").cloned().unwrap_or(Value::Null),"name":b.get("name").cloned().unwrap_or(Value::Null),"arguments":serde_json::to_string(b.get("input").unwrap_or(&json!({}))).unwrap_or_else(|_|"{}".into())})).collect();
        (
            vec![json!({"role":"assistant","content":kept})],
            calls,
            text,
        )
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        let mut answered = std::collections::HashSet::new();
        let mut calls = Vec::new();
        for it in items {
            for b in it
                .get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                match b.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        if let Some(id) = b.get("id").and_then(Value::as_str) {
                            calls.push(id.to_string())
                        }
                    }
                    Some("tool_result") => {
                        if let Some(id) = b.get("tool_use_id").and_then(Value::as_str) {
                            answered.insert(id.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        calls
            .into_iter()
            .filter(|id| !answered.contains(id))
            .collect()
    }

    fn strip_images(&self, items: &mut [Value]) -> usize {
        let mut n = 0;
        for it in items {
            if let Some(arr) = it.get_mut("content").and_then(Value::as_array_mut) {
                for b in arr {
                    if b.get("type").and_then(Value::as_str) == Some("image") {
                        *b = json!({"type":"text","text":super::IMAGE_REMOVED});
                        n += 1;
                    }
                }
            }
        }
        n
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        let mut n = 0;
        for it in items {
            if let Some(arr) = it.get_mut("content").and_then(Value::as_array_mut) {
                let before = arr.len();
                arr.retain(|b| {
                    !matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("thinking" | "redacted_thinking")
                    )
                });
                n += before - arr.len();
            }
        }
        n
    }

    async fn send(&self, req: ProviderRequest) -> Result<Value, ProviderError> {
        let cfg = req.cfg.clone();
        let base = cfg
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or(self.api_base())
            .trim_end_matches('/');
        let url = format!("{base}/v1/messages");
        let (body, points) = Self::body_with_points(&req);
        req.record_request(&body, "messages", Some(points));
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        headers.insert("anthropic-version", "2023-06-01".parse().unwrap());
        if let Some(token) = &req.token {
            headers.insert(
                "x-api-key",
                token
                    .parse()
                    .map_err(|_| ProviderError::Other("invalid API key header".into()))?,
            );
        }
        if super::prompt_cache_enabled(&cfg) {
            let canonical = super::canonical_session_id(&req.session_id);
            for name in Self::affinity_header_plan(&super::api_host(base)) {
                if let Ok(v) = canonical.parse() {
                    headers.insert(name, v);
                }
            }
        }
        let response = client()
            .post(&url)
            .headers(headers)
            .json(&body)
            .send()
            .await
            .map_err(|e| {
                if req.cancel.is_cancelled() {
                    ProviderError::Cancelled
                } else {
                    ProviderError::Network(e.to_string())
                }
            })?;
        let status = response.status();
        if !status.is_success() {
            let retry_after = super::retry_after(response.headers());
            let body = response.text().await.unwrap_or_default();
            return Err(ProviderError::Http {
                status: status.as_u16(),
                body,
                retry_after,
            });
        }
        let ctype = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if sse::is_event_stream(ctype.as_deref()) {
            let mut blocks: Vec<Value> = Vec::new();
            let mut active: usize = 0;
            let mut jsonbuf = String::new();
            let mut input_usage: Option<Value> = None;
            let mut usage = None;
            let mut stop = None;
            let mut saw = false;
            let mut dec = SseDecoder::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = idle_next(
                &mut stream,
                req.cfg
                    .get("stream_idle_timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(300_000),
            )
            .await
            {
                if req.cancel.is_cancelled() {
                    return Err(ProviderError::Cancelled);
                }
                let chunk = chunk.map_err(|e| ProviderError::Network(e.to_string()))?;
                for ev in dec.push(&chunk) {
                    let Some(d) = sse::json_event_data(&ev) else {
                        continue;
                    };
                    saw = true;
                    let kind = d.get("type").and_then(Value::as_str).unwrap_or("");
                    req.emit(kind, d.clone());
                    match kind {
                        "message_start" => {
                            if let Some(u) = d.get("message").and_then(|m| m.get("usage")).cloned()
                            {
                                input_usage = Some(u);
                            }
                        }
                        "content_block_start" => {
                            active = d
                                .get("index")
                                .and_then(Value::as_u64)
                                .unwrap_or(blocks.len() as u64)
                                as usize;
                            jsonbuf.clear();
                            if let Some(b) = d.get("content_block").cloned() {
                                while blocks.len() <= active {
                                    blocks.push(json!(null));
                                }
                                blocks[active] = b;
                            }
                        }
                        "content_block_delta" => {
                            if let Some(delta) = d.get("delta") {
                                match delta.get("type").and_then(Value::as_str) {
                                    Some("text_delta") => {
                                        if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                            req.emit(
                                                "response.output_text.delta",
                                                json!({"delta":t}),
                                            );
                                        }
                                        if let Some(t) = delta.get("text").and_then(Value::as_str)
                                            && let Some(b) = blocks.get_mut(active)
                                        {
                                            b["text"] = json!(format!(
                                                "{}{}",
                                                b.get("text").and_then(Value::as_str).unwrap_or(""),
                                                t
                                            ));
                                        }
                                    }
                                    Some("thinking_delta") => {
                                        if let Some(t) =
                                            delta.get("thinking").and_then(Value::as_str)
                                        {
                                            req.emit(
                                                "response.reasoning.delta",
                                                json!({"delta":t}),
                                            );
                                        }
                                        if let Some(t) =
                                            delta.get("thinking").and_then(Value::as_str)
                                            && let Some(b) = blocks.get_mut(active)
                                        {
                                            b["thinking"] = json!(format!(
                                                "{}{}",
                                                b.get("thinking")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or(""),
                                                t
                                            ));
                                        }
                                    }
                                    Some("input_json_delta") => jsonbuf.push_str(
                                        delta
                                            .get("partial_json")
                                            .and_then(Value::as_str)
                                            .unwrap_or(""),
                                    ),
                                    Some("signature_delta") => {
                                        if let Some(sig) =
                                            delta.get("signature").and_then(Value::as_str)
                                            && let Some(b) = blocks.get_mut(active)
                                        {
                                            b["signature"] = json!(format!(
                                                "{}{}",
                                                b.get("signature")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or(""),
                                                sig
                                            ));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                        "content_block_stop" => {
                            if let Some(b) = blocks.get_mut(active)
                                && b.get("type").and_then(Value::as_str) == Some("tool_use")
                            {
                                b["input"] =
                                    serde_json::from_str(&jsonbuf).unwrap_or_else(|_| json!({}));
                            }
                            jsonbuf.clear();
                        }
                        "message_delta" => {
                            if let Some(u) = d.get("usage").cloned() {
                                usage = Some(u)
                            }
                            if let Some(s) = d
                                .get("delta")
                                .and_then(|x| x.get("stop_reason"))
                                .and_then(Value::as_str)
                            {
                                stop = Some(s.to_string());
                            }
                        }
                        "message_stop" => break,
                        "error" => {
                            return Err(ProviderError::StreamFailure {
                                code: d
                                    .get("error")
                                    .and_then(|e| e.get("type"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                body: d.to_string(),
                                retry_after: None,
                            });
                        }
                        _ => {}
                    }
                }
                if stop.is_some() {
                    break;
                }
            }
            for ev in dec.finish() {
                if let Some(d) = sse::json_event_data(&ev) {
                    if let Some(u) = d.get("usage").cloned() {
                        usage = Some(u);
                    }
                    if d.get("type").and_then(Value::as_str) == Some("message_delta")
                        && let Some(st) = d
                            .get("delta")
                            .and_then(|x| x.get("stop_reason"))
                            .and_then(Value::as_str)
                    {
                        stop = Some(st.to_string());
                    }
                    if d.get("type").and_then(Value::as_str) == Some("message_stop")
                        && stop.is_none()
                    {
                        stop = Some("end_turn".to_string());
                    }
                }
            }
            if !saw || stop.is_none() {
                return Err(ProviderError::StreamInterrupted(
                    "the stream ended before message_stop".into(),
                ));
            }
            blocks.retain(|b| !b.is_null());
            let mut out = json!({"status":if stop.as_deref()==Some("max_tokens"){"incomplete"}else{"completed"},"content":blocks,"model":req.cfg.get("model").cloned().unwrap_or(Value::Null),"stop_reason":stop});
            if input_usage.is_some() || usage.is_some() {
                let mut merged = input_usage
                    .and_then(|u| u.as_object().cloned())
                    .unwrap_or_default();
                if let Some(u) = usage.and_then(|u| u.as_object().cloned()) {
                    for (k, v) in u {
                        merged.insert(k, v);
                    }
                }
                out["usage"] = Value::Object(merged);
            }
            return Ok(out);
        }
        let text = response
            .text()
            .await
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        let raw: Value = serde_json::from_str(&text).map_err(|e| {
            ProviderError::StreamInterrupted(format!(
                "the API returned a response that could not be parsed ({e})"
            ))
        })?;
        if raw.get("error").is_some() {
            return Err(ProviderError::StreamFailure {
                code: raw
                    .get("error")
                    .and_then(|e| e.get("type"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                body: text,
                retry_after: None,
            });
        }
        let mut out = raw;
        let stop = out
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("end_turn")
            .to_string();
        out["status"] = json!(if stop == "max_tokens" {
            "incomplete"
        } else {
            "completed"
        });
        Ok(out)
    }
}
