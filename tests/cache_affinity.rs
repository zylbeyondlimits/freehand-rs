//! Session-affinity headers, canonical cache keys, gateway-safe mid-system conversion, and
//! block-level cache_control verification across all three providers.
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

type CapturedRequests = Arc<Mutex<Vec<(String, Value)>>>;

/// Capture the raw head (request line + headers) plus parsed body of each request.
fn serve_raw(
    count: usize,
    respond: impl Fn(usize) -> (String, String) + Send + 'static,
) -> (String, CapturedRequests, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s2 = seen.clone();
    let join = std::thread::spawn(move || {
        for n in 0..count {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 8192];
            let header_end = loop {
                let m = stream.read(&mut tmp).unwrap();
                assert!(m > 0, "connection closed before headers completed");
                buf.extend_from_slice(&tmp[..m]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let len = head
                .lines()
                .find_map(|l| {
                    l.strip_prefix("content-length:")
                        .or_else(|| l.strip_prefix("Content-Length:"))
                })
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while buf.len() < header_end + len {
                let m = stream.read(&mut tmp).unwrap();
                if m == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..m]);
            }
            let body: Value = serde_json::from_slice(&buf[header_end..header_end + len]).unwrap();
            s2.lock().unwrap().push((head.clone(), body));
            let (ctype, payload) = respond(n);
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                payload.len(),
                payload
            );
            stream.write_all(resp.as_bytes()).unwrap();
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), seen, join)
}

fn anthropic_reply(text: &str) -> (String, String) {
    let body = json!({
        "id":"msg_1","type":"message","role":"assistant",
        "content":[{"type":"text","text":text}],
        "stop_reason":"end_turn",
        "usage":{"input_tokens":11,"output_tokens":2}
    });
    (
        "application/json".into(),
        serde_json::to_string(&body).unwrap(),
    )
}

