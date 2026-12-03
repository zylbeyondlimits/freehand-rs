use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

pub fn servers() -> serde_json::Map<String, Value> {
    crate::config::load_settings()
        .get("mcp_servers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn expand_env(v: &mut Value) {
    match v {
        Value::String(s) => {
            let re = regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap();
            *s = re
                .replace_all(s, |c: &regex::Captures| {
                    std::env::var(&c[1]).unwrap_or_default()
                })
                .to_string();
        }
        Value::Array(a) => {
            for x in a {
                expand_env(x)
            }
        }
        Value::Object(o) => {
            for x in o.values_mut() {
                expand_env(x)
            }
        }
        _ => {}
    }
}

struct StdioClient {
    child: Child,
    stdin: ChildStdin,
    stdout: Receiver<String>,
    next: u64,
}

impl StdioClient {
    fn spawn(name: &str, cfg: &Value) -> Result<Self> {
        let cmd = cfg
            .get("command")
            .and_then(Value::as_str)
            .with_context(|| format!("MCP server {name} has no command"))?;
        let args = cfg
            .get("args")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        let mut c = Command::new(cmd);
        c.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(cwd) = cfg.get("cwd").and_then(Value::as_str) {
            c.current_dir(cwd);
        }
        let mut env: HashMap<String, String> = std::env::vars().collect();
        if let Some(obj) = cfg.get("env").and_then(Value::as_object) {
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    env.insert(k.clone(), s.into());
                }
            }
        }
        c.env_clear().envs(env);
        unsafe {
            use std::os::unix::process::CommandExt;
            c.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = c
            .spawn()
            .with_context(|| format!("start MCP server {name}"))?;
        let stdin = child.stdin.take().context("MCP stdin")?;
        let mut stdout = BufReader::new(child.stdout.take().context("MCP stdout")?);
        let (tx, rx) = channel::<String>();
        std::thread::spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                match stdout.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(line.trim_end().to_string()).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            stdout: rx,
            next: 1,
        })
    }
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_timeout(method, params, Duration::from_secs(30))
    }

    fn request_timeout(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        serde_json::to_writer(&mut self.stdin, &msg)?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        let deadline = Instant::now() + timeout;
        loop {
            if Instant::now() > deadline {
                bail!("MCP request timed out")
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let line = match self.stdout.recv_timeout(remaining) {
                Ok(line) => line,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => bail!("MCP request timed out"),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("MCP server closed stdout")
                }
            };
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = v.get("error") {
                    bail!("MCP error: {err}")
                }
                return Ok(v.get("result").cloned().unwrap_or_else(|| json!({})));
            }
            if v.get("method").and_then(Value::as_str) == Some("ping") {
                let msg = json!({"jsonrpc":"2.0","id":v.get("id").cloned().unwrap_or(Value::Null),"result":{}});
                serde_json::to_writer(&mut self.stdin, &msg)?;
                self.stdin.write_all(b"\n")?;
                self.stdin.flush()?;
            }
        }
    }
    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let msg = json!({"jsonrpc":"2.0","method":method,"params":params});
        serde_json::to_writer(&mut self.stdin, &msg)?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        Ok(())
    }
}

impl Drop for StdioClient {
    fn drop(&mut self) {
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGTERM);
        }
        std::thread::sleep(Duration::from_millis(150));
        if self.child.try_wait().ok().flatten().is_none() {
            unsafe {
                libc::kill(-(self.child.id() as i32), libc::SIGKILL);
            }
        }
        let _ = self.child.wait();
    }
}

fn init_params() -> Value {
    json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"freehand","version":crate::VERSION}})
}

pub async fn http_request(
    url: &str,
    headers: Value,
    method: &str,
    params: Value,
    id: u64,
) -> Result<(Value, Option<String>)> {
    http_request_timeout(url, headers, method, params, id, Duration::from_secs(30)).await
}

