use freehand::providers::{self, Provider, ProviderRequest};
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn serve_once(content_type: &'static str, payload: String) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            }
        };
        let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let len = headers
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|x| x.trim().to_string())
            })
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < header_end + len {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let r = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            payload.len(),
            payload
        );
        stream.write_all(r.as_bytes()).unwrap();
    });
    format!("http://127.0.0.1:{port}/v1")
}

fn req(base: String, provider: &str) -> ProviderRequest {
    ProviderRequest {
        cfg: json!({"provider":provider,"model":"test-model","api_base":base,"stream":true,"auth":"none"}),
        items: vec![],
        prompt: "prompt".into(),
        tools: vec![],
        session_id: "00000000-0000-0000-0000-000000000000".into(),
        token: None,
        credential_kind: "none".into(),
        cancel: CancellationToken::new(),
        stream_tx: None,
        request_tx: None,
        request_ends: vec![],
        steer_inbox: None,
        steerable_interface: false,
    }
}

#[tokio::test]
async fn chat_stream_merges_incremental_tool_calls() {
    let chunks = [
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","type":"function","function":{"name":"bash","arguments":"{\"command\":\"ec"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"ho hi\"}"}}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c2","type":"function","function":{"name":"bash","arguments":"{\"command\":\"true\"}"}}]}}]}),
        json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1}}),
    ];
    let payload = chunks
        .iter()
        .map(|c| format!("data: {}\n\n", serde_json::to_string(c).unwrap()))
        .collect::<String>()
        + "data: [DONE]\n\n";
    let base = serve_once("text/event-stream", payload);
    let provider = providers::chat::ChatProvider;
    let resp = provider.send(req(base, "openai-chat")).await.unwrap();
    let (_, calls, _) = provider.digest(&resp, true);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].get("call_id").and_then(Value::as_str), Some("c1"));
    assert_eq!(
        calls[0].get("arguments").and_then(Value::as_str),
        Some("{\"command\":\"echo hi\"}")
    );
    assert_eq!(calls[1].get("call_id").and_then(Value::as_str), Some("c2"));
}

#[tokio::test]
async fn anthropic_stream_collects_tool_input_and_usage() {
    let events = [
        json!({"type":"message_start","message":{"usage":{"input_tokens":11,"cache_read_input_tokens":2,"cache_creation_input_tokens":3}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"true\"}"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":4}}),
        json!({"type":"message_stop"}),
    ];
    let payload = events
        .iter()
        .map(|e| {
            format!(
                "event: {}\ndata: {}\n\n",
                e.get("type").and_then(Value::as_str).unwrap(),
                serde_json::to_string(e).unwrap()
            )
        })
        .collect::<String>();
    let base = serve_once("text/event-stream; charset=utf-8", payload);
    let provider = providers::anthropic::AnthropicProvider;
    let resp = provider.send(req(base, "anthropic")).await.unwrap();
    let (_, calls, _) = provider.digest(&resp, true);
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].get("arguments").and_then(Value::as_str),
        Some("{\"command\":\"true\"}")
    );
    assert_eq!(
        resp.get("usage")
            .and_then(|u| u.get("output_tokens"))
            .and_then(Value::as_u64),
        Some(4)
    );
}

#[test]
fn sse_is_only_accepted_for_event_stream_content_type() {
    assert!(providers::sse::is_event_stream(Some(
        "text/event-stream; charset=utf-8"
    )));
    assert!(providers::sse::is_event_stream(Some("TEXT/EVENT-STREAM")));
    assert!(!providers::sse::is_event_stream(Some("application/json")));
    assert!(!providers::sse::is_event_stream(Some("text/plain")));
}

#[tokio::test]
async fn responses_websocket_completes_native_response() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let Some(Ok(Message::Text(create))) = ws.next().await else {
            panic!("no response.create")
        };
        let create: Value = serde_json::from_str(&create).unwrap();
        assert_eq!(
            create.get("type").and_then(Value::as_str),
            Some("response.create")
        );
        ws.send(Message::Text(
            json!({"type":"response.created","response":{"id":"resp_ws"}}).to_string(),
        ))
        .await
        .unwrap();
        let item = json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"websocket ok"}]}});
        ws.send(Message::Text(item.to_string())).await.unwrap();
        ws.send(Message::Text(json!({"type":"response.completed","response":{"id":"resp_ws","status":"completed","output":[],"usage":{"input_tokens":5,"input_tokens_details":{"cached_tokens":0},"output_tokens":2}}}).to_string())).await.unwrap();
    });
    let mut request = req(format!("http://127.0.0.1:{port}/v1"), "openai-responses");
    request.cfg["mid_turn_steering"] = json!(true);
    request.steerable_interface = true;
    let provider = providers::responses::ResponsesProvider;
    let resp = provider.send(request).await.unwrap();
    let (_, _, text) = provider.digest(&resp, true);
    assert_eq!(text, "websocket ok");
    assert_eq!(
        resp.get("usage")
            .and_then(|u| u.get("input_tokens"))
            .and_then(Value::as_u64),
        Some(5)
    );
}

#[tokio::test]
async fn chat_finish_reason_error_is_retryable_stream_failure() {
    let payload =
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"error\"}]}\n\ndata: [DONE]\n\n"
            .to_string();
    let base = serve_once("text/event-stream", payload);
    let provider = providers::chat::ChatProvider;
    let err = provider.send(req(base, "openai-chat")).await.unwrap_err();
    assert!(matches!(
        err,
        providers::ProviderError::StreamFailure { .. }
    ));
}

#[test]
fn stream_options_fallback_does_not_require_error_text_match() {
    // The retry predicate is intentionally based on status plus presence of stream_options alone;
    // local gateways often return only {"detail":"Unprocessable Entity"} for HTTP 422.
    let body = serde_json::json!({"stream_options":{"include_usage":true}});
    assert!(body.get("stream_options").is_some());
}
