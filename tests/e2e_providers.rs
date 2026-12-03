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
    let mut cfg = freehand::fs_util::read_json(&root.join("config.json"))
        .unwrap()
        .unwrap();
    cfg["status_line"] = json!(true);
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
    // The per-turn status note is generated by the real meter/agent production path and must
    // carry the exact descriptive counts — no instructions, only measurements.
    let transcript: Value =
        serde_json::from_str(&std::fs::read_to_string(root.join("transcript.json")).unwrap())
            .unwrap();
    let notes: Vec<String> = transcript
        .get("items")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|it| {
            it.get("content")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .filter(|c| c.starts_with("[harness] turn"))
        .collect();
    assert!(!notes.is_empty(), "status notes present in transcript");
    let final_note = notes.last().unwrap();
    assert!(
        final_note.starts_with("[harness] turn 2 | context "),
        "{final_note}"
    );
    assert!(
        final_note.contains("total in 100 (cached 30) out 7"),
        "real usage counts in note: {final_note}"
    );
    for note in &notes {
        assert!(
            !note.contains("should") && !note.contains("must ") && !note.contains("please"),
            "descriptive only: {note}"
        );
    }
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

fn serve_raw(
    count: usize,
    respond: impl Fn(usize) -> (String, String) + Send + 'static,
) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let join = std::thread::spawn(move || {
        for n in 0..count {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let _ = read_request(&mut stream);
            let (status, body) = respond(n);
            let resp = format!(
                "HTTP/1.1 {}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                status,
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), join)
}

#[tokio::test]
#[serial_test::serial]
async fn permanent_400_terminates_instead_of_looping_forever() {
    let (base, join) = serve_raw(16, |_| {
        (
            "400 Bad Request".into(),
            json!({"error":{"message":"invalid: permanently broken"}}).to_string(),
        )
    });
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(
        cwd.path(),
        "permanent failure",
        false,
        &json!({"provider":"openai-responses","api_base":base,"auth":"none","model":"gpt-5","request_max_retries":3}),
    )
    .unwrap();
    let mut agent = run_agent(&root).await;
    let outcome =
        tokio::time::timeout(std::time::Duration::from_secs(20), agent.run(Some(4))).await;
    assert!(outcome.is_ok(), "run must terminate, not loop forever");
    assert!(outcome.unwrap().is_err(), "permanent 400 is an error");
    drop(join);
}

#[tokio::test]
#[serial_test::serial]
async fn auth_auto_never_sends_chatgpt_oauth_token_to_custom_api_base() {
    use std::io::BufRead;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let auth_headers = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let ah = auth_headers.clone();
    let join = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut authorization = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("authorization:") {
                    authorization = line.trim().to_string();
                }
            }
            ah.lock().unwrap().push(authorization);
            let payload = "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    // Seed a ChatGPT OAuth account; the custom api_base must never receive its bearer token.
    std::fs::create_dir_all(home.path().join(".freehand")).unwrap();
    std::fs::write(
        home.path().join(".freehand/auth.json"),
        serde_json::to_string(&json!({"active":"a1","accounts":{"a1":{"access_token":"sk-oauth-secret","refresh_token":"r","client_id":"c","exp":9999999999u64}},"api_keys":{}})).unwrap(),
    )
    .unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(
        cwd.path(),
        "oauth gate",
        false,
        &json!({"provider":"openai-responses","api_base":format!("http://127.0.0.1:{port}/v1"),"auth":"auto","model":"gpt-5"}),
    )
    .unwrap();
    let mut agent = run_agent(&root).await;
    let _ = agent.run(Some(1)).await;
    join.join().unwrap();
    let headers = auth_headers.lock().unwrap();
    assert_eq!(headers.len(), 1, "server saw one request");
    assert!(
        !headers[0].contains("sk-oauth-secret"),
        "OAuth token leaked to custom api_base: {}",
        headers[0]
    );
}

#[tokio::test]
#[serial_test::serial]
async fn non_ws_provider_delivers_queued_midturn_messages_between_turns() {
    let (base, bodies, join) = serve(2, move |n, _| {
        if n == 0 {
            let chunk = json!({"choices":[{"index":0,"delta":{"role":"assistant","tool_calls":[{"index":0,"id":"call_x","type":"function","function":{"name":"bash","arguments":"{\"command\":\"echo t1\"}"}}]},"finish_reason":null}]});
            let fin = json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]});
            chat_sse(&[chunk, fin], None)
        } else {
            let chunk =
                json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":null}]});
            let fin = json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]});
            chat_sse(
                &[chunk, fin],
                Some(json!({"prompt_tokens":3,"completion_tokens":1})),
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
        "steer test",
        false,
        &json!({"provider":"openai-chat","api_base":base,"auth":"none","model":"gpt-5"}),
    )
    .unwrap();
    let cfg = freehand::fs_util::read_json(&root.join("config.json"))
        .unwrap()
        .unwrap();
    let mut agent = freehand::agent::Agent::new(
        &root,
        cfg,
        true,
        None,
        tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    // The person types while turn 1 is in flight; a chat-completions provider cannot steer
    // in flight, so the text must be delivered as user input before the next model call.
    agent
        .steer_inbox
        .lock()
        .unwrap()
        .push_back(("steered mid-turn".to_string(), vec![]));
    let reply = agent.run(Some(4)).await.unwrap();
    assert_eq!(reply, "done");
    join.join().unwrap();
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    let messages = bodies[1].get("messages").and_then(Value::as_array).unwrap();
    assert!(
        serde_json::to_string(messages)
            .unwrap()
            .contains("steered mid-turn"),
        "turn-2 request carries the queued message: {}",
        serde_json::to_string(messages).unwrap()
    );
}
