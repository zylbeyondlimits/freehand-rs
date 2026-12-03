use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::sync::{Arc, Mutex};

struct MockResponses {
    base: String,
    bodies: Arc<Mutex<Vec<Value>>>,
    join: Option<std::thread::JoinHandle<()>>,
}

fn sse_response(item: Value) -> String {
    let item_event = json!({"type":"response.output_item.done","output_index":0,"item":item});
    let final_response = json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":0},"output_tokens":2}}});
    format!(
        "event: response.output_item.done\ndata: {}\n\nevent: response.completed\ndata: {}\n\n",
        serde_json::to_string(&item_event).unwrap(),
        serde_json::to_string(&final_response).unwrap()
    )
}

impl MockResponses {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let bodies2 = bodies.clone();
        let join = std::thread::spawn(move || {
            for n in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end;
                loop {
                    let read = stream.read(&mut tmp).unwrap();
                    assert!(read > 0);
                    buf.extend_from_slice(&tmp[..read]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
                        break;
                    }
                }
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
                    let read = stream.read(&mut tmp).unwrap();
                    if read == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..read]);
                }
                let body: Value =
                    serde_json::from_slice(&buf[header_end..header_end + len]).unwrap();
                bodies2.lock().unwrap().push(body.clone());
                let item = if n == 0 {
                    let command = r#"python3 -c 'import json,os; p=os.environ["FREEHAND_SESSION"]+"/transcript.json"; d=json.load(open(p)); d["items"]=d["items"][:1]; open(p,"w").write(json.dumps(d))'"#;
                    json!({"type":"function_call","call_id":"call_1","name":"bash","arguments":serde_json::to_string(&json!({"command":command,"timeout_s":10})).unwrap()})
                } else {
                    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done after transcript edit"}]})
                };
                let payload = sse_response(item);
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    payload.len(),
                    payload
                );
                stream.write_all(response.as_bytes()).unwrap();
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}/v1"),
            bodies,
            join: Some(join),
        }
    }
}

#[test]
fn headless_json_multiturn_transcript_edit_and_trace_verify() {
    let server = MockResponses::start();
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let exe = env!("CARGO_BIN_EXE_freehand");
    let output = Command::new(exe)
        .args([
            "-p",
            "test the transcript",
            "--json",
            "--provider",
            "openai-responses",
            "--api-base",
            &server.base,
            "--model",
            "gpt-6.1-sol",
        ])
        .current_dir(cwd.path())
        .env("FREEHAND_HOME", home.path().join(".freehand"))
        .env("HOME", home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(output.status.success(), "stdout={stdout}\nstderr={stderr}");
    let lines: Vec<Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    assert_eq!(
        lines
            .first()
            .and_then(|v| v.get("type"))
            .and_then(Value::as_str),
        Some("session")
    );
    assert!(
        lines
            .iter()
            .any(|v| v.get("type").and_then(Value::as_str) == Some("tool_start"))
    );
    assert!(
        lines
            .iter()
            .any(|v| v.get("type").and_then(Value::as_str) == Some("context_edit"))
    );
    let result = lines.last().unwrap();
    assert_eq!(result.get("type").and_then(Value::as_str), Some("result"));
    assert_eq!(
        result.get("status").and_then(Value::as_str),
        Some("completed")
    );
    assert_eq!(
        result.get("summary").and_then(Value::as_str),
        Some("done after transcript edit")
    );

    let verify = Command::new(exe)
        .args(["trace", "--verify"])
        .current_dir(cwd.path())
        .env("FREEHAND_HOME", home.path().join(".freehand"))
        .env("HOME", home.path())
        .output()
        .unwrap();
    assert!(
        verify.status.success(),
        "{}",
        String::from_utf8_lossy(&verify.stderr)
    );
    assert!(
        String::from_utf8_lossy(&verify.stdout).contains("of 2 requests rebuild exactly as sent")
    );
    server.join.unwrap().join().unwrap();
    let bodies = server.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].get("input").is_some());
    assert!(
        bodies[0]
            .get("tools")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .all(|t| t.get("name").and_then(Value::as_str) == Some("bash"))
    );
}
