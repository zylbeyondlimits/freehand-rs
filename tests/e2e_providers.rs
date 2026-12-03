//! Multi-turn mock-server E2E tests for openai-chat and anthropic wire behavior.
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

fn read_request(stream: &mut std::net::TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    let header_end = loop {
        let n = stream.read(&mut tmp).unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let len = headers
        .lines()
        .find_map(|l| {
            l.strip_prefix("content-length:")
                .or_else(|| l.strip_prefix("Content-Length:"))
        })
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < header_end + len {
        let n = stream.read(&mut tmp).unwrap();
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    serde_json::from_slice(&buf[header_end..header_end + len]).unwrap()
}

fn serve(
    count: usize,
    respond: impl Fn(usize, &Value) -> String + Send + 'static,
) -> (String, Arc<Mutex<Vec<Value>>>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let b2 = bodies.clone();
    let join = std::thread::spawn(move || {
        for n in 0..count {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_request(&mut stream);
            b2.lock().unwrap().push(body.clone());
            let payload = respond(n, &body);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), bodies, join)
}

fn chat_sse(chunks: &[Value], usage: Option<Value>) -> String {
    let mut out = String::new();
    for c in chunks {
        out += &format!("data: {}\n\n", serde_json::to_string(c).unwrap());
    }
    if let Some(u) = usage {
        out += &format!(
            "data: {}\n\n",
            serde_json::to_string(&json!({"choices":[],"usage":u})).unwrap()
        );
    }
    out += "data: [DONE]\n\n";
    out
}

async fn run_agent(root: &std::path::Path) -> freehand::agent::Agent {
    let cfg = freehand::fs_util::read_json(&root.join("config.json"))
        .unwrap()
        .unwrap();
    freehand::agent::Agent::new(
        root,
        cfg,
        false,
        None,
        tokio_util::sync::CancellationToken::new(),
    )
    .unwrap()
}

#[tokio::test]
#[serial_test::serial]
async fn chat_multiturn_preserves_tool_call_id_and_captures_streaming_usage() {
    let (base, bodies, join) = serve(2, move |n, _| {
        if n == 0 {
            let chunk1 = json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_abc","type":"function","function":{"name":"bash","arguments":"{\"command\":\"echo hi\","}}]},"finish_reason":null}]});
            let chunk2 = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"timeout_s\":5}"}}]},"finish_reason":null}]});
            let chunk3 = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
            chat_sse(&[chunk1, chunk2, chunk3], None)
        } else {
            let chunk = json!({"choices":[{"index":0,"delta":{"content":"chat done"},"finish_reason":null}]});
            let fin = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            chat_sse(
                &[chunk, fin],
                Some(
                    json!({"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":30}}),
                ),
            )
        }
    });
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(
        cwd.path(),
        "chat multiturn",
        false,
        &json!({"provider":"openai-chat","api_base":base,"auth":"none","model":"gpt-5"}),
    )
    .unwrap();
    let mut agent = run_agent(&root).await;
    let reply = agent.run(Some(4)).await.unwrap();
    assert_eq!(reply, "chat done");
    join.join().unwrap();
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    // Turn 2 must carry the tool result with its tool_call_id, or every OpenAI-compatible
    // gateway rejects the conversation.
    let messages = bodies[1].get("messages").and_then(Value::as_array).unwrap();
    let tool = messages
        .iter()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
        .expect("tool message present");
    assert_eq!(
        tool.get("tool_call_id").and_then(Value::as_str),
        Some("call_abc")
    );
    // The trailing usage chunk after finish_reason must be captured.
    assert_eq!(agent.usage.input, 100);
    assert_eq!(agent.usage.cached, 30);
    assert_eq!(agent.usage.output, 7);
}

fn anthropic_sse(events: &[(&str, Value)]) -> String {
    let mut out = String::new();
    for (kind, data) in events {
        out += &format!(
            "event: {kind}\ndata: {}\n\n",
            serde_json::to_string(data).unwrap()
        );
    }
    out
}

#[tokio::test]
#[serial_test::serial]
async fn anthropic_streams_deltas_and_survives_midturn_transcript_shrink() {
    let (base, bodies, join) = serve(2, move |n, _| {
        if n == 0 {
            let shrink = "python3 -c 'import json,os; p=os.environ[\"FREEHAND_SESSION\"]+\"/transcript.json\"; d=json.load(open(p)); d[\"items\"]=d[\"items\"][:1]; open(p,\"w\").write(json.dumps(d))'";
            anthropic_sse(&[
                (
                    "message_start",
                    json!({"type":"message_start","message":{"usage":{"input_tokens":50,"cache_read_input_tokens":200,"cache_creation_input_tokens":40}}}),
                ),
                (
                    "content_block_start",
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
                ),
                (
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"reasoning part"}}),
                ),
                (
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":0}),
                ),
                (
                    "content_block_start",
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"bash","input":{}}}),
                ),
                (
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":serde_json::to_string(&json!({"command":shrink,"timeout_s":9})).unwrap()}}),
                ),
                (
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":1}),
                ),
                (
                    "message_delta",
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}),
                ),
                ("message_stop", json!({"type":"message_stop"})),
            ])
        } else {
            anthropic_sse(&[
                (
                    "message_start",
                    json!({"type":"message_start","message":{"usage":{"input_tokens":10}}}),
                ),
                (
                    "content_block_start",
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                ),
                (
                    "content_block_delta",
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"anthropic done"}}),
                ),
                (
                    "content_block_stop",
                    json!({"type":"content_block_stop","index":0}),
                ),
                (
                    "message_delta",
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
                ),
                ("message_stop", json!({"type":"message_stop"})),
            ])
        }
    });
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(
        cwd.path(),
        "anthropic multiturn",
        false,
        &json!({"provider":"anthropic","api_base":base,"auth":"none","model":"claude-opus-5-5"}),
    )
    .unwrap();
    let mut agent = run_agent(&root).await;
    let reply = agent.run(Some(4)).await.unwrap();
    assert_eq!(reply, "anthropic done");
    join.join().unwrap();
    let bodies = bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        2,
        "no panic on mid-turn shrink; second call happened"
    );
    // Canonical Anthropic input total = uncached + cache read + cache creation.
    assert_eq!(agent.usage.input, 50 + 200 + 40 + 10);
    assert_eq!(agent.usage.cached, 200);
    assert_eq!(agent.usage.cache_write, 40);
    // Grouped tool_result blocks in one user message for parallel use.
    let msgs = bodies[1].get("messages").and_then(Value::as_array).unwrap();
    assert!(msgs.iter().any(
        |m| m.get("content").and_then(Value::as_array).is_some_and(|a| {
            a.iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        })
    ));
}
