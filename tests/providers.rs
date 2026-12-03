use freehand::providers::{self, ProviderRequest};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[test]
fn provider_conversion_roundtrips_tool_calls() {
    let responses_items = vec![
        json!({"type":"message","role":"user","content":[{"type":"input_text","text":"do it"}]}),
        json!({"type":"function_call","call_id":"call:bad/slash","name":"bash","arguments":"{\"command\":\"true\"}"}),
        json!({"type":"function_call_output","call_id":"call:bad/slash","output":"ok"}),
    ];
    let anth = providers::responses_to_anthropic(&responses_items);
    assert!(
        anth.iter()
            .any(|i| serde_json::to_string(i).unwrap().contains("tool_use"))
    );
    assert!(anth.iter().all(
        |i| !serde_json::to_string(i).unwrap().contains("call:bad/slash")
            || serde_json::to_string(i).unwrap().contains("toolu_")
            || serde_json::to_string(i).unwrap().contains("callbadslash")
    ));
    let chat = providers::responses_to_chat(&responses_items);
    assert!(chat.iter().any(|i| i.get("tool_calls").is_some()));
    assert!(
        chat.iter()
            .any(|i| i.get("role").and_then(Value::as_str) == Some("tool"))
    );
    let back = providers::chat_to_responses(&chat);
    assert!(
        back.iter()
            .any(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
    );
    assert!(
        back.iter()
            .any(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
    );
}

#[test]
fn sse_decoder_strips_bom_and_joins_multiline_data() {
    let mut d = providers::sse::SseDecoder::new();
    let events = d.push(b"\xef\xbb\xbfevent: x\ndata: one\ndata: two\n\n");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event.as_deref(), Some("x"));
    assert_eq!(events[0].data, "one\ntwo");
}

fn req(cfg: Value, items: Vec<Value>) -> ProviderRequest {
    ProviderRequest {
        cfg,
        items,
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

#[test]
fn chat_vendor_fields_are_not_sent_to_local_gateways() {
    let cfg = json!({"model":"deepseek-v4-pro","api_base":"http://127.0.0.1:1234/v1","stream":true,"reasoning_effort":"high"});
    let body = freehand::providers::chat::ChatProvider::body(&req(cfg, vec![]));
    assert!(body.get("thinking").is_none());
    assert!(body.get("reasoning_effort").is_none());
}

#[test]
fn chat_vendor_fields_are_sent_to_known_vendor_hosts() {
    let cfg = json!({"model":"deepseek-v4-pro","api_base":"https://api.deepseek.com/v1","stream":true,"reasoning_effort":"high"});
    let body = freehand::providers::chat::ChatProvider::body(&req(cfg, vec![]));
    assert_eq!(
        body.get("thinking")
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str),
        Some("enabled")
    );
    assert_eq!(
        body.get("reasoning_effort").and_then(Value::as_str),
        Some("high")
    );
}

#[test]
fn compaction_split_never_separates_tool_call_and_result() {
    let items = vec![
        json!({"role":"user","content":"start"}),
        json!({"type":"function_call","call_id":"c","name":"bash","arguments":"{}"}),
        json!({"type":"function_call_output","call_id":"c","output":"done"}),
        json!({"role":"user","content":"next"}),
    ];
    let split = freehand::compaction::choose_split(&items, 1);
    assert_eq!(split, 3);
}

#[test]
fn anthropic_wire_body_matches_native_messages_contract() {
    let mut req = ProviderRequest {
        cfg: json!({"provider":"anthropic","model":"claude-opus-5-5","reasoning_effort":"off","reasoning_summary":"auto","stream":true}),
        items: vec![
            json!({"role":"user","content":[{"type":"text","text":"hello"}]}),
            json!({"role":"system","content":"note"}),
        ],
        prompt: "prompt".into(),
        tools: vec![freehand::agent::bash_tool_spec(false)],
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
    let body = freehand::providers::anthropic::AnthropicProvider::body(&req);
    // Block-level cache_control: the system prompt rides as a marked text block, the last
    // tool entry carries the other fixed breakpoint, and no top-level field survives.
    assert!(body.get("cache_control").is_none());
    assert_eq!(
        body.pointer("/system/0/text").and_then(Value::as_str),
        Some("prompt")
    );
    assert_eq!(
        body.pointer("/system/0/cache_control/type")
            .and_then(Value::as_str),
        Some("ephemeral")
    );
    assert_eq!(
        body.pointer("/tools/0/cache_control/type")
            .and_then(Value::as_str),
        Some("ephemeral")
    );
    assert_eq!(
        body.pointer("/tools/0/eager_input_streaming")
            .and_then(Value::as_bool),
        Some(true)
    );
    // effort "off" disables thinking entirely instead of sending a bogus effort level.
    assert!(body.get("output_config").is_none());
    assert!(body.get("thinking").is_none());
    let mut req_on = req.clone();
    req_on.cfg["reasoning_effort"] = json!("medium");
    let body_on = freehand::providers::anthropic::AnthropicProvider::body(&req_on);
    assert_eq!(
        body_on
            .pointer("/output_config/effort")
            .and_then(Value::as_str),
        Some("medium")
    );
    assert_eq!(
        body_on.pointer("/thinking/display").and_then(Value::as_str),
        Some("summarized")
    );
    assert_eq!(
        body.pointer("/messages/1/role").and_then(Value::as_str),
        Some("system")
    );
    req.cfg["model"] = json!("claude-sonnet-4-5");
    let old = freehand::providers::anthropic::AnthropicProvider::body(&req);
    assert!(old.get("thinking").is_none());
    assert_eq!(old.get("max_tokens").and_then(Value::as_u64), Some(64000));
}

#[test]
fn compaction_is_strictly_opt_in_and_rejects_boolean_budgets() {
    assert_eq!(
        freehand::compaction::defaults()
            .get("enabled")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert!(
        freehand::compaction::validate(Some(&json!({"enabled":true,"threshold_tokens":true})))
            .is_err()
    );
    assert!(
        freehand::compaction::validate(Some(&json!({"enabled":true,"threshold_tokens":1000})))
            .is_ok()
    );
}

#[test]
fn anthropic_marks_prior_request_end_as_cache_breakpoint() {
    let messages = vec![
        json!({"role":"user","content":[{"type":"text","text":"one"}]}),
        json!({"role":"assistant","content":[{"type":"text","text":"two"}]}),
        json!({"role":"user","content":[{"type":"text","text":"three"}]}),
    ];
    // The tail of the current request is always a candidate now: with room for two
    // breakpoints both the historical end and the current tail are marked.
    let points =
        freehand::providers::anthropic::AnthropicProvider::cache_points(&[2], &messages, 2);
    assert_eq!(points, vec![1, 2]);
    let marked =
        freehand::providers::anthropic::AnthropicProvider::mark_cache_points(&messages, &points);
    assert_eq!(
        marked[1]
            .pointer("/content/0/cache_control/type")
            .and_then(Value::as_str),
        Some("ephemeral")
    );
    assert_eq!(
        marked[2]
            .pointer("/content/0/cache_control/type")
            .and_then(Value::as_str),
        Some("ephemeral")
    );
    // A budget of one keeps only the freshest breakpoint: the current tail wins over history.
    let tight = freehand::providers::anthropic::AnthropicProvider::cache_points(&[2], &messages, 1);
    assert_eq!(tight, vec![2]);
}
