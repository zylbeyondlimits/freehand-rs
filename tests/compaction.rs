use serde_json::{Value, json};
use std::io::{Read, Write};
use std::net::TcpListener;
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

#[tokio::test]
#[serial_test::serial]
async fn opt_in_compaction_replaces_prefix_before_main_call() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    let bodies2 = bodies.clone();
    let server = std::thread::spawn(move || {
        for n in 0..2 {
            let (mut stream, _) = listener.accept().unwrap();
            let body = read_request(&mut stream);
            bodies2.lock().unwrap().push(body);
            let (ctype, payload) = if n == 0 {
                let response = json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"summary of earlier work"}]}],"usage":{"input_tokens":1,"output_tokens":1}});
                (
                    "application/json",
                    serde_json::to_string(&response).unwrap(),
                )
            } else {
                let item = json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}});
                let final_response = json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":1}}});
                (
                    "text/event-stream",
                    format!("data: {}\n\ndata: {}\n\n", item, final_response),
                )
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {ctype}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
                payload.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        }
    });

    let home = tempfile::tempdir().unwrap();
    unsafe {
        std::env::set_var("FREEHAND_HOME", home.path().join(".freehand"));
    }
    let cwd = tempfile::tempdir().unwrap();
    let root = freehand::session::create(cwd.path(), &format!("{} original detailed request", "long ".repeat(500)), false, &json!({"provider":"openai-responses","api_base":format!("http://127.0.0.1:{port}/v1"),"auth":"none","model":"gpt-6.1-sol"})).unwrap();
    let tpath = root.join("transcript.json");
    let mut transcript: Value = serde_json::from_slice(&std::fs::read(&tpath).unwrap()).unwrap();
    transcript.get_mut("items").unwrap().as_array_mut().unwrap().push(json!({"type":"message","role":"user","content":[{"type":"input_text","text":"latest user question"}]}));
    freehand::fs_util::atomic_write_json(&tpath, &transcript).unwrap();
    let cpath = root.join("config.json");
    let mut cfg: Value = serde_json::from_slice(&std::fs::read(&cpath).unwrap()).unwrap();
    cfg["compaction"] = json!({"enabled":true,"threshold_tokens":1,"keep_recent_tokens":20000});
    freehand::fs_util::atomic_write_json(&cpath, &cfg).unwrap();

    let mut agent = freehand::agent::Agent::new(
        &root,
        cfg,
        false,
        None,
        tokio_util::sync::CancellationToken::new(),
    )
    .unwrap();
    let reply = agent.run(Some(3)).await.unwrap();
    assert_eq!(reply, "done");
    server.join().unwrap();
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert!(
        bodies[0]["input"]
            .to_string()
            .contains("original detailed request")
    );
    assert!(!bodies[1]["input"].to_string().contains("long long long"));
    assert!(
        bodies[1]["input"]
            .to_string()
            .contains("summary of earlier work")
    );
    let first = agent.transcript.items[0].to_string();
    assert!(first.contains("summary of earlier work"));
    assert!(
        agent.transcript.items[1]
            .to_string()
            .contains("latest user question")
    );
}