pub async fn http_request_timeout(
    url: &str,
    headers: Value,
    method: &str,
    params: Value,
    id: u64,
    timeout: Duration,
) -> Result<(Value, Option<String>)> {
    let client = reqwest::Client::new();
    let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
    let mut req = client
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .json(&msg);
    if let Some(h) = headers.as_object() {
        for (k, v) in h {
            if let Some(s) = v.as_str() {
                req = req.header(k, s)
            }
        }
    }
    let resp = tokio::time::timeout(timeout, req.send())
        .await
        .context("MCP request timed out")??;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        bail!(
            "MCP server rejected the request with HTTP {status}: {}",
            body.chars().take(300).collect::<String>()
        );
    }
    let session = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let is_sse = ctype
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("text/event-stream");
    if is_sse {
        use futures_util::StreamExt;
        let parsed = tokio::time::timeout(timeout, async {
            let mut dec = crate::providers::sse::SseDecoder::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.context("read MCP event stream")?;
                for ev in dec.push(&chunk) {
                    if let Ok(v) = serde_json::from_str::<Value>(&ev.data)
                        && v.get("id").and_then(Value::as_u64) == Some(id)
                    {
                        return Ok(v);
                    }
                }
            }
            for ev in dec.finish() {
                if let Ok(v) = serde_json::from_str::<Value>(&ev.data)
                    && v.get("id").and_then(Value::as_u64) == Some(id)
                {
                    return Ok(v);
                }
            }
            bail!("MCP stream ended before response")
        })
        .await
        .context("MCP request timed out")??;
        if let Some(err) = parsed.get("error") {
            bail!("MCP error: {err}")
        }
        Ok((
            parsed.get("result").cloned().unwrap_or_else(|| json!({})),
            session,
        ))
    } else {
        let v: Value = resp.json().await?;
        if let Some(err) = v.get("error") {
            bail!("MCP error: {err}")
        }
        Ok((
            v.get("result").cloned().unwrap_or_else(|| json!({})),
            session,
        ))
    }
}

pub fn server_config(name: &str) -> Result<Value> {
    let mut cfg = servers()
        .remove(name)
        .with_context(|| format!("unknown MCP server `{name}`"))?;
    expand_env(&mut cfg);
    Ok(cfg)
}