fn chat_reply(text: &str) -> (String, String) {
    let body = json!({
        "id":"c1","object":"chat.completion",
        "choices":[{"index":0,"message":{"role":"assistant","content":text},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":11,"completion_tokens":2,"total_tokens":13}
    });
    (
        "application/json".into(),
        serde_json::to_string(&body).unwrap(),
    )
}

fn responses_reply(text: &str) -> (String, String) {
    let body = json!({
        "id":"r1","object":"response","status":"completed",
        "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}],
        "usage":{"input_tokens":11,"output_tokens":2,"total_tokens":13}
    });
    (
        "application/json".into(),
        serde_json::to_string(&body).unwrap(),
    )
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

const SESSION_UUID: &str = "5A3F5ED6-6681-40D2-8735-9A09A4AFAA01";

#[test]
fn canonical_session_id_formats_uuids_and_passes_through_other_strings() {
    // Uppercase UUIDs canonicalize to hyphenated lowercase.
    assert_eq!(
        freehand::providers::canonical_session_id(SESSION_UUID),
        "5a3f5ed6-6681-40d2-8735-9a09a4afaa01"
    );
    // Already-canonical UUIDs are stable.
    assert_eq!(
        freehand::providers::canonical_session_id("5a3f5ed6-6681-40d2-8735-9a09a4afaa01"),
        "5a3f5ed6-6681-40d2-8735-9a09a4afaa01"
    );
    // Non-UUID ids pass through unchanged rather than dropping the affinity signal.
    assert_eq!(
        freehand::providers::canonical_session_id("not-a-uuid"),
        "not-a-uuid"
    );
    assert_eq!(freehand::providers::canonical_session_id(""), "");
}

#[test]
fn affinity_header_plans_match_host_rules() {
    use freehand::providers::{
        anthropic::AnthropicProvider, chat::ChatProvider, responses::ResponsesProvider,
    };
    // Responses: session_id always, x-session-id only off the direct host.
    assert_eq!(
        ResponsesProvider::affinity_header_plan("api.openai.com"),
        vec!["session_id"]
    );
    assert_eq!(
        ResponsesProvider::affinity_header_plan("gateway.local"),
        vec!["session_id", "x-session-id"]
    );
    // Chat: x-session-id always, session_id except on OpenRouter.
    assert_eq!(
        ChatProvider::affinity_header_plan("openrouter.ai"),
        vec!["x-session-id"]
    );
    assert_eq!(
        ChatProvider::affinity_header_plan("localhost"),
        vec!["x-session-id", "session_id"]
    );
    // Anthropic: x-session-id always, session_id only off the direct host.
    assert_eq!(
        AnthropicProvider::affinity_header_plan("api.anthropic.com"),
        vec!["x-session-id"]
    );
    assert_eq!(
        AnthropicProvider::affinity_header_plan("bedrock.proxy"),
        vec!["x-session-id", "session_id"]
    );
}

fn session_cfg(provider: &str, base: &str, extra: Value) -> Value {
    let mut cfg = json!({"provider":provider,"api_base":base,"auth":"none","model":"test-model"});
    if let (Some(a), Some(b)) = (cfg.as_object_mut(), extra.as_object()) {
        for (k, v) in b {
            a.insert(k.clone(), v.clone());
        }
    }
    cfg
}

async fn one_turn(
    provider: &str,
    extra: Value,
    reply: (String, String),
) -> (Vec<(String, Value)>, tempfile::TempDir, tempfile::TempDir) {
    let (base, seen, join) = serve_raw(1, move |_| reply.clone());
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(
        cwd.path(),
        "affinity",
        false,
        &session_cfg(provider, &base, extra),
    )
    .unwrap();
    let mut agent = run_agent(&root).await;
    agent.run(Some(1)).await.unwrap();
    join.join().unwrap();
    let rows = seen.lock().unwrap().clone();
    (rows, home, cwd)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        if k.eq_ignore_ascii_case(name) {
            Some(v.trim())
        } else {
            None
        }
    })
}

#[tokio::test]
#[serial_test::serial]
async fn responses_gateway_sends_both_affinity_headers_and_canonical_cache_key() {
    let (rows, _h, _c) = one_turn("openai-responses", json!({}), responses_reply("ok")).await;
    let (head, body) = &rows[0];
    // The session id is a canonical UUID; both affinity headers ride on a gateway host.
    let sid = header(head, "session_id").expect("session_id header");
    let xsid = header(head, "x-session-id").expect("x-session-id header");
    assert_eq!(sid, xsid);
    assert_eq!(sid, sid.to_lowercase());
    assert!(uuid::Uuid::parse_str(sid).is_ok(), "canonical uuid: {sid}");
    assert_eq!(
        body.get("prompt_cache_key").and_then(Value::as_str),
        Some(sid)
    );
}

#[tokio::test]
#[serial_test::serial]
async fn responses_omits_affinity_headers_when_prompt_cache_key_false() {
    let (rows, _h, _c) = one_turn(
        "openai-responses",
        json!({"prompt_cache_key":false}),
        responses_reply("ok"),
    )
    .await;
    let (head, body) = &rows[0];
    assert!(header(head, "session_id").is_none());
    assert!(header(head, "x-session-id").is_none());
    assert!(body.get("prompt_cache_key").is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn chat_gateway_sends_both_affinity_headers() {
    let (rows, _h, _c) = one_turn("openai-chat", json!({}), chat_reply("ok")).await;
    let (head, _) = &rows[0];
    assert!(
        header(head, "x-session-id").is_some(),
        "x-session-id: {head}"
    );
    assert!(header(head, "session_id").is_some(), "session_id: {head}");
}

#[tokio::test]
#[serial_test::serial]
async fn chat_omits_affinity_headers_when_disabled() {
    let (rows, _h, _c) = one_turn(
        "openai-chat",
        json!({"prompt_cache_key":false}),
        chat_reply("ok"),
    )
    .await;
    let (head, _) = &rows[0];
    assert!(header(head, "x-session-id").is_none());
    assert!(header(head, "session_id").is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn anthropic_gateway_sends_both_affinity_headers() {
    let (rows, _h, _c) = one_turn(
        "anthropic",
        json!({"model":"claude-opus-5-5","reasoning_effort":"off"}),
        anthropic_reply("ok"),
    )
    .await;
    let (head, _) = &rows[0];
    assert!(
        header(head, "x-session-id").is_some(),
        "x-session-id: {head}"
    );
    assert!(header(head, "session_id").is_some(), "session_id: {head}");
}

#[test]
fn anthropic_mid_system_note_converted_on_gateway_but_kept_direct() {
    use freehand::providers::ProviderRequest;
    use tokio_util::sync::CancellationToken;
    let mk = |api_base: Option<&str>| ProviderRequest {
        cfg: {
            let mut c = json!({"provider":"anthropic","model":"claude-opus-5-5","reasoning_effort":"off","stream":false});
            if let Some(b) = api_base {
                c["api_base"] = json!(b);
            }
            c
        },
        items: vec![
            json!({"role":"user","content":[{"type":"text","text":"hello"}]}),
            json!({"role":"assistant","content":[{"type":"text","text":"working"}]}),
            json!({"role":"user","content":[{"type":"text","text":"go on"}]}),
            json!({"role":"system","content":"mid-conversation note"}),
        ],
        prompt: "prompt".into(),
        tools: vec![],
        session_id: "s".into(),
        token: None,
        credential_kind: "none".into(),
        cancel: CancellationToken::new(),
        stream_tx: None,
        request_tx: None,
        request_ends: vec![],
        steer_inbox: None,
        steerable_interface: false,
    };
    // Direct api.anthropic.com with a takes-system model: the trailing note stays system.
    let direct = freehand::providers::anthropic::AnthropicProvider::body(&mk(None));
    let roles: Vec<&str> = direct
        .get("messages")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|m| m.get("role").and_then(Value::as_str))
        .collect();
    assert!(roles.contains(&"system"), "direct keeps system: {roles:?}");
    // Any gateway host: no mid-conversation system role ever reaches the wire.
    for host in [
        "http://localhost:4000",
        "https://bedrock.amazonaws.com",
        "https://litellm.example.com",
    ] {
        let gateway = freehand::providers::anthropic::AnthropicProvider::body(&mk(Some(host)));
        let roles: Vec<&str> = gateway
            .get("messages")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|m| m.get("role").and_then(Value::as_str))
            .collect();
        assert!(
            !roles.contains(&"system"),
            "gateway {host} must not see role system: {roles:?}"
        );
        // The note text still rides as a user block — append-only, nothing dropped.
        let texts: Vec<String> = gateway
            .get("messages")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter_map(|m| m.get("content"))
            .flat_map(|c| {
                if let Some(arr) = c.as_array() {
                    arr.iter()
                        .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_string))
                        .collect()
                } else {
                    c.as_str().map(|s| vec![s.to_string()]).unwrap_or_default()
                }
            })
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("mid-conversation note")),
            "note survives conversion on {host}: {texts:?}"
        );
    }
}

