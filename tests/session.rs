use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;

fn read_http_request(stream: &mut std::net::TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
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
    serde_json::from_slice(&buf[header_end..header_end + len]).unwrap()
}

#[test]
fn clean_title_removes_markup_and_bounds_length() {
    assert_eq!(
        freehand::session::clean_title("**Title: \"Fix login redirect\"**"),
        "Fix login redirect"
    );
    assert_eq!(
        freehand::session::clean_title("标题：修复登录。"),
        "修复登录"
    );
    assert_eq!(
        freehand::session::clean_title(&"x".repeat(100))
            .chars()
            .count(),
        80
    );
}

#[tokio::test]
#[serial_test::serial]
async fn auto_title_uses_one_toolless_bounded_call_and_preserves_manual_title() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let bodies2 = bodies.clone();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let body = read_http_request(&mut stream);
        bodies2.lock().unwrap().push(body);
        let response = json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Fix login redirect"}]}],"usage":{"input_tokens":1,"output_tokens":1}});
        let payload = serde_json::to_string(&response).unwrap();
        let raw = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(raw.as_bytes()).unwrap();
    });
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(cwd.path(), "login redirect fails", false, &json!({"provider":"openai-responses","api_base":format!("http://127.0.0.1:{port}/v1"),"auth":"none","model":"gpt-6.1-sol"})).unwrap();
    freehand::session::append_message(
        &root,
        json!({"kind":"assistant","text":"The redirect loop is caused by…"}),
    )
    .unwrap();
    let title = freehand::session::auto_title(&root).await;
    assert_eq!(title.as_deref(), Some("Fix login redirect"));
    server.join().unwrap();
    let bodies = bodies.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0]
            .get("tools")
            .and_then(Value::as_array)
            .is_none_or(|a| a.is_empty())
    );
    let info = freehand::fs_util::read_json(&root.join("session.json"))
        .unwrap()
        .unwrap();
    assert_eq!(
        info.get("title").and_then(Value::as_str),
        Some("Fix login redirect")
    );
    assert!(freehand::session::auto_title(&root).await.is_none());
}

#[test]
#[serial_test::serial]
fn fork_preserves_recovery_state_without_copying_the_live_lock() {
    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(cwd.path(), "fork me", false, &json!({})).unwrap();
    std::fs::write(root.join(".state/custom-state"), "state").unwrap();
    let fork = freehand::session::fork(&root).unwrap();
    assert_eq!(
        std::fs::read_to_string(fork.join(".state/custom-state")).unwrap(),
        "state"
    );
    assert!(!fork.join(".state/session.lock").exists());
    assert!(fork.join(".state/transcript.last_good.json").exists());
}
