use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};

fn read_request(stream: &mut std::net::TcpStream) -> Value {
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

fn write_response(
    stream: &mut std::net::TcpStream,
    status: &str,
    ctype: &str,
    body: &str,
    extra: &str,
) {
    let r = format!(
        "HTTP/1.1 {status}\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n{extra}\r\n{}",
        body.len(),
        body
    );
    stream.write_all(r.as_bytes()).unwrap();
}

fn completed_sse(text: &str) -> String {
    let item = json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}});
    let done = json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":1,"input_tokens_details":{"cached_tokens":0},"output_tokens":1}}});
    format!(
        "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
        item, done
    )
}

fn start_two(
    first_status: &'static str,
    first_extra: &'static str,
) -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let bodies2 = bodies.clone();
    std::thread::spawn(move || {
        for n in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_request(&mut stream);
            bodies2.lock().unwrap().push(body);
            if n == 0 {
                write_response(
                    &mut stream,
                    first_status,
                    "application/json",
                    r#"{"error":{"message":"reject context","code":"invalid_context"}}"#,
                    first_extra,
                );
            } else {
                let payload = completed_sse("recovered");
                write_response(&mut stream, "200 OK", "text/event-stream", &payload, "");
            }
        }
    });
    (format!("http://127.0.0.1:{port}/v1"), bodies)
}

fn run_cli(base: &str, home: &tempfile::TempDir, cwd: &tempfile::TempDir) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_freehand"))
        .args([
            "-p",
            "latest user prompt",
            "--json",
            "--provider",
            "openai-responses",
            "--api-base",
            base,
            "--model",
            "gpt-6.1-sol",
        ])
        .current_dir(cwd.path())
        .env("FREEHAND_HOME", home.path().join(".freehand"))
        .env("HOME", home.path())
        .output()
        .unwrap()
}

#[test]
fn permanent_400_without_edits_errors_but_keeps_user_prompt() {
    // With no transcript edit pending there is nothing invalid to roll back: the error
    // propagates instead of looping, and the accepted user message stays in transcript.json.
    let (base, bodies) = start_two("400 Bad Request", "");
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let out = run_cli(&base, &home, &cwd);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("\"status\":\"error\"") || !out.status.success(),
        "permanent 400 must surface as an error: {stdout}"
    );
    let session = String::from_utf8_lossy(&out.stdout);
    let root = session
        .lines()
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
        .and_then(|v| v.get("path").and_then(Value::as_str).map(str::to_string))
        .expect("session path");
    let transcript = std::fs::read_to_string(format!("{root}/transcript.json")).unwrap();
    assert!(
        transcript.contains("latest user prompt"),
        "user prompt must survive the failed turn: {transcript}"
    );
    drop(bodies);
}

#[test]
fn retries_429_and_honors_retry_after() {
    let (base, bodies) = start_two("429 Too Many Requests", "retry-after: 0");
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let out = run_cli(&base, &home, &cwd);
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(bodies.lock().unwrap().len(), 2);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains(r#""type":"retry"#), "{stdout}");
}

#[test]
fn repeated_transcript_edits_do_not_duplicate_preserved_tail() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join(".state")).unwrap();
    let initial = json!({"items":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hello"}]}]});
    freehand::fs_util::atomic_write_json(&root.path().join("transcript.json"), &initial).unwrap();
    let mut t = freehand::transcript::Transcript::new(root.path());
    t.load_initial().unwrap();
    // Simulate a completed tool result appended in memory after the saved prefix.
    t.items
        .push(json!({"type":"function_call_output","call_id":"c","output":"tail"}));
    let edited = json!({"items":[{"type":"message","role":"user","content":[{"type":"input_text","text":"edited"}]},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"adopted prefix"}]}]});
    freehand::fs_util::atomic_write_json(&root.path().join("transcript.json"), &edited).unwrap();
    assert!(t.load_if_edited().unwrap().is_some());
    assert_eq!(t.items.len(), 3);
    // A second edit starts from the adopted disk prefix, not the pre-edit saved length; the tail is still singular.
    let edited2 = json!({"items":[{"type":"message","role":"user","content":[{"type":"input_text","text":"edited twice"}]}]});
    freehand::fs_util::atomic_write_json(&root.path().join("transcript.json"), &edited2).unwrap();
    assert!(t.load_if_edited().unwrap().is_some());
    assert_eq!(t.items.len(), 2);
    assert_eq!(
        t.items
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call_output"))
            .count(),
        1
    );
}