#[test]
fn anthropic_block_cache_control_shape() {
    use freehand::providers::ProviderRequest;
    use tokio_util::sync::CancellationToken;
    let req = ProviderRequest {
        cfg: json!({"provider":"anthropic","model":"claude-opus-5-5","reasoning_effort":"off","stream":false}),
        items: vec![
            json!({"role":"user","content":[{"type":"text","text":"one"}]}),
            json!({"role":"assistant","content":[{"type":"text","text":"two"}]}),
            json!({"role":"user","content":[{"type":"text","text":"three"}]}),
        ],
        prompt: "the system prompt".into(),
        tools: vec![freehand::agent::bash_tool_spec(false)],
        session_id: "s".into(),
        token: None,
        credential_kind: "none".into(),
        cancel: CancellationToken::new(),
        stream_tx: None,
        request_tx: None,
        request_ends: vec![2],
        steer_inbox: None,
        steerable_interface: false,
    };
    let body = freehand::providers::anthropic::AnthropicProvider::body(&req);
    // No top-level cache_control at all.
    assert!(body.get("cache_control").is_none());
    // System is a marked text block array.
    assert_eq!(
        body.pointer("/system/0/cache_control/type")
            .and_then(Value::as_str),
        Some("ephemeral")
    );
    assert_eq!(
        body.pointer("/system/0/text").and_then(Value::as_str),
        Some("the system prompt")
    );
    // The last tool entry is marked.
    let tools = body.get("tools").and_then(Value::as_array).unwrap();
    assert_eq!(
        tools
            .last()
            .unwrap()
            .pointer("/cache_control/type")
            .and_then(Value::as_str),
        Some("ephemeral")
    );
    // Message breakpoints: tail of the current request plus the historical end,
    // and the grand total never exceeds Anthropic's 4-breakpoint limit.
    let messages = body.get("messages").and_then(Value::as_array).unwrap();
    let msg_marks = messages
        .iter()
        .flat_map(|m| {
            m.get("content")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
        })
        .filter(|b| b.get("cache_control").is_some())
        .count();
    assert!(msg_marks >= 1, "at least the tail is marked: {messages:?}");
    assert!(
        messages
            .last()
            .unwrap()
            .get("content")
            .and_then(Value::as_array)
            .unwrap()
            .last()
            .unwrap()
            .get("cache_control")
            .is_some(),
        "current tail carries a breakpoint"
    );
    let fixed = 1 + tools
        .iter()
        .filter(|t| t.get("cache_control").is_some())
        .count();
    assert!(
        fixed + msg_marks <= 4,
        "total {fixed}+{msg_marks} within limit"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn anthropic_multiturn_trace_verify_rebuilds_exactly() {
    let (base, _seen, join) = serve_raw(2, move |_| anthropic_reply("done"));
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(
        cwd.path(),
        "trace verify",
        false,
        &json!({"provider":"anthropic","api_base":base,"auth":"none","model":"claude-opus-5-5","reasoning_effort":"off"}),
    )
    .unwrap();
    let id = root.file_name().unwrap().to_str().unwrap().to_string();
    let mut agent = run_agent(&root).await;
    agent.append_user("hi");
    agent.run(Some(1)).await.unwrap();
    drop(agent);
    // second turn through a fresh agent so request_ends history builds up
    let mut agent2 = run_agent(&root).await;
    agent2.append_user("again");
    agent2.run(Some(1)).await.unwrap();
    join.join().unwrap();
    let dir = home.path().join(".freehand/trace").join(&id);
    let result = freehand::calltrace::verify(&dir).unwrap();
    assert!(result.total >= 2, "recorded requests: {}", result.total);
    assert_eq!(
        result.exact, result.total,
        "every anthropic request must rebuild exactly, bad: {:?}",
        result.bad
    );
}
