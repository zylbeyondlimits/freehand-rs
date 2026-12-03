use super::sse::{self, SseDecoder};
use super::{Provider, ProviderError, ProviderRequest, RESPONSES, deployment, plain};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::sync::OnceLock;
use tokio_tungstenite::tungstenite::Message;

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

pub struct ResponsesProvider;

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| reqwest::Client::builder().build().expect("reqwest client"))
}

fn reasoning_capable(model: &str) -> bool {
    let slug = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    slug.starts_with("gpt-5")
        || slug.starts_with("gpt-6")
        || slug.starts_with("gpt-7")
        || slug.starts_with('o')
        || slug.contains("reasoner")
        || slug.contains("thinking")
}

fn output_text(content: &Value) -> String {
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

impl ResponsesProvider {
    pub fn sendable(items: &[Value]) -> Vec<Value> {
        items
            .iter()
            .filter(|it| {
                !(it.get("type").and_then(Value::as_str) == Some("reasoning")
                    && it.get("encrypted_content").is_none())
            })
            .cloned()
            .collect()
    }

    pub fn body(req: &ProviderRequest) -> Value {
        let cfg = &req.cfg;
        let mut items = Vec::new();
        for it in Self::sendable(&req.items) {
            let mut it = it;
            if matches!(
                it.get("type").and_then(Value::as_str),
                Some("message" | "reasoning" | "function_call")
            ) && let Some(obj) = it.as_object_mut()
            {
                obj.remove("id");
            }
            items.push(it);
        }
        let plan = req.credential_kind == "chatgpt";
        let model = cfg.get("model").and_then(Value::as_str).unwrap_or("");
        let mut body = json!({
            "model": deployment(model, cfg.get("accounts")),
            "instructions": req.prompt,
            "input": items,
            "tools": req.tools,
            "parallel_tool_calls": cfg.get("parallel_tool_calls").and_then(Value::as_bool).unwrap_or(true),
            "store": false,
            "stream": cfg.get("stream").and_then(Value::as_bool).unwrap_or(true) || plan,
        });
        if reasoning_capable(model) {
            body["reasoning"] = json!({"effort": cfg.get("reasoning_effort").and_then(Value::as_str).unwrap_or("medium")});
            if let Some(summary) = cfg.get("reasoning_summary").and_then(Value::as_str) {
                body["reasoning"]["summary"] = json!(summary);
            }
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        if super::prompt_cache_enabled(cfg) {
            body["prompt_cache_key"] = json!(super::canonical_session_id(&req.session_id));
        }
        if let Some(max) = cfg
            .get("max_output_tokens")
            .and_then(Value::as_u64)
            .filter(|_| !plan)
        {
            body["max_output_tokens"] = json!(max);
        }
        if let Some(extra) = cfg.get("request_extra").and_then(Value::as_object) {
            for (k, v) in extra {
                body[k] = v.clone();
            }
        }
        body
    }

    /// `session_id` always; `x-session-id` as well on gateways/proxies, which key their
    /// affinity on it. api.openai.com itself only reads the first.
    pub fn affinity_header_plan(host: &str) -> Vec<&'static str> {
        let mut out = vec!["session_id"];
        if host != "api.openai.com" {
            out.push("x-session-id");
        }
        out
    }

    fn steerable(req: &ProviderRequest) -> bool {
        let cfg = &req.cfg;
        let auto_setting = json!("auto");
        let setting = cfg.get("mid_turn_steering").unwrap_or(&auto_setting);
        if setting.as_bool() == Some(false)
            || setting.as_str() == Some("off")
            || !req.steerable_interface
        {
            return false;
        }
        if setting.as_bool() == Some(true) || setting.as_str() == Some("on") {
            return true;
        }
        let host = url::Url::parse(cfg.get("api_base").and_then(Value::as_str).unwrap_or(""))
            .ok()
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .unwrap_or_default();
        let slug = cfg
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        host == "api.openai.com" && slug.starts_with("gpt-6")
    }

    async fn send_http(
        req: ProviderRequest,
        url: &str,
        body: Value,
        headers: reqwest::header::HeaderMap,
    ) -> Result<Value, ProviderError> {
        req.record_request(&body, "input", None);
        let response = client()
            .post(url)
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
        let wants_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
        if sse::is_event_stream(ctype.as_deref())
            || (wants_stream && !ctype.as_deref().unwrap_or("").contains("json"))
        {
            let mut items: Vec<(usize, Value)> = Vec::new();
            let mut dec = SseDecoder::new();
            let mut stream = response.bytes_stream();
            let mut final_response: Option<Value> = None;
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
                    if ev.data.trim() == "[DONE]" {
                        break;
                    }
                    let Some(d) = sse::json_event_data(&ev) else {
                        continue;
                    };
                    let kind = d
                        .get("type")
                        .and_then(Value::as_str)
                        .or(ev.event.as_deref())
                        .unwrap_or("")
                        .to_string();
                    req.emit(&kind, d.clone());
                    match kind.as_str() {
                        "response.output_item.done" => {
                            if let Some(item) = d.get("item").cloned() {
                                items.push((
                                    d.get("output_index")
                                        .and_then(Value::as_u64)
                                        .unwrap_or(items.len() as u64)
                                        as usize,
                                    item,
                                ));
                            }
                        }
                        "response.completed" | "response.incomplete" => {
                            final_response =
                                Some(d.get("response").cloned().unwrap_or_else(|| json!({})));
                            break;
                        }
                        "response.failed" => {
                            let err = d
                                .get("response")
                                .and_then(|r| r.get("error"))
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            return Err(ProviderError::StreamFailure {
                                code: err.get("code").and_then(Value::as_str).map(str::to_string),
                                body: json!({"error": err}).to_string(),
                                retry_after: None,
                            });
                        }
                        "error" => {
                            return Err(ProviderError::StreamFailure {
                                code: d
                                    .get("code")
                                    .or_else(|| d.get("error").and_then(|e| e.get("code")))
                                    .and_then(Value::as_str)
                                    .map(str::to_string),
                                body: ev.data.clone(),
                                retry_after: None,
                            });
                        }
                        _ => {}
                    }
                }
                if final_response.is_some() {
                    break;
                }
            }
            if final_response.is_none() {
                for ev in dec.finish() {
                    if let Some(d) = sse::json_event_data(&ev) {
                        let kind = d.get("type").and_then(Value::as_str).unwrap_or("");
                        if matches!(kind, "response.completed" | "response.incomplete") {
                            final_response =
                                Some(d.get("response").cloned().unwrap_or_else(|| json!({})));
                        }
                    }
                }
            }
            let Some(mut final_response) = final_response else {
                return Err(ProviderError::StreamInterrupted(
                    "the stream ended before response.completed".into(),
                ));
            };
            if !items.is_empty() {
                items.sort_by_key(|p| p.0);
                final_response["output"] =
                    json!(items.into_iter().map(|p| p.1).collect::<Vec<_>>());
            }
            return Ok(final_response);
        }
        let text = response
            .text()
            .await
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        let out: Value = serde_json::from_str(&text).map_err(|e| {
            ProviderError::StreamInterrupted(format!(
                "the API returned a response that could not be parsed ({e})"
            ))
        })?;
        if out.get("error").is_some() {
            let err = out
                .get("error")
                .cloned()
                .unwrap_or_else(|| json!({"message":"error"}));
            return Err(ProviderError::StreamFailure {
                code: err
                    .get("code")
                    .or_else(|| err.get("type"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                body: json!({"error": err}).to_string(),
                retry_after: None,
            });
        }
        if !matches!(
            out.get("status").and_then(Value::as_str),
            Some("completed" | "incomplete")
        ) || !out.get("output").is_some_and(Value::is_array)
        {
            return Err(ProviderError::StreamInterrupted(format!(
                "the API returned an unfinished response: {}",
                text.chars().take(500).collect::<String>()
            )));
        }
        Ok(out)
    }

    fn restore_steer_inbox(
        inbox: &Option<super::SteerInbox>,
        accepted: &mut Vec<String>,
        pending: &mut Vec<String>,
    ) {
        // Texts popped but never consumed by a completed chain response must survive a fallback
        // to HTTPS: pushing them back in original order lets the next attempt deliver them.
        if let Some(inbox) = inbox
            && let Ok(mut q) = inbox.lock()
        {
            for text in accepted
                .drain(..)
                .chain(pending.drain(..))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                q.push_front((text, vec![]));
            }
        }
    }

    async fn send_ws(
        req: ProviderRequest,
        url: &str,
        body: Value,
        headers: reqwest::header::HeaderMap,
    ) -> Result<Value, ProviderError> {
        let mut ws_url = if let Some(rest) = url.strip_prefix("https:") {
            format!("wss:{rest}")
        } else if let Some(rest) = url.strip_prefix("http:") {
            format!("ws:{rest}")
        } else {
            format!("ws://{}", url.trim_start_matches('/'))
        };
        if let Ok(mut u) = url::Url::parse(&ws_url) {
            u.set_username("").ok();
            u.set_password(None).ok();
            ws_url = u.to_string();
        }
        let uri: tokio_tungstenite::tungstenite::http::Uri = ws_url
            .parse()
            .map_err(|e| ProviderError::Other(format!("invalid WebSocket URI: {e}")))?;
        let mut builder = tokio_tungstenite::tungstenite::ClientRequestBuilder::new(uri);
        for (k, v) in headers.iter() {
            if let Ok(value) = v.to_str() {
                builder = builder.with_header(k.as_str().to_string(), value.to_string());
            }
        }
        let (mut socket, _) = tokio_tungstenite::connect_async(builder)
            .await
            .map_err(|e| ProviderError::Network(format!("WebSocket connection failed ({e})")))?;
        let mut request_body = body.clone();
        if let Some(obj) = request_body.as_object_mut() {
            obj.remove("stream");
            obj.remove("background");
            obj.insert("type".into(), json!("response.create"));
        }
        req.record_request(&body, "input", None);
        socket
            .send(Message::Text(request_body.to_string()))
            .await
            .map_err(|e| ProviderError::Network(e.to_string()))?;
        let mut output: Vec<Value> = Vec::new();
        let mut consumed: Vec<String> = Vec::new();
        let mut current_id: Option<String> = None;
        let mut pending: Vec<String> = Vec::new();
        let mut accepted: Vec<String> = Vec::new();
        let mut items: Vec<(usize, Value)> = Vec::new();
        let mut last: Option<Value> = None;
        let mut streaming = false;
        let mut buffered_events: Vec<(String, Value)> = Vec::new();
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(50));
        loop {
            if let Some(inbox) = &req.steer_inbox {
                let mut texts = Vec::new();
                if let Ok(mut q) = inbox.lock() {
                    while let Some((text, images)) = q.pop_front() {
                        if images.is_empty() {
                            texts.push(text);
                        } else {
                            q.push_front((text, images));
                            break;
                        }
                    }
                }
                for text in texts {
                    if let Some(id) = &current_id {
                        let msg =
                            json!({"type":"response.steer","previous_response_id":id,"input":text});
                        if socket.send(Message::Text(msg.to_string())).await.is_ok() {
                            pending.push(text);
                        } else if let Ok(mut q) = inbox.lock() {
                            q.push_front((text, vec![]));
                        }
                    } else if let Ok(mut q) = inbox.lock() {
                        q.push_front((text, vec![]));
                    }
                }
            }
            tokio::select! {
                _ = interval.tick() => {},
                msg = socket.next() => {
                    let Some(msg) = msg else {
                        Self::restore_steer_inbox(&req.steer_inbox, &mut accepted, &mut pending);
                        return Err(ProviderError::StreamInterrupted("the WebSocket closed before the response finished".into()));
                    };
                    if req.cancel.is_cancelled() {
                        Self::restore_steer_inbox(&req.steer_inbox, &mut accepted, &mut pending);
                        let _ = socket.close(None).await;
                        return Err(ProviderError::Cancelled);
                    }
                    let msg = match msg {
                        Ok(m) => m,
                        Err(e) => {
                            Self::restore_steer_inbox(&req.steer_inbox, &mut accepted, &mut pending);
                            return Err(ProviderError::Network(e.to_string()));
                        }
                    };
                    let text = match msg {
                        Message::Text(t) => t.to_string(),
                        Message::Close(_) => {
                            Self::restore_steer_inbox(&req.steer_inbox, &mut accepted, &mut pending);
                            return Err(ProviderError::StreamInterrupted("the WebSocket closed before the response finished".into()));
                        }
                        _ => continue,
                    };
                    let Ok(d) = serde_json::from_str::<Value>(&text) else {
                        Self::restore_steer_inbox(&req.steer_inbox, &mut accepted, &mut pending);
                        let _ = socket.close(None).await;
                        return Err(ProviderError::StreamInterrupted("the WebSocket sent invalid JSON".into()));
                    };
                    let kind = d.get("type").and_then(Value::as_str).unwrap_or("");
                    buffered_events.push((kind.to_string(), d.clone()));
                    match kind {
                        "response.steer.accepted" => if !pending.is_empty() { accepted.push(pending.remove(0)); },
                        "response.steer.failed" => if !pending.is_empty() { pending.remove(0); },
                        "response.created" => {
                            if current_id.is_some() {
                                for t in accepted.drain(..) {
                                    output.push(<ResponsesProvider as Provider>::user(&ResponsesProvider, &[json!({"type":"input_text","text":t})]).clone());
                                    consumed.push(t);
                                }
                            }
                            current_id = d.get("response").and_then(|r| r.get("id")).and_then(Value::as_str).map(str::to_string);
                            items.clear();
                            streaming = true;
                        }
                        "response.output_item.done" => if let Some(item) = d.get("item").cloned() {
                            items.push((d.get("output_index").and_then(Value::as_u64).unwrap_or(items.len() as u64) as usize, item));
                        },
                        "response.completed" | "response.incomplete" => {
                            let mut finalr = d.get("response").cloned().unwrap_or_else(|| json!({}));
                            if !items.is_empty() {
                                items.sort_by_key(|p| p.0);
                                finalr["output"] = json!(items.iter().map(|p| p.1.clone()).collect::<Vec<_>>());
                            }
                            if let Some(arr) = finalr.get("output").and_then(Value::as_array) { output.extend(arr.iter().cloned()); }
                            streaming = false;
                            let calls = finalr.get("output").and_then(Value::as_array).is_some_and(|a| a.iter().any(|i| i.get("type").and_then(Value::as_str) == Some("function_call")));
                            let chain_continues = !calls && !(pending.is_empty() && accepted.is_empty());
                            if chain_continues && let Some(u) = finalr.get("usage").cloned() {
                                // A completed response is billable even when a later steered response fails and the
                                // remaining chain falls back to HTTPS. Account it immediately; the final response is
                                // still accounted by the agent through result.usage exactly once.
                                req.emit("_usage", u);
                            }
                            let _previous = last.take();
                            last = Some(finalr);
                            if !chain_continues { break; }
                        }
                        "response.failed" => {
                            let err = d.get("response").and_then(|r| r.get("error")).cloned().unwrap_or_else(|| json!({}));
                            Self::restore_steer_inbox(&req.steer_inbox, &mut accepted, &mut pending);
                            let _ = socket.close(None).await;
                            return Err(ProviderError::StreamFailure { code: err.get("code").and_then(Value::as_str).map(str::to_string), body: json!({"error":err}).to_string(), retry_after: None });
                        }
                        "error" => {
                            Self::restore_steer_inbox(&req.steer_inbox, &mut accepted, &mut pending);
                            let _ = socket.close(None).await;
                            return Err(ProviderError::StreamFailure { code: d.get("code").and_then(Value::as_str).map(str::to_string), body: text.clone(), retry_after: None });
                        }
                        _ => {}
                    }
                    let _ = streaming;
                }
            }
        }
        let _ = socket.close(None).await;
        // WebSocket output is committed only after a complete successful chain. If any protocol/stream error
        // caused HTTPS fallback above, none of these events was exposed or counted, so the fallback is clean.
        for (kind, data) in buffered_events {
            req.emit(&kind, data);
        }
        let mut result = last.unwrap_or_else(|| json!({}));
        result["output"] = json!(output);
        result["_steered"] = json!(consumed);
        result["_chain_usage"] = json!([]);
        Ok(result)
    }
}

