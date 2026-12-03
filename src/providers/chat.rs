use super::sse::{self, SseDecoder};
use super::{CHAT, Provider, ProviderError, ProviderRequest, deployment, error_code, plain};
use async_trait::async_trait;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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

pub struct ChatProvider;

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| reqwest::Client::builder().build().expect("reqwest client"))
}

fn host(cfg: &Value) -> String {
    url::Url::parse(cfg.get("api_base").and_then(Value::as_str).unwrap_or(""))
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn slug(cfg: &Value) -> String {
    cfg.get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn local_host(h: &str) -> bool {
    h.is_empty()
        || h == "localhost"
        || h == "127.0.0.1"
        || h == "::1"
        || h.starts_with("192.168.")
        || h.starts_with("10.")
        || h.ends_with(".local")
        || h.parse::<std::net::IpAddr>().ok().is_some_and(|ip| {
            ip.is_loopback()
                || (match ip {
                    std::net::IpAddr::V4(v) => v.is_private(),
                    _ => false,
                })
        })
}

fn chat_effort(effort: Option<&str>, h: &str, sl: &str) -> Value {
    let Some(effort) = effort.filter(|e| !e.is_empty()) else {
        return json!({});
    };
    let eff = effort.to_string();
    let off = matches!(eff.as_str(), "none" | "off");
    let mut out = serde_json::Map::new();
    let known = |suffixes: &[&str]| {
        suffixes
            .iter()
            .any(|s| h.ends_with(s) || h == s.trim_start_matches('.'))
    };
    if h.contains("openrouter.ai") {
        out.insert(
            "reasoning".into(),
            json!({"effort": if off {"none"} else {eff.as_str()}}),
        );
    } else if known(&["deepseek.com", "api.deepseek.com"]) {
        if off {
            out.insert("thinking".into(), json!({"type":"disabled"}));
        } else {
            out.insert("thinking".into(), json!({"type":"enabled"}));
            if sl.starts_with("deepseek-v4") || sl.starts_with("deepseek-flash") {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        }
    } else if known(&[
        "moonshot.ai",
        "moonshot.cn",
        "kimi.ai",
        "kimi.com",
        "api.moonshot.ai",
        "api.moonshot.cn",
    ]) {
        if sl.starts_with("kimi-k3") {
            if !off {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        } else if sl.starts_with("kimi-k2.7") {
            out.insert("thinking".into(), json!({"type":"enabled"}));
        } else if sl.starts_with("kimi-k2.5") || sl.starts_with("kimi-k2.6") {
            out.insert(
                "thinking".into(),
                json!({"type":if off {"disabled"} else {"enabled"}}),
            );
        }
    } else if known(&["bigmodel.cn", "z.ai", "api.z.ai", "open.bigmodel.cn"]) {
        if sl.starts_with("glm-5.3") {
            out.insert("thinking".into(), json!({"type":"enabled"}));
            if !off {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        } else {
            out.insert(
                "thinking".into(),
                json!({"type":if off {"disabled"} else {"enabled"}}),
            );
        }
    } else if known(&[
        "minimax.io",
        "minimax.cn",
        "minimaxi.com",
        "api.minimax.io",
        "api.minimax.cn",
    ]) {
        if sl.starts_with("minimax-m3") && !sl.starts_with("minimax-m3.1") {
            out.insert(
                "thinking".into(),
                json!({"type":if off {"disabled"} else {"adaptive"}}),
            );
        }
    } else if known(&[
        "aliyuncs.com",
        "qwencloud.com",
        "dashscope.aliyuncs.com",
        "dashscope-intl.aliyuncs.com",
    ]) {
        out.insert("enable_thinking".into(), json!(!off));
        if !off && (sl.starts_with("qwen3.8") || sl.starts_with("qwen4")) {
            out.insert("reasoning_effort".into(), json!(eff));
        }
    } else if known(&["mistral.ai", "api.mistral.ai"]) {
        if sl.starts_with("mistral-large-4") {
            if !off {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        } else if sl.starts_with("mistral-medium") {
            out.insert(
                "reasoning_effort".into(),
                json!(if off { "none" } else { eff.as_str() }),
            );
        }
    } else if known(&["groq.com", "api.groq.com"])
        && (sl.starts_with("gpt-oss") || sl.starts_with("qwen3"))
    {
        if !(off && sl.starts_with("gpt-oss")) {
            out.insert(
                "reasoning_effort".into(),
                json!(if off { "none" } else { eff.as_str() }),
            );
        }
    } else if h.contains("generativelanguage.googleapis.com") {
        if !off {
            out.insert("reasoning_effort".into(), json!(eff));
        }
    } else if h == "api.openai.com"
        && (sl.starts_with('o') || sl.starts_with("gpt-5") || sl.starts_with("gpt-6"))
    {
        out.insert("reasoning_effort".into(), json!(eff));
    }
    Value::Object(out)
}

fn sends_reasoning(setting: Option<&Value>, h: &str, sl: &str, items: &[Value]) -> (bool, bool) {
    let interleaved_hosts = [
        "deepseek.com",
        "moonshot.ai",
        "moonshot.cn",
        "kimi.ai",
        "kimi.com",
        "bigmodel.cn",
        "z.ai",
        "minimax.io",
        "minimax.cn",
        "minimaxi.com",
        "aliyuncs.com",
    ];
    let host_interleaved = interleaved_hosts.iter().any(|x| h.ends_with(x));
    let slug_interleaved = !local_host(h)
        && (sl.starts_with("deepseek-reasoner")
            || sl.starts_with("deepseek-v4")
            || sl.starts_with("kimi-k")
            || sl.starts_with("glm-")
            || sl.starts_with("minimax-m")
            || sl.starts_with("qwen"));
    let details = items.iter().any(|i| i.get("reasoning_details").is_some());
    let fill_empty = interleaved_hosts[..6].iter().any(|x| h.ends_with(x))
        || (!local_host(h)
            && (sl.starts_with("deepseek-reasoner")
                || sl.starts_with("deepseek-v4")
                || sl.starts_with("kimi-k")
                || sl.starts_with("glm-")));
    match setting {
        Some(Value::Bool(true)) => (true, fill_empty),
        Some(Value::Bool(false)) => (false, false),
        Some(Value::String(s)) if matches!(s.as_str(), "on" | "true" | "always") => {
            (true, fill_empty)
        }
        Some(Value::String(s)) if matches!(s.as_str(), "off" | "false" | "never") => (false, false),
        _ => (
            host_interleaved || slug_interleaved || details || h.contains("openrouter.ai"),
            fill_empty,
        ),
    }
}

fn mistral_id(raw: &str) -> String {
    let digest = crate::fs_util::sha256_hex(raw.as_bytes());
    let mut out = String::new();
    for c in digest.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        }
        if out.len() == 9 {
            break;
        }
    }
    if out.len() < 9 {
        out.push_str(&"0".repeat(9 - out.len()));
    }
    out
}

pub fn to_chat(
    items: &[Value],
    send_reasoning: bool,
    fill_empty: bool,
    mistral: bool,
) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for it in items {
        if it.get("type").and_then(Value::as_str) == Some("reasoning") {
            continue;
        }
        if it.get("type").and_then(Value::as_str) == Some("function_call") {
            let mut call = json!({"id":it.get("call_id").cloned().unwrap_or(Value::Null),"type":"function","function":{"name":it.get("name").cloned().unwrap_or(Value::Null),"arguments":it.get("arguments").and_then(Value::as_str).unwrap_or("{}")}});
            if mistral {
                call["id"] = json!(mistral_id(
                    call.get("id").and_then(Value::as_str).unwrap_or("")
                ));
            }
            if out
                .last()
                .and_then(|l| l.get("role"))
                .and_then(Value::as_str)
                == Some("assistant")
                && let Some(tc) = out
                    .last_mut()
                    .and_then(|l| l.get_mut("tool_calls"))
                    .and_then(Value::as_array_mut)
            {
                tc.push(call);
                continue;
            }
            out.push(json!({"role":"assistant","content":"","tool_calls":[call]}));
            continue;
        }
        if it.get("type").and_then(Value::as_str) == Some("function_call_output") {
            let mut cid = it
                .get("call_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if mistral {
                cid = mistral_id(&cid);
            }
            out.push(json!({"role":"tool","tool_call_id":cid,"content":it.get("output").cloned().unwrap_or(Value::Null)}));
            continue;
        }
        if it.get("role").and_then(Value::as_str) == Some("tool") {
            let mut cid = it
                .get("tool_call_id")
                .or_else(|| it.get("call_id"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if mistral {
                cid = mistral_id(&cid);
            }
            out.push(json!({"role":"tool","tool_call_id":cid,"content":it.get("content").cloned().unwrap_or(Value::Null)}));
            continue;
        }
        if it.get("role").and_then(Value::as_str) == Some("assistant") {
            let mut x = it.clone();
            if let Some(obj) = x.as_object_mut() {
                if !send_reasoning {
                    obj.remove("reasoning_content");
                    obj.remove("reasoning_details");
                    obj.remove("reasoning");
                }
                for key in ["type", "id", "status", "phase"] {
                    obj.remove(key);
                }
                if obj.get("reasoning_content").is_none()
                    && fill_empty
                    && obj.get("tool_calls").is_some()
                {
                    obj.insert("reasoning_content".into(), json!(""));
                }
                if mistral
                    && let Some(arr) = obj.get_mut("tool_calls").and_then(Value::as_array_mut)
                {
                    for c in arr {
                        if let Some(id) = c.get("id").and_then(Value::as_str) {
                            c["id"] = json!(mistral_id(id));
                        }
                    }
                }
            }
            out.push(x);
            continue;
        }
        let content = it.get("content").cloned().unwrap_or(Value::Null);
        let mut x = if content.is_string() {
            json!({"role":it.get("role").cloned().unwrap_or_else(|| json!("user")),"content":content})
        } else {
            let parts = content.as_array().cloned().unwrap_or_default().into_iter().map(|p| {
                match p.get("type").and_then(Value::as_str) {
                    Some("input_text") => json!({"type":"text","text":p.get("text").cloned().unwrap_or(Value::Null)}),
                    Some("input_image") => json!({"type":"image_url","image_url":{"url":p.get("image_url").cloned().unwrap_or(Value::Null)}}),
                    _ => p,
                }
            }).collect::<Vec<_>>();
            json!({"role":it.get("role").cloned().unwrap_or_else(|| json!("user")),"content":parts})
        };
        if let Some(obj) = x.as_object_mut() {
            for key in ["type", "id", "status", "phase"] {
                obj.remove(key);
            }
        }
        if mistral
            && x.get("role").and_then(Value::as_str) == Some("user")
            && out
                .last()
                .and_then(|l| l.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        {
            out.push(json!({"role":"assistant","content":"Done."}));
        }
        out.push(x);
    }
    // Normalize strict role alternation for compatible gateways by folding adjacent same-role messages.
    let mut normalized: Vec<Value> = Vec::new();
    for item in out {
        let same_role = normalized.last().zip(Some(&item)).is_some_and(|(a, b)| {
            a.get("role") == b.get("role")
                && a.get("tool_calls").is_none()
                && b.get("tool_calls").is_none()
                && a.get("role").and_then(Value::as_str) != Some("tool")
                && b.get("role").and_then(Value::as_str) != Some("tool")
        });
        if same_role {
            let a = normalized.last_mut().unwrap();
            let ac = a.get("content").cloned().unwrap_or(Value::Null);
            let bc = item.get("content").cloned().unwrap_or(Value::Null);
            if ac.is_array() || bc.is_array() {
                let mut merged = ac.as_array().cloned().unwrap_or_else(|| {
                    if ac.as_str().is_some_and(|t| !t.is_empty()) {
                        vec![json!({"type":"text","text":ac})]
                    } else {
                        Vec::new()
                    }
                });
                let bparts = bc.as_array().cloned().unwrap_or_else(|| {
                    if bc.as_str().is_some_and(|t| !t.is_empty()) {
                        vec![json!({"type":"text","text":bc})]
                    } else {
                        Vec::new()
                    }
                });
                merged.extend(bparts);
                a["content"] = json!(merged);
            } else {
                let at = plain(&ac);
                let bt = plain(&bc);
                a["content"] = json!(format!("{at}\n\n{bt}"));
            }
        } else {
            normalized.push(item);
        }
    }
    normalized
}

impl ChatProvider {
    /// `x-session-id` always: OpenAI-compatible gateways (LiteLLM, vLLM, local proxies) key
    /// their KV affinity on it. `session_id` as well for proxies that mirror the Responses
    /// header — except on OpenRouter, which rejects or strips unknown headers.
    pub fn affinity_header_plan(host: &str) -> Vec<&'static str> {
        let mut out = vec!["x-session-id"];
        if !host.contains("openrouter.ai") {
            out.push("session_id");
        }
        out
    }

    pub fn body(req: &ProviderRequest) -> Value {
        let cfg = &req.cfg;
        let h = host(cfg);
        let sl = slug(cfg);
        let mistral = h.ends_with("mistral.ai");
        let (sendr, fill) = sends_reasoning(cfg.get("send_reasoning"), &h, &sl, &req.items);
        let mut messages = vec![json!({"role":"system","content":req.prompt})];
        messages.extend(to_chat(&req.items, sendr, fill, mistral));
        let mut tools = Vec::new();
        for t in &req.tools {
            if t.get("type").and_then(Value::as_str) == Some("function") {
                let mut x = t.clone();
                if let Some(obj) = x.as_object_mut() {
                    for k in ["cache_control", "defer_loading", "type"] {
                        obj.remove(k);
                    }
                }
                tools.push(json!({"type":"function","function":x}));
            }
        }
        let mut body = json!({
            "model": deployment(cfg.get("model").and_then(Value::as_str).unwrap_or(""), cfg.get("accounts")),
            "messages": messages,
            "stream": cfg.get("stream").and_then(Value::as_bool).unwrap_or(true),
        });
        if !tools.is_empty() {
            body["tools"] = json!(tools);
            body["parallel_tool_calls"] = json!(
                cfg.get("parallel_tool_calls")
                    .and_then(Value::as_bool)
                    .unwrap_or(true)
            );
        }
        if cfg.get("stream").and_then(Value::as_bool).unwrap_or(true) {
            body["stream_options"] = json!({"include_usage": true});
        }
        let max_key = if sl.starts_with('o') || sl.starts_with("gpt-5") || sl.starts_with("gpt-6") {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        if let Some(max) = cfg.get("max_output_tokens").and_then(Value::as_u64) {
            body[max_key] = json!(max);
        }
        for (k, v) in chat_effort(cfg.get("reasoning_effort").and_then(Value::as_str), &h, &sl)
            .as_object()
            .cloned()
            .unwrap_or_default()
        {
            body[k] = v;
        }
        if let Some(extra) = cfg.get("request_extra").and_then(Value::as_object) {
            for (k, v) in extra {
                body[k] = v.clone();
            }
        }
        body
    }

    fn assistant_message(
        content: &str,
        reasoning: &str,
        details: Option<Value>,
        calls: Vec<Value>,
        mistral: bool,
    ) -> Value {
        let mut m = json!({"role":"assistant","content":content});
        if !reasoning.is_empty() {
            m["reasoning_content"] = json!(reasoning);
        }
        if let Some(d) = details {
            m["reasoning_details"] = d;
        }
        if !calls.is_empty() {
            let mut fixed = Vec::new();
            for mut c in calls {
                if mistral && let Some(id) = c.get("id").and_then(Value::as_str) {
                    c["id"] = json!(mistral_id(id));
                }
                fixed.push(c);
            }
            m["tool_calls"] = json!(fixed);
        }
        m
    }

    fn finish_error(finish: Option<&str>, refusal: bool) -> Option<(Option<String>, String)> {
        match finish {
            Some("error") => Some((
                Some("error".into()),
                "the chat completion stream ended with finish_reason=\"error\"".into(),
            )),
            Some("content_filter") => {
                Some((Some("content_filter".into()), "content_filter".into()))
            }
            _ if refusal => Some((Some("content_filter".into()), "content_filter".into())),
            _ => None,
        }
    }
}

#[derive(Clone)]
struct PartialCall {
    id: Option<String>,
    name: Option<String>,
    args: String,
    extra: serde_json::Map<String, Value>,
}

#[async_trait]
impl Provider for ChatProvider {
    fn name(&self) -> &'static str {
        CHAT
    }
    fn api_base(&self) -> &'static str {
        ""
    }
    fn api_key_env(&self) -> &'static str {
        "OPENAI_API_KEY"
    }
    fn image_part(&self) -> &'static str {
        "an image_url part"
    }

    fn user(&self, parts: &[Value]) -> Value {
        if parts
            .iter()
            .all(|p| p.get("type").and_then(Value::as_str) == Some("input_text"))
        {
            json!({"role":"user","content":parts.iter().filter_map(|p|p.get("text").and_then(Value::as_str)).collect::<String>()})
        } else {
            let cparts = parts.iter().map(|p| match p.get("type").and_then(Value::as_str) {
                Some("input_text") => json!({"type":"text","text":p.get("text").cloned().unwrap_or(Value::Null)}),
                Some("input_image") => json!({"type":"image_url","image_url":{"url":p.get("image_url").cloned().unwrap_or(Value::Null)}}),
                _ => p.clone(),
            }).collect::<Vec<_>>();
            json!({"role":"user","content":cparts})
        }
    }
    fn note(&self, text: &str) -> Value {
        json!({"role":"user","content":text})
    }
    fn tool_result(&self, call_id: &str, output: &str) -> Value {
        json!({"role":"tool","tool_call_id":call_id,"content":output})
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        let have: HashSet<String> = items
            .iter()
            .filter(|i| i.get("role").and_then(Value::as_str) == Some("tool"))
            .filter_map(|i| {
                i.get("tool_call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        let mut out = Vec::new();
        let mut pending: Vec<String> = Vec::new();
        let mut added = 0;
        for it in items.iter().chain([&Value::Null]) {
            let is_toolish = it.get("role").and_then(Value::as_str) == Some("tool")
                || it.get("tool_calls").is_some();
            if !pending.is_empty() && !is_toolish {
                for c in pending.drain(..) {
                    out.push(self.tool_result(&c, text));
                    added += 1;
                }
            }
            if !it.is_null() {
                out.push(it.clone());
            }
            if let Some(calls) = it.get("tool_calls").and_then(Value::as_array) {
                for c in calls {
                    if let Some(id) = c.get("id").and_then(Value::as_str)
                        && !have.contains(id)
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
        let choice = resp
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let message = if resp.get("output").and_then(Value::as_array).is_some() {
            resp.get("output")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or_else(|| json!({"role":"assistant","content":""}))
        } else {
            choice
                .get("message")
                .cloned()
                .unwrap_or_else(|| json!({"role":"assistant","content":""}))
        };
        let mut m = message.clone();
        if !keep_reasoning && let Some(obj) = m.as_object_mut() {
            obj.remove("reasoning_content");
            obj.remove("reasoning_details");
            obj.remove("reasoning");
        }
        let calls = m.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().map(|c| json!({"call_id":c.get("id").cloned().unwrap_or(Value::Null),"name":c.get("function").and_then(|f|f.get("name")).cloned().unwrap_or(Value::Null),"arguments":c.get("function").and_then(|f|f.get("arguments")).and_then(Value::as_str).unwrap_or("{}")})).collect::<Vec<_>>();
        let text = m.get("content").map(plain).unwrap_or_default();
        (vec![m], calls, text)
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        let answered: HashSet<_> = items
            .iter()
            .filter(|i| i.get("role").and_then(Value::as_str) == Some("tool"))
            .filter_map(|i| i.get("tool_call_id").and_then(Value::as_str))
            .collect();
        let mut out = Vec::new();
        for it in items {
            if let Some(calls) = it.get("tool_calls").and_then(Value::as_array) {
                for c in calls {
                    if let Some(id) = c.get("id").and_then(Value::as_str)
                        && !answered.contains(id)
                    {
                        out.push(id.to_string());
                    }
                }
            }
        }
        out
    }

    fn strip_images(&self, items: &mut [Value]) -> usize {
        let mut n = 0;
        for it in items {
            if let Some(arr) = it.get_mut("content").and_then(Value::as_array_mut) {
                for p in arr {
                    if p.get("type").and_then(Value::as_str) == Some("image_url") {
                        *p = json!({"type":"text","text":super::IMAGE_REMOVED});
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
            if let Some(obj) = it.as_object_mut() {
                for k in ["reasoning_content", "reasoning_details", "reasoning"] {
                    if obj.remove(k).is_some() {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    async fn send(&self, req: ProviderRequest) -> Result<Value, ProviderError> {
        let cfg = req.cfg.clone();
        let base = cfg
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/');
        let url = format!("{base}/chat/completions");
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );
        if let Some(token) = &req.token {
            headers.insert(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {token}")
                    .parse()
                    .map_err(|_| ProviderError::Other("invalid authorization header".into()))?,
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
        let mut body = Self::body(&req);
        req.record_request(&body, "messages", None);
        let response = client()
            .post(&url)
            .headers(headers.clone())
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
            let mut text = response.text().await.unwrap_or_default();
            // If an OpenAI-compatible endpoint rejects stream_options entirely, retry once without it before giving up.
            if matches!(status.as_u16(), 400 | 422) && body.get("stream_options").is_some() {
                body.as_object_mut().unwrap().remove("stream_options");
                req.record_request(&body, "messages", None);
                // Reuse the original headers verbatim: they already carry content-type, auth,
                // and the session-affinity headers this retry must not silently drop.
                let headers2 = headers.clone();
                let response2 = client()
                    .post(&url)
                    .headers(headers2)
                    .json(&body)
                    .send()
                    .await
                    .map_err(|e| ProviderError::Network(e.to_string()))?;
                let status2 = response2.status();
                let retry_after2 = super::retry_after(response2.headers());
                if status2.is_success() {
                    return Self::read_success(req, response2).await;
                }
                text = response2.text().await.unwrap_or_default();
                return Err(ProviderError::Http {
                    status: status2.as_u16(),
                    body: text,
                    retry_after: retry_after2,
                });
            }
            return Err(ProviderError::Http {
                status: status.as_u16(),
                body: text,
                retry_after,
            });
        }
        Self::read_success(req, response).await
    }
}

impl ChatProvider {
    async fn read_success(
        req: ProviderRequest,
        response: reqwest::Response,
    ) -> Result<Value, ProviderError> {
        let ctype = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if sse::is_event_stream(ctype.as_deref()) {
            let mut content = String::new();
            let mut reasoning = String::new();
            let mut details: Option<Value> = None;
            let mut active: HashMap<usize, PartialCall> = HashMap::new();
            let mut wire_to_slot: HashMap<usize, usize> = HashMap::new();
            let mut done: Vec<PartialCall> = Vec::new();
            let mut usage: Option<Value> = None;
            let mut finish: Option<String> = None;
            let mut refusal = false;
            let mut saw_any = false;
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
                    saw_any = true;
                    if let Some(err) = d.get("error") {
                        return Err(ProviderError::StreamFailure {
                            code: error_code(&d.to_string()),
                            body: json!({"error":err}).to_string(),
                            retry_after: None,
                        });
                    }
                    if let Some(u) = d.get("usage").cloned() {
                        usage = Some(u);
                    }
                    let Some(ch) = d
                        .get("choices")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                    else {
                        continue;
                    };
                    if let Some(f) = ch.get("finish_reason").and_then(Value::as_str) {
                        finish = Some(f.to_string());
                    }
                    let delta = ch
                        .get("delta")
                        .or_else(|| ch.get("message"))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    if let Some(c) = delta.get("content").and_then(Value::as_str) {
                        content += c;
                        req.emit("response.output_text.delta", json!({"delta":c}));
                    }
                    if let Some(r) = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .and_then(Value::as_str)
                    {
                        reasoning += r;
                        req.emit("response.reasoning.delta", json!({"delta":r}));
                    }
                    if delta.get("reasoning_details").is_some() {
                        details = delta.get("reasoning_details").cloned();
                    }
                    if delta
                        .get("refusal")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                    {
                        refusal = true;
                    }
                    if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                        for c in calls {
                            let idx = c.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                            let id = c.get("id").and_then(Value::as_str).map(str::to_string);
                            // Some gateways reuse the same wire index for a new call once a new id
                            // appears, and later argument chunks arrive with no id at all. Track
                            // wire-index -> slot so id-less chunks stay on the right call.
                            let key = match wire_to_slot.get(&idx).copied() {
                                Some(slot) => {
                                    let id_changed = id.is_some()
                                        && active.get(&slot).is_some_and(|p| {
                                            p.id.is_some() && p.id.as_deref() != id.as_deref()
                                        });
                                    if id_changed {
                                        if let Some(p) = active.remove(&slot) {
                                            done.push(p);
                                        }
                                        let used: HashSet<usize> = active.keys().copied().collect();
                                        let fresh = (0..).find(|i| !used.contains(i)).unwrap_or(0);
                                        wire_to_slot.insert(idx, fresh);
                                        fresh
                                    } else {
                                        slot
                                    }
                                }
                                None => {
                                    let slot = if active.contains_key(&idx) {
                                        let used: HashSet<usize> = active.keys().copied().collect();
                                        (0..).find(|i| !used.contains(i)).unwrap_or(0)
                                    } else {
                                        idx
                                    };
                                    wire_to_slot.insert(idx, slot);
                                    slot
                                }
                            };
                            let p = active.entry(key).or_insert_with(|| PartialCall {
                                id: None,
                                name: None,
                                args: String::new(),
                                extra: serde_json::Map::new(),
                            });
                            if let Some(id) = id {
                                p.id = Some(id);
                            }
                            if let Some(name) = c
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                            {
                                p.name = Some(name.to_string());
                            }
                            if let Some(args) = c
                                .get("function")
                                .and_then(|f| f.get("arguments"))
                                .and_then(Value::as_str)
                            {
                                p.args += args;
                            }
                            for (k, v) in c.as_object().cloned().unwrap_or_default() {
                                if !["index", "id", "type", "function"].contains(&k.as_str()) {
                                    p.extra.insert(k, v);
                                }
                            }
                        }
                    }
                }
            }
            for ev in dec.finish() {
                if let Some(d) = sse::json_event_data(&ev)
                    && let Some(u) = d.get("usage").cloned()
                {
                    usage = Some(u);
                }
            }
            let mut remaining: Vec<(usize, PartialCall)> = active.into_iter().collect();
            remaining.sort_by_key(|(index, _)| *index);
            done.extend(remaining.into_iter().map(|(_, call)| call));
            if let Some((code, msg)) = Self::finish_error(finish.as_deref(), refusal) {
                return Err(ProviderError::StreamFailure {
                    code,
                    body: msg,
                    retry_after: None,
                });
            }
            if !saw_any {
                return Err(ProviderError::StreamInterrupted(
                    "the stream ended before a completion".into(),
                ));
            }
            let h = host(&req.cfg);
            let calls=done.into_iter().filter(|p|p.name.is_some()||!p.args.is_empty()).map(|p|{
                let mut c=json!({"id":p.id.clone().unwrap_or_else(||format!("call_{}",&crate::fs_util::sha256_hex(p.args.as_bytes())[..8])),"type":"function","function":{"name":p.name.unwrap_or_else(||"bash".into()),"arguments":p.args}});
                for (k,v) in p.extra { c[k]=v; }
                c
            }).collect::<Vec<_>>();
            let msg = Self::assistant_message(
                &content,
                &reasoning,
                details,
                calls,
                h.ends_with("mistral.ai"),
            );
            let mut out = json!({"status":if finish.as_deref()==Some("length") {"incomplete"} else {"completed"},"output":[msg],"model":req.cfg.get("model").cloned().unwrap_or(Value::Null)});
            if finish.as_deref() == Some("length") {
                out["incomplete_details"] = json!({"reason":"max_output_tokens"});
            }
            if let Some(u) = usage {
                out["usage"] = u;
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
                code: error_code(&text),
                body: text.clone(),
                retry_after: None,
            });
        }
        let choice = raw
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let finish = choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("stop");
        if finish == "error" {
            return Err(ProviderError::StreamFailure {
                code: Some("error".into()),
                body: text,
                retry_after: None,
            });
        }
        let message = choice
            .get("message")
            .cloned()
            .unwrap_or_else(|| json!({"role":"assistant","content":""}));
        let mut out = json!({"status":if finish=="length" {"incomplete"} else {"completed"},"output":[message],"model":raw.get("model").cloned().unwrap_or_else(||req.cfg.get("model").cloned().unwrap_or(Value::Null))});
        if finish == "length" {
            out["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        if let Some(u) = raw.get("usage").cloned() {
            out["usage"] = u;
        }
        Ok(out)
    }
}