pub fn result_text(result: &Value, media_dir: &std::path::Path) -> Result<String> {
    let mut parts = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for c in content {
            match c.get("type").and_then(Value::as_str) {
                Some("text") => parts.push(
                    c.get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                Some("image") | Some("audio") => {
                    let ext = if c.get("type").and_then(Value::as_str) == Some("image") {
                        "png"
                    } else {
                        "bin"
                    };
                    let data = c.get("data").and_then(Value::as_str).unwrap_or("");
                    use base64::Engine;
                    let bytes = base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .unwrap_or_default();
                    std::fs::create_dir_all(media_dir)?;
                    if let Ok(rd) = std::fs::read_dir(media_dir) {
                        for entry in rd.flatten() {
                            let stale = entry
                                .metadata()
                                .and_then(|m| m.modified())
                                .ok()
                                .and_then(|t| t.elapsed().ok())
                                .is_some_and(|d| d.as_secs() > 86400);
                            if stale {
                                let _ = std::fs::remove_file(entry.path());
                            }
                        }
                    }
                    let path = media_dir.join(format!(
                        "mcp-{}{}.{}",
                        chrono::Utc::now().timestamp_millis(),
                        parts.len(),
                        ext
                    ));
                    std::fs::write(&path, bytes)?;
                    parts.push(format!(
                        "[{} saved to {}]",
                        c.get("type").and_then(Value::as_str).unwrap_or("media"),
                        path.display()
                    ));
                }
                Some("resource") => parts.push(
                    c.get("resource")
                        .and_then(|r| r.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                ),
                _ => {}
            }
        }
    }
    if parts.is_empty()
        && let Some(sc) = result.get("structuredContent")
    {
        return Ok(serde_json::to_string_pretty(sc)?);
    }
    Ok(parts.join("\n"))
}

pub async fn tools(name: &str, tool: Option<&str>) -> Result<Value> {
    tools_timeout(name, tool, Duration::from_secs(120)).await
}

pub async fn tools_timeout(name: &str, tool: Option<&str>, timeout: Duration) -> Result<Value> {
    let cfg = server_config(name)?;
    if cfg.get("url").is_some() {
        let url = cfg
            .get("url")
            .and_then(Value::as_str)
            .context("MCP server url must be a string")?
            .to_string();
        let headers = cfg.get("headers").cloned().unwrap_or_else(|| json!({}));
        let (_init, session) = http_request_timeout(
            &url,
            headers.clone(),
            "initialize",
            init_params(),
            1,
            timeout,
        )
        .await?;
        let mut headers = headers;
        if let Some(sid) = session {
            headers["Mcp-Session-Id"] = json!(sid);
        }
        let mut cursor = Value::Null;
        let mut all = Vec::new();
        for page in 0..50 {
            let _ = page;
            let params = if cursor.is_null() {
                json!({})
            } else {
                json!({"cursor":cursor})
            };
            let (r, _) =
                http_request_timeout(&url, headers.clone(), "tools/list", params, 2, timeout)
                    .await?;
            if let Some(arr) = r.get("tools").and_then(Value::as_array) {
                all.extend(arr.clone())
            }
            cursor = r.get("nextCursor").cloned().unwrap_or(Value::Null);
            if cursor.is_null() {
                break;
            }
        }
        if let Some(t) = tool {
            return Ok(all
                .into_iter()
                .find(|x| x.get("name").and_then(Value::as_str) == Some(t))
                .unwrap_or_else(|| json!({"error":"tool not found"})));
        }
        return Ok(json!(all));
    }
    if cfg.get("persistent").and_then(Value::as_bool) == Some(true) {
        let all = persistent_tools(name, &cfg, timeout)?;
        if let Some(t) = tool {
            return Ok(all
                .into_iter()
                .find(|x| x.get("name").and_then(Value::as_str) == Some(t))
                .unwrap_or_else(|| json!({"error":"tool not found"})));
        }
        return Ok(json!(all));
    }
    let mut c = StdioClient::spawn(name, &cfg)?;
    c.request("initialize", init_params())?;
    c.notify("notifications/initialized", json!({}))?;
    let mut cursor = Value::Null;
    let mut all = Vec::new();
    for _ in 0..50 {
        let params = if cursor.is_null() {
            json!({})
        } else {
            json!({"cursor":cursor})
        };
        let r = c.request_timeout("tools/list", params, timeout)?;
        if let Some(arr) = r.get("tools").and_then(Value::as_array) {
            all.extend(arr.clone())
        }
        cursor = r.get("nextCursor").cloned().unwrap_or(Value::Null);
        if cursor.is_null() {
            break;
        }
    }
    if let Some(t) = tool {
        return Ok(all
            .into_iter()
            .find(|x| x.get("name").and_then(Value::as_str) == Some(t))
            .unwrap_or_else(|| json!({"error":"tool not found"})));
    }
    Ok(json!(all))
}

pub async fn call(name: &str, tool: &str, args: Value) -> Result<String> {
    call_timeout(name, tool, args, Duration::from_secs(120)).await
}

pub async fn call_timeout(
    name: &str,
    tool: &str,
    args: Value,
    timeout: Duration,
) -> Result<String> {
    let cfg = server_config(name)?;
    if cfg.get("url").is_some() {
        let url = cfg
            .get("url")
            .and_then(Value::as_str)
            .context("MCP server url must be a string")?
            .to_string();
        let headers = cfg.get("headers").cloned().unwrap_or_else(|| json!({}));
        let (_init, session) = http_request_timeout(
            &url,
            headers.clone(),
            "initialize",
            init_params(),
            1,
            timeout,
        )
        .await?;
        let mut call_headers = headers.clone();
        if let Some(sid) = &session {
            call_headers["Mcp-Session-Id"] = json!(sid);
        }
        let (r, _) = http_request_timeout(
            &url,
            call_headers,
            "tools/call",
            json!({"name":tool,"arguments":args}),
            2,
            timeout,
        )
        .await?;
        if let Some(sid) = session {
            let client = reqwest::Client::new();
            let mut req = client.delete(&url).header("Mcp-Session-Id", sid);
            if let Some(h) = headers.as_object() {
                for (k, v) in h {
                    if let Some(s) = v.as_str() {
                        req = req.header(k, s)
                    }
                }
            }
            let _ = req.send().await;
        }
        let media = std::env::temp_dir().join("freehand-mcp-media");
        return result_text(&r, &media);
    }
    if cfg.get("persistent").and_then(Value::as_bool) == Some(true) {
        let r = persistent_call(name, &cfg, tool, args, timeout)?;
        let media = std::env::temp_dir().join("freehand-mcp-media");
        return result_text(&r, &media);
    }
    let mut c = StdioClient::spawn(name, &cfg)?;
    c.request("initialize", init_params())?;
    c.notify("notifications/initialized", json!({}))?;
    let r = c.request_timeout("tools/call", json!({"name":tool,"arguments":args}), timeout)?;
    let media = std::env::temp_dir().join("freehand-mcp-media");
    result_text(&r, &media)
}

fn socket_path(name: &str, spec: &Value) -> Result<std::path::PathBuf> {
    let mut expanded = spec.clone();
    expand_env(&mut expanded);
    let sig = crate::fs_util::sha256_hex(
        serde_json::to_string(&json!({
            "command": expanded.get("command").cloned().unwrap_or(Value::Null),
            "args": expanded.get("args").cloned().unwrap_or_else(|| json!([])),
            "cwd": expanded.get("cwd").cloned().unwrap_or(Value::Null),
            "env": expanded.get("env").cloned().unwrap_or_else(|| json!({})),
        }))?
        .as_bytes(),
    );
    let root = crate::fs_util::freehand_home().join("mcp");
    crate::fs_util::ensure_private_dir(&root)?;
    let short: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(20)
        .collect();
    let mut path = root.join(format!("{short}-{}.sock", &sig[..12]));
    if path.to_string_lossy().len() > 96 {
        path = std::env::temp_dir().join(format!(
            "fh-mcp-{}-{}.sock",
            unsafe { libc::getuid() },
            &sig[..12]
        ));
    }
    Ok(path)
}

fn sock_call(path: &std::path::Path, payload: Value, timeout: Duration) -> Result<Value> {
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(path)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all((serde_json::to_string(&payload)? + "\n").as_bytes())?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut raw = String::new();
    use std::io::Read;
    stream.read_to_string(&mut raw)?;
    let data: Value =
        serde_json::from_str(raw.trim()).context("invalid persistent MCP proxy response")?;
    if let Some(err) = data.get("error").and_then(Value::as_str) {
        bail!(err.to_string())
    }
    Ok(data)
}

fn ensure_persistent(name: &str, spec: &Value, timeout: Duration) -> Result<std::path::PathBuf> {
    let sock = socket_path(name, spec)?;
    if sock.exists() && sock_call(&sock, json!({"op":"ping"}), Duration::from_secs(2)).is_ok() {
        return Ok(sock);
    }
    // Serialize startup before touching the socket path: unlinking a live daemon's
    // socket underneath it would strand every later client.
    let lock_path = sock.with_extension("lock");
    let _startup_lock = crate::fs_util::FileLock::lock(&lock_path)?;
    if sock.exists() && sock_call(&sock, json!({"op":"ping"}), Duration::from_secs(2)).is_ok() {
        return Ok(sock);
    }
    let _ = std::fs::remove_file(&sock);
    let exe = std::env::current_exe().context("locate freehand executable")?;
    let mut cmd = Command::new(exe);
    cmd.args(["mcp", "_daemon", name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("start persistent MCP daemon")?;
    let deadline = Instant::now() + timeout.min(Duration::from_secs(15));
    while Instant::now() < deadline {
        if sock.exists() && sock_call(&sock, json!({"op":"ping"}), Duration::from_secs(2)).is_ok() {
            return Ok(sock);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    bail!("the persistent MCP server did not start in time")
}

fn persistent_tools(name: &str, spec: &Value, timeout: Duration) -> Result<Vec<Value>> {
    let sock = ensure_persistent(name, spec, timeout)?;
    let socket_timeout = timeout + Duration::from_secs(5);
    Ok(sock_call(
        &sock,
        json!({"op":"tools","timeout_ms":timeout.as_millis() as u64}),
        socket_timeout,
    )?
    .get("tools")
    .and_then(Value::as_array)
    .cloned()
    .unwrap_or_default())
}

fn persistent_call(
    name: &str,
    spec: &Value,
    tool: &str,
    args: Value,
    timeout: Duration,
) -> Result<Value> {
    let sock = ensure_persistent(name, spec, timeout)?;
    let socket_timeout = timeout + Duration::from_secs(5);
    Ok(sock_call(
        &sock,
        json!({"op":"call","tool":tool,"arguments":args,"timeout_ms":timeout.as_millis() as u64}),
        socket_timeout,
    )?
    .get("result")
    .cloned()
    .unwrap_or_else(|| json!({})))
}

/// Serve one persistent stdio MCP server behind a private Unix socket until idle for five minutes.
pub fn serve_daemon(name: &str, idle: Duration) -> Result<i32> {
    use std::os::unix::net::UnixListener;
    let spec = server_config(name)?;
    if spec.get("url").is_some() {
        bail!("persistent MCP daemons are only for stdio servers")
    }
    let sock = socket_path(name, &spec)?;
    let _ = std::fs::remove_file(&sock);
    let listener = UnixListener::bind(&sock)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600))?;
    }
    let mut client = StdioClient::spawn(name, &spec)?;
    client.request("initialize", init_params())?;
    client.notify("notifications/initialized", json!({}))?;
    let deadline_start = Instant::now();
    let mut last_active = Instant::now();
    listener.set_nonblocking(true)?;
    while last_active.elapsed() < idle {
        match listener.accept() {
            Ok((mut conn, _)) => {
                // macOS accepts sockets with the listener's O_NONBLOCK; proxy reads are blocking.
                let _ = conn.set_nonblocking(false);
                let mut buf = String::new();
                use std::io::Read;
                let _ = conn.read_to_string(&mut buf);
                if !client.alive() {
                    match StdioClient::spawn(name, &spec).and_then(|mut c| {
                        c.request("initialize", init_params())?;
                        c.notify("notifications/initialized", json!({}))?;
                        Ok(c)
                    }) {
                        Ok(c) => client = c,
                        Err(e) => {
                            let reply = json!({"error":format!("MCP child exited and restart failed: {e}")});
                            let _ =
                                conn.write_all((serde_json::to_string(&reply)? + "\n").as_bytes());
                            continue;
                        }
                    }
                }
                let reply = match serde_json::from_str::<Value>(buf.trim()) {
                    Ok(req) => {
                        let timeout = Duration::from_millis(
                            req.get("timeout_ms")
                                .and_then(Value::as_u64)
                                .unwrap_or(30_000),
                        );
                        match req.get("op").and_then(Value::as_str) {
                        Some("ping") => json!({"ok":true}),
                        Some("tools") => {
                            let mut cursor = Value::Null;
                            let mut all = Vec::new();
                            let mut error = None;
                            for _ in 0..50 {
                                let params = if cursor.is_null() { json!({}) } else { json!({"cursor":cursor}) };
                                match client.request_timeout("tools/list", params, timeout) {
                                    Ok(r) => {
                                        if let Some(arr) = r.get("tools").and_then(Value::as_array) { all.extend(arr.clone()) }
                                        cursor = r.get("nextCursor").cloned().unwrap_or(Value::Null);
                                        if cursor.is_null() { break }
                                    }
                                    Err(e) => { error = Some(e.to_string()); break }
                                }
                            }
                            if let Some(e) = error { json!({"error":e}) } else { json!({"tools":all}) }
                        }
                        Some("call") => match client.request_timeout(
                            "tools/call",
                            json!({"name":req.get("tool").and_then(Value::as_str).unwrap_or(""),"arguments":req.get("arguments").cloned().unwrap_or_else(||json!({}))}),
                            timeout,
                        ) {
                            Ok(result) => json!({"result":result}),
                            Err(e) => json!({"error":e.to_string()}),
                        },
                        Some("stop") => {
                            let _ = conn.write_all(b"{\"ok\":true}\n");
                            break;
                        }
                        _ => json!({"error":"unknown op"}),
                        }
                    }
                    Err(e) => json!({"error":format!("invalid request: {e}")}),
                };
                let _ = conn.write_all((serde_json::to_string(&reply)? + "\n").as_bytes());
                last_active = Instant::now();
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if deadline_start.elapsed() > Duration::from_secs(365 * 86400) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let _ = std::fs::remove_file(&sock);
    Ok(0)
}