#[async_trait]
impl Provider for ResponsesProvider {
    fn name(&self) -> &'static str {
        RESPONSES
    }
    fn api_base(&self) -> &'static str {
        "https://api.openai.com/v1"
    }
    fn api_key_env(&self) -> &'static str {
        "OPENAI_API_KEY"
    }
    fn image_part(&self) -> &'static str {
        "an input_image part"
    }

    fn user(&self, parts: &[Value]) -> Value {
        json!({"type":"message","role":"user","content":parts})
    }
    fn note(&self, text: &str) -> Value {
        json!({"type":"message","role":"developer","content":[{"type":"input_text","text":text}]})
    }
    fn tool_result(&self, call_id: &str, output: &str) -> Value {
        json!({"type":"function_call_output","call_id":call_id,"output":output})
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        let have: std::collections::HashSet<String> = items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .filter_map(|i| i.get("call_id").and_then(Value::as_str).map(str::to_string))
            .collect();
        let mut out = Vec::new();
        let mut pending: Vec<String> = Vec::new();
        let mut added = 0;
        for it in items.iter().chain([&Value::Null]) {
            let is_callish = matches!(
                it.get("type").and_then(Value::as_str),
                Some("function_call" | "function_call_output")
            );
            if !pending.is_empty() && !is_callish {
                for c in pending.drain(..) {
                    out.push(self.tool_result(&c, text));
                    added += 1;
                }
            }
            if !it.is_null() {
                out.push(it.clone());
            }
            if it.get("type").and_then(Value::as_str) == Some("function_call")
                && let Some(id) = it.get("call_id").and_then(Value::as_str)
                && !have.contains(id)
            {
                pending.push(id.to_string());
            }
        }
        *items = out;
        added
    }

    fn digest(&self, resp: &Value, keep_reasoning: bool) -> super::Digest {
        let mut kept = Vec::new();
        let mut text = String::new();
        for it in resp
            .get("output")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
        {
            match it.get("type").and_then(Value::as_str) {
                Some("reasoning") => {
                    if keep_reasoning && it.get("encrypted_content").is_some() {
                        let mut x = json!({"type":"reasoning"});
                        for k in ["type", "id", "summary", "encrypted_content", "content"] {
                            if let Some(v) = it.get(k) {
                                x[k] = v.clone();
                            }
                        }
                        kept.push(x);
                    }
                }
                Some("message") if it.get("role").and_then(Value::as_str) == Some("user") => {
                    kept.push(it)
                }
                Some("message") => {
                    text += &output_text(it.get("content").unwrap_or(&Value::Null));
                    kept.push(json!({"type":"message","role":it.get("role").and_then(Value::as_str).unwrap_or("assistant"),"id":it.get("id").cloned().unwrap_or(Value::Null),"content":it.get("content").cloned().unwrap_or_else(|| json!([]))}));
                }
                Some("function_call") => {
                    let mut x = json!({});
                    for k in ["type", "id", "call_id", "name", "arguments"] {
                        if let Some(v) = it.get(k) {
                            x[k] = v.clone();
                        }
                    }
                    kept.push(x);
                }
                _ => kept.push(it),
            }
        }
        let calls = resp.get("output").and_then(Value::as_array).cloned().unwrap_or_default().into_iter().filter(|i| i.get("type").and_then(Value::as_str)==Some("function_call")).map(|i| json!({"call_id":i.get("call_id").cloned().unwrap_or(Value::Null),"name":i.get("name").cloned().unwrap_or(Value::Null),"arguments":i.get("arguments").and_then(Value::as_str).unwrap_or("{}")})).collect();
        (kept, calls, text)
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        let answered: std::collections::HashSet<_> = items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .filter_map(|i| i.get("call_id").and_then(Value::as_str))
            .collect();
        items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
            .filter_map(|i| i.get("call_id").and_then(Value::as_str))
            .filter(|id| !answered.contains(id))
            .map(str::to_string)
            .collect()
    }

    fn strip_images(&self, items: &mut [Value]) -> usize {
        let mut removed = 0;
        for it in items {
            if let Some(content) = it.get_mut("content").and_then(Value::as_array_mut) {
                for p in content.iter_mut() {
                    if p.get("type").and_then(Value::as_str) == Some("input_image") {
                        *p = json!({"type":"input_text","text":super::IMAGE_REMOVED});
                        removed += 1;
                    }
                }
            }
        }
        removed
    }

    fn strip_reasoning(&self, items: &mut Vec<Value>) -> usize {
        let before = items.len();
        items.retain(|i| i.get("type").and_then(Value::as_str) != Some("reasoning"));
        before - items.len()
    }

    async fn send(&self, req: ProviderRequest) -> Result<Value, ProviderError> {
        let cfg = req.cfg.clone();
        let base = cfg
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or(self.api_base())
            .trim_end_matches('/');
        let url = format!("{base}/responses");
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
        let body = Self::body(&req);
        if Self::steerable(&req) {
            match Self::send_ws(req.clone(), &url, body.clone(), headers.clone()).await {
                Ok(v) => return Ok(v),
                Err(ProviderError::Http { .. }) | Err(ProviderError::StreamFailure { .. }) => {}
                Err(e) => {
                    // Fall back before any output is committed. The agent also has a fallback retry path; returning
                    // the original stream error would be correct if HTTP fails too.
                    if matches!(e, ProviderError::Cancelled) {
                        return Err(e);
                    }
                }
            }
        }
        Self::send_http(req, &url, body, headers).await
    }
}

pub fn _plain_for_conversion(v: &Value) -> String {
    plain(v)
}
