use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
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
    stdout: BufReader<ChildStdout>,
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
        let stdout = BufReader::new(child.stdout.take().context("MCP stdout")?);
        Ok(Self {
            child,
            stdin,
            stdout,
            next: 1,
        })
    }
    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next;
        self.next += 1;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        serde_json::to_writer(&mut self.stdin, &msg)?;
        self.stdin.write_all(b"\n")?;
        self.stdin.flush()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if Instant::now() > deadline {
                bail!("MCP request timed out")
            }
            let mut line = String::new();
            if self.stdout.read_line(&mut line)? == 0 {
                bail!("MCP server closed stdout")
            }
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
    let resp = req.send().await?;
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
        let parsed = tokio::time::timeout(Duration::from_secs(30), async {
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
    let cfg = server_config(name)?;
    if cfg.get("url").is_some() {
        let url = cfg.get("url").and_then(Value::as_str).unwrap().to_string();
        let headers = cfg.get("headers").cloned().unwrap_or_else(|| json!({}));
        let (_init, session) =
            http_request(&url, headers.clone(), "initialize", init_params(), 1).await?;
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
            let (r, _) = http_request(&url, headers.clone(), "tools/list", params, 2).await?;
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
        let r = c.request("tools/list", params)?;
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
    let cfg = server_config(name)?;
    if cfg.get("url").is_some() {
        let url = cfg.get("url").and_then(Value::as_str).unwrap().to_string();
        let headers = cfg.get("headers").cloned().unwrap_or_else(|| json!({}));
        let (_init, session) =
            http_request(&url, headers.clone(), "initialize", init_params(), 1).await?;
        let mut call_headers = headers.clone();
        if let Some(sid) = &session {
            call_headers["Mcp-Session-Id"] = json!(sid);
        }
        let (r, _) = http_request(
            &url,
            call_headers,
            "tools/call",
            json!({"name":tool,"arguments":args}),
            2,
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
    let mut c = StdioClient::spawn(name, &cfg)?;
    c.request("initialize", init_params())?;
    c.notify("notifications/initialized", json!({}))?;
    let r = c.request("tools/call", json!({"name":tool,"arguments":args}))?;
    let media = std::env::temp_dir().join("freehand-mcp-media");
    result_text(&r, &media)
}
