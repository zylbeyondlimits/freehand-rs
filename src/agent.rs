use crate::{
    auth, bash,
    calltrace::CallTrace,
    compaction, fs_util,
    hooks::HookRunner,
    meter,
    providers::{self, Provider, ProviderError, ProviderRequest},
    transcript::Transcript,
};
use anyhow::Result;
use futures_util::StreamExt;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio_util::sync::CancellationToken;

pub const MAX_TIMEOUT_S: u64 = 86400;

pub fn bash_tool_spec(include_description: bool) -> Value {
    let mut props = json!({
        "command":{"type":"string","description":"The bash command to run."},
        "timeout_s":{"type":"integer","minimum":1,"maximum":86400,"description":"Timeout in seconds, 1 to 86400. Omit for the configured default (120 unless changed)."}
    });
    if include_description {
        props["description"] = json!({"type":"string","description":"A short human-readable description of what this command does."});
    }
    json!({
        "type":"function",
        "name":"bash",
        "description":"Run a bash command (bash -lc) as the current user in the workdir from config.json. Returns combined stdout+stderr and the exit code; the process group is terminated after timeout_s seconds (default from config.json). For a job that should keep running, start it detached and log to a file: nohup CMD > LOG 2>&1 &  then read LOG later.",
        "parameters":{"type":"object","properties":props,"required":["command"],"additionalProperties":false}
    })
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input: u64,
    pub cached: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
}

pub fn canonical_usage(usage: &Value) -> Usage {
    // Anthropic reports input_tokens as the UNCACHED portion only; the canonical total
    // input is input_tokens + cache_read_input_tokens + cache_creation_input_tokens.
    let cache_read = usage
        .get("cache_read_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cache_creation = usage
        .get("cache_creation_input_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let raw_input = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| usage.get("input_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let input = if cache_read > 0
        || cache_creation > 0
        || usage.get("cache_read_input_tokens").is_some()
        || usage.get("cache_creation_input_tokens").is_some()
    {
        raw_input + cache_read + cache_creation
    } else {
        raw_input
    };
    let cached = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
        })
        .or_else(|| usage.get("cache_read_input_tokens").and_then(Value::as_u64))
        .unwrap_or(0);
    let cache_write = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cache_write_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    let output = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = usage
        .get("output_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .or_else(|| {
            usage
                .get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_u64)
        })
        .unwrap_or(0);
    Usage {
        input,
        cached,
        cache_write,
        output,
        reasoning,
    }
}

pub struct Agent {
    pub root: PathBuf,
    pub config: Value,
    pub provider: Box<dyn Provider>,
    pub transcript: Transcript,
    pub prompt: String,
    pub turn: usize,
    pub usage: Usage,
    pub cost_usd: f64,
    pub model_calls: usize,
    pub tool_calls: usize,
    pub notes: VecDeque<String>,
    pub event_tx: Option<UnboundedSender<Value>>,
    pub trace: Option<CallTrace>,
    pub cancel: CancellationToken,
    pub steer_inbox: providers::SteerInbox,
    pub interactive: bool,
    pub started: Instant,
    pub last_reply: String,
    pub status: String,
    pub request_ends: Vec<usize>,
    pub edit_boundary: Option<usize>,
    pub last_context_tokens: u64,
}

struct PreparedCall {
    call_id: String,
    command: String,
    timeout: u64,
    workdir: PathBuf,
    outpath: PathBuf,
    env: std::collections::HashMap<String, String>,
}

pub async fn one_shot(config: Value, prompt: &str, text: &str) -> Result<(String, bool)> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().join("title");
    std::fs::create_dir_all(root.join(".state"))?;
    crate::fs_util::atomic_write_json(&root.join("transcript.json"), &json!({"items":[]}))?;
    std::fs::write(root.join("prompt.md"), prompt)?;
    let mut cfg = config;
    cfg["stream"] = json!(false);
    cfg["status_line"] = json!(false);
    cfg["progress_updates"] = json!(false);
    let mut agent = Agent::new(&root, cfg, false, None, CancellationToken::new())?;
    let (token, credential_kind) = agent.credential().await?;
    let user = agent
        .provider
        .user(&[json!({"type":"input_text","text":text})]);
    let request = ProviderRequest {
        cfg: agent.config.clone(),
        items: vec![user],
        prompt: prompt.to_string(),
        tools: vec![],
        session_id: "title".into(),
        token,
        credential_kind,
        cancel: CancellationToken::new(),
        stream_tx: None,
        request_tx: None,
        request_ends: vec![],
        steer_inbox: None,
        steerable_interface: false,
    };
    let mut last_error = None;
    let mut response = None;
    for _ in 0..2 {
        match tokio::time::timeout(
            Duration::from_secs(20),
            agent.provider.send(request.clone()),
        )
        .await
        {
            Ok(Ok(resp)) => {
                response = Some(resp);
                break;
            }
            Ok(Err(e)) => last_error = Some(e.to_string()),
            Err(_) => last_error = Some("title request timed out".into()),
        }
    }
    let resp = response.ok_or_else(|| {
        anyhow::anyhow!(last_error.unwrap_or_else(|| "title request failed".into()))
    })?;
    let (output, calls, reply) = agent.provider.digest(&resp, false);
    let _ = output;
    Ok((reply, !calls.is_empty()))
}

impl Agent {
    pub fn new(
        root: &Path,
        config: Value,
        interactive: bool,
        event_tx: Option<UnboundedSender<Value>>,
        cancel: CancellationToken,
    ) -> Result<Self> {
        let provider = providers::get(config.get("provider").and_then(Value::as_str));
        let mut transcript = Transcript::new(root);
        transcript.load_initial()?;
        let raw_prompt = std::fs::read_to_string(root.join("prompt.md"))
            .unwrap_or_else(|_| crate::prompt::RUNTIME_PROMPT.to_string());
        let progress = config
            .get("progress_updates")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mut prompt = crate::prompt::render_prompt(
            &raw_prompt,
            &transcript.path,
            provider.image_part(),
            progress,
        );
        if interactive {
            prompt.push_str(crate::prompt::INTERACTIVE_NOTE);
        }
        let trace = CallTrace::new(root).ok().flatten();
        Ok(Self {
            root: root.to_path_buf(),
            config,
            provider,
            transcript,
            prompt,
            turn: 0,
            usage: Usage::default(),
            last_context_tokens: 0,
            cost_usd: 0.0,
            model_calls: 0,
            tool_calls: 0,
            notes: VecDeque::new(),
            event_tx,
            trace,
            cancel,
            steer_inbox: Arc::new(Mutex::new(VecDeque::new())),
            interactive,
            started: Instant::now(),
            last_reply: String::new(),
            status: "running".into(),
            request_ends: Vec::new(),
            edit_boundary: None,
        })
    }

    pub fn emit(&self, data: Value) {
        if let Some(tx) = &self.event_tx {
            let _ = tx.send(data);
        }
    }

    pub fn append_user(&mut self, text: &str) {
        let items_before = self.transcript.items.len();
        let item = self
            .provider
            .user(&[json!({"type":"input_text","text":text})]);
        let item_sha =
            crate::fs_util::sha256_hex(serde_json::to_string(&item).unwrap_or_default().as_bytes());
        self.transcript.items.push(item);
        let _ = crate::session::append_message(
            &self.root,
            json!({"kind":"user","text":text,"items":items_before,"item_sha":item_sha}),
        );
        self.mark_user_accepted();
    }

    pub fn append_user_parts(&mut self, parts: Vec<Value>, images: Vec<Value>) {
        let items_before = self.transcript.items.len();
        let text = parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("input_text"))
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<String>();
        let item = self.provider.user(&parts);
        let item_sha =
            crate::fs_util::sha256_hex(serde_json::to_string(&item).unwrap_or_default().as_bytes());
        self.transcript.items.push(item);
        let _ = crate::session::append_message(
            &self.root,
            json!({"kind":"user","text":text,"images":images,"items":items_before,"item_sha":item_sha}),
        );
        self.mark_user_accepted();
    }

    fn mark_user_accepted(&self) {
        // An accepted user message is a rollback boundary even before the next provider turn completes.
        let value = Transcript::serialize(&self.transcript.items);
        if let Ok(raw) = serde_json::to_vec_pretty(&value) {
            let _ = fs_util::atomic_write_bytes(
                &self.root.join(".state/transcript.last_good.json"),
                &raw,
                None,
            );
        }
    }

    pub fn queue_note(&mut self, text: impl Into<String>) {
        self.notes.push_back(text.into());
    }

    fn flush_notes(&mut self) {
        while let Some(note) = self.notes.pop_front() {
            let model = self
                .config
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            self.provider.add_note_for_model(
                &mut self.transcript.items,
                &note,
                &model,
                self.config
                    .get("api_base")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            );
        }
    }

    fn workdir(&self) -> PathBuf {
        PathBuf::from(
            self.config
                .get("workdir")
                .and_then(Value::as_str)
                .unwrap_or("."),
        )
    }

    #[doc(hidden)]
    pub fn validate_call_for_test(&self, call: &Value) -> Result<(String, u64, String), String> {
        self.validate_call(call)
    }

    fn validate_call(&self, call: &Value) -> Result<(String, u64, String), String> {
        let raw = call
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("{}");
        let parsed: Value = serde_json::from_str(raw)
            .map_err(|e| format!("arguments must be a JSON object ({e})"))?;
        let obj = parsed
            .as_object()
            .ok_or_else(|| "arguments must be a JSON object".to_string())?;
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .ok_or_else(|| "the bash tool requires a `command` string".to_string())?
            .to_string();
        let default_timeout = self
            .config
            .get("bash_timeout_s")
            .and_then(Value::as_u64)
            .unwrap_or(bash::DEFAULT_TIMEOUT_S);
        let timeout = match obj.get("timeout_s") {
            None | Some(Value::Null) => default_timeout,
            Some(v) if v.is_boolean() => {
                return Err("timeout_s must be an integer number of seconds, 1 to 86400".into());
            }
            Some(v) => v.as_u64().ok_or_else(|| {
                "timeout_s must be an integer number of seconds, 1 to 86400".to_string()
            })?,
        };
        if !(1..=MAX_TIMEOUT_S).contains(&timeout) {
            return Err(format!(
                "timeout_s must be between 1 and 86400 seconds, got {timeout}"
            ));
        }
        let description = obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok((command, timeout, description))
    }

    async fn credential(&mut self) -> Result<(Option<String>, String)> {
        let mode = self
            .config
            .get("auth")
            .and_then(Value::as_str)
            .unwrap_or("auto");
        if mode == "none" {
            return Ok((None, "none".into()));
        }
        let envname = self
            .config
            .get("api_key_env")
            .and_then(Value::as_str)
            .unwrap_or(self.provider.api_key_env());
        // A ChatGPT OAuth bearer token is only ever sent to OpenAI itself; a custom
        // api_base under auth "auto" must fall through to the API key instead.
        let api_base = self
            .config
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or("https://api.openai.com/v1")
            .trim_end_matches('/');
        if matches!(mode, "auto" | "chatgpt")
            && self.provider.name() == providers::RESPONSES
            && api_base == "https://api.openai.com/v1"
            && let Some(t) = auth::Store::default()
                .access_token_result(false)
                .await
                .ok()
                .or_else(|| auth::Store::default().access_token())
        {
            return Ok((Some(t), "chatgpt".into()));
        }
        if matches!(mode, "auto" | "api_key") || self.provider.name() != providers::RESPONSES {
            return Ok((auth::api_key(envname), "api_key".into()));
        }
        Ok((None, "none".into()))
    }

    fn retryable(err: &ProviderError) -> bool {
        if matches!(err, ProviderError::Cancelled) {
            return false;
        }
        if let Some(s) = err.status() {
            return matches!(s, 408 | 409 | 429 | 500 | 502 | 503 | 504 | 529);
        }
        matches!(
            err,
            ProviderError::StreamFailure { .. }
                | ProviderError::StreamInterrupted(_)
                | ProviderError::Network(_)
        )
    }

    async fn sleep_retry(&self, delay: Duration) -> bool {
        tokio::select! {
            _=self.cancel.cancelled()=>false,
            _=tokio::time::sleep(delay)=>true,
        }
    }

    fn cache_points(&self) -> Vec<usize> {
        // Anthropic prompt caching is explicit; for the other providers this list remains empty.
        if self.provider.name() == providers::ANTHROPIC {
            vec![0, self.transcript.items.len().saturating_sub(1)]
        } else {
            Vec::new()
        }
    }

    async fn maybe_compact(&mut self) -> Result<()> {
        let resolved = compaction::settings(&self.config);
        if resolved.get("enabled").and_then(Value::as_bool) != Some(true) {
            return Ok(());
        }
        let Some(limit) = compaction::threshold(&self.config, &resolved) else {
            return Ok(());
        };
        let estimate = compaction::estimate(&json!(self.transcript.items));
        if estimate < limit {
            return Ok(());
        }
        let keep = resolved
            .get("keep_recent_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(20_000);
        let split = compaction::choose_split(&self.transcript.items, keep);
        if split == 0 || split >= self.transcript.items.len() {
            return Ok(());
        }
        let prefix_items = self.transcript.items[..split].to_vec();
        let prompt_text = compaction::prompt(&prefix_items, "", false);
        let user = self
            .provider
            .user(&[json!({"type":"input_text","text":prompt_text})]);
        let mut cfg = self.config.clone();
        cfg["stream"] = json!(false);
        cfg["compaction"] = json!({"enabled":false});
        let (token, credential_kind) = self.credential().await?;
        let req = ProviderRequest {
            cfg,
            items: vec![user],
            prompt: compaction::SYSTEM.to_string(),
            tools: vec![],
            session_id: format!(
                "{}-compact",
                self.root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("session")
            ),
            token,
            credential_kind,
            cancel: self.cancel.clone(),
            stream_tx: None,
            request_tx: None,
            request_ends: vec![],
            steer_inbox: None,
            steerable_interface: false,
        };
        match self.provider.send(req).await {
            Ok(resp) => {
                let (_, _, summary) = self.provider.digest(&resp, false);
                if summary.trim().is_empty() {
                    return Ok(());
                }
                let suffix = self.transcript.items[split..].to_vec();
                self.transcript.items = suffix;
                let wrapped = format!(
                    "{}{}{}",
                    compaction::PREFIX,
                    summary.trim(),
                    compaction::SUFFIX
                );
                let model = self
                    .config
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                self.provider.add_note_for_model(
                    &mut self.transcript.items,
                    &wrapped,
                    &model,
                    self.config
                        .get("api_base")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                );
                // Move the summary before the retained suffix rather than after it.
                let note = self.transcript.items.pop().unwrap();
                self.transcript.items.insert(0, note);
                self.emit(json!({"type":"compaction","before_tokens":estimate,"kept_items":self.transcript.items.len()}));
                let _ = self.transcript.save(true);
            }
            Err(e) => {
                self.queue_note(format!(
                    "[harness] compaction failed and the full context was retained: {e}"
                ));
            }
        }
        Ok(())
    }

    async fn send_once(
        &mut self,
    ) -> std::result::Result<(Value, Vec<Value>), (ProviderError, Vec<Value>)> {
        let (token, credential_kind) = self
            .credential()
            .await
            .map_err(|e| (ProviderError::Other(e.to_string()), Vec::new()))?;
        let (stream_tx, mut stream_rx) = unbounded_channel::<(String, Value)>();
        let (request_tx, mut request_rx) = unbounded_channel();
        let stream_flag = self
            .config
            .get("stream")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let req = ProviderRequest {
            cfg: self.config.clone(),
            items: self.transcript.items.clone(),
            prompt: self.prompt.clone(),
            tools: vec![bash_tool_spec(self.provider.name() == providers::CHAT)],
            session_id: self
                .root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session")
                .to_string(),
            token,
            credential_kind,
            cancel: self.cancel.clone(),
            stream_tx: if stream_flag { Some(stream_tx) } else { None },
            request_tx: Some(request_tx),
            request_ends: self.request_ends.clone(),
            steer_inbox: Some(self.steer_inbox.clone()),
            steerable_interface: self.interactive,
        };
        let fut = self.provider.send(req);
        tokio::pin!(fut);
        let mut early_usage = Vec::new();
        let result = loop {
            tokio::select! {
                r=&mut fut=>break r,
                Some((kind,data))=stream_rx.recv()=>{
                    if kind=="response.output_text.delta" { self.emit(json!({"type":"text","delta":data.get("delta").and_then(Value::as_str).unwrap_or("")})); }
                    else if kind=="response.reasoning.delta" || kind=="response.reasoning_summary_text.delta" { self.emit(json!({"type":"reasoning","delta":data.get("delta").and_then(Value::as_str).unwrap_or("")})); }
                    else if kind=="_usage" { early_usage.push(data); }
                },
                _=self.cancel.cancelled()=>break Err(ProviderError::Cancelled),
            }
        };
        drop(stream_rx);
        while let Ok((body, key, cache)) = request_rx.try_recv() {
            let points = cache.or_else(|| Some(self.cache_points()));
            if let Some(t) = &mut self.trace {
                let _ = t.record_request(&body, &key, self.turn, points);
            }
        }
        match result {
            Ok(response) => Ok((response, early_usage)),
            Err(error) => Err((error, early_usage)),
        }
    }

    fn rollback_after_reject(&mut self, status: u16, body: &str) -> bool {
        // Only an unvalidated edit can be rolled back; a permanent rejection of an
        // accepted transcript is a real error, not a recovery case.
        if !self.transcript.edited_pending {
            return false;
        }
        let Some(good) = self.transcript.last_good_items() else {
            return false;
        };
        // The tail is this turn's work appended after the edit boundary: the newest user
        // input, model tool calls and completed tool results. Leading tail items already
        // sitting at the end of last_good (e.g. the accepted user message) are not repeated.
        let boundary = self
            .edit_boundary
            .unwrap_or(self.transcript.saved_len)
            .min(self.transcript.items.len());
        let tail = self.transcript.items[boundary..].to_vec();
        let mut skip = 0usize;
        while skip < tail.len()
            && skip < good.len()
            && tail[..=skip] == good[good.len() - skip - 1..]
        {
            skip += 1;
        }
        let kept = tail[skip..].to_vec();
        self.transcript.items = good;
        self.transcript.items.extend(kept);
        self.transcript.edited_pending = false;
        self.edit_boundary = None;
        let _ = self.transcript.save(false);
        self.queue_note(format!("[harness] The API rejected the edited context with HTTP {status}: {}. The last valid context was restored; the newest user input and completed tool results were preserved.", body.chars().take(500).collect::<String>()));
        true
    }

    async fn send_with_recovery(&mut self) -> Result<Value> {
        let started = Instant::now();
        let budget = self
            .config
            .get("retry_budget_s")
            .and_then(Value::as_u64)
            .map(Duration::from_secs);
        let max_retries = self
            .config
            .get("request_max_retries")
            .and_then(Value::as_u64)
            .unwrap_or(4)
            .max(1);
        let mut attempt = 0u64;
        loop {
            attempt += 1;
            self.model_calls += 1;
            self.emit(json!({"type":"model_call","turn":self.turn}));
            match self.send_once().await {
                Ok((resp, early_usage)) => {
                    for usage in early_usage {
                        self.account_usage(&usage);
                    }
                    self.transcript.edited_pending = false; // the API accepted what we sent
                    return Ok(resp);
                }
                Err((err, early_usage)) => {
                    for usage in early_usage {
                        self.account_usage(&usage);
                    }
                    if matches!(err, ProviderError::Cancelled) || self.cancel.is_cancelled() {
                        self.status = "cancelled".into();
                        anyhow::bail!("cancelled")
                    }
                    if let Some(status) = err.status().filter(|s| matches!(*s, 400 | 422)) {
                        let body = err.body();
                        let mut recovered = false;
                        if (body.contains("encrypted reasoning")
                            || body.contains("reasoning item")
                            || body.contains("encrypted_content"))
                            && self.provider.strip_reasoning(&mut self.transcript.items) > 0
                        {
                            self.queue_note("[harness] Encrypted reasoning items were removed because the API rejected them.");
                            recovered = true;
                        }
                        if !recovered
                            && (body.contains("image") || body.contains("invalid_image"))
                            && self.provider.strip_images(&mut self.transcript.items) > 0
                        {
                            self.queue_note("[harness] Attached images were removed because the API rejected them as invalid image data.");
                            recovered = true;
                        }
                        if !recovered && self.rollback_after_reject(status, body) {
                            recovered = true;
                        }
                        if !recovered || attempt >= max_retries {
                            self.status = "error".into();
                            anyhow::bail!("HTTP {status}: {}", err.body());
                        }
                        // Recovery feedback must become part of the immediate retry request; merely queueing it
                        // would leave it invisible until the next outer turn.
                        self.flush_notes();
                        continue;
                    }
                    if let ProviderError::StreamFailure { code, body, .. } = &err
                        && (code.as_deref() == Some("content_filter")
                            || body.contains("content_filter"))
                    {
                        if attempt >= max_retries {
                            self.status = "error".into();
                            anyhow::bail!("content_filter retries exhausted");
                        }
                        self.queue_note("[harness] The provider's safety classifier refused the previous response. Continue without repeating the refused content.");
                        self.flush_notes();
                        continue;
                    }
                    if !Self::retryable(&err) || attempt >= max_retries {
                        self.status = "error".into();
                        anyhow::bail!(err.to_string());
                    }
                    if let Some(b) = budget
                        && started.elapsed() >= b
                    {
                        self.status = "error".into();
                        anyhow::bail!("retry budget exhausted: {err}");
                    }
                    let backoff = err.retry_after().unwrap_or_else(|| {
                        (0.5f64 * 2f64.powi((attempt - 1).min(6) as i32)).min(60.0)
                    });
                    let jitter = rand::random::<f64>() * 0.25;
                    self.emit(json!({"type":"retry","attempt":attempt,"delay_s":backoff+jitter,"error":err.to_string()}));
                    if !self
                        .sleep_retry(Duration::from_secs_f64(backoff + jitter))
                        .await
                    {
                        self.status = "cancelled".into();
                        anyhow::bail!("cancelled")
                    }
                }
            }
        }
    }

    fn append_status_note(&mut self) {
        if self.config.get("status_line").and_then(Value::as_bool) == Some(false) {
            return;
        }
        let context = compaction::estimate(&json!(self.transcript.items));
        let window = self.config.get("context_window").and_then(Value::as_u64);
        let win = window.map(|w| format!(" / {w}")).unwrap_or_default();
        let elapsed = self.started.elapsed().as_secs() / 60;
        let mut parts = vec![
            format!("turn {}", self.turn),
            format!("context {context}{win} tokens"),
            format!(
                "total in {} (cached {}) out {}",
                self.usage.input, self.usage.cached, self.usage.output
            ),
        ];
        if self.cost_usd > 0.0 {
            parts.push(format!("${:.4}", self.cost_usd));
        }
        parts.push(format!("{elapsed} min elapsed"));
        self.provider.add_note(
            &mut self.transcript.items,
            &format!("[harness] {}", parts.join(" | ")),
        );
    }

    fn prepare_call(
        &mut self,
        call: &Value,
        hooks: &HookRunner,
    ) -> std::result::Result<PreparedCall, Value> {
        self.tool_calls += 1;
        let name = call.get("name").and_then(Value::as_str).unwrap_or("bash");
        let call_id = call
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name != "bash" {
            return Err(self.provider.tool_result(
                &call_id,
                &format!("[harness] unknown tool `{name}`: only `bash` is available"),
            ));
        }
        let (command, timeout, description) = match self.validate_call(call) {
            Ok(v) => v,
            Err(e) => {
                let out = format!("[harness] invalid bash arguments: {e}");
                return Err(self.provider.tool_result(&call_id, &out));
            }
        };
        self.emit(json!({"type":"tool_start","name":"bash","args":{"command":command,"timeout_s":timeout,"description":description},"output_path":self.root.join("log").join("outputs").join(format!("t{:03}_c{}.txt", self.turn, self.tool_calls))}));
        let payload = json!({"command":command,"timeout_s":timeout,"description":description});
        let pre = hooks.run("pre_bash", payload.clone(), Some(&self.cancel));
        if pre.blocked {
            let result = format!(
                "[harness] bash blocked by pre_bash hook: {}",
                pre.reason.unwrap_or_default()
            );
            self.emit(json!({"type":"tool_end","name":"bash","result":result}));
            return Err(self.provider.tool_result(&call_id, &result));
        }
        let outpath = self
            .root
            .join("log")
            .join("outputs")
            .join(format!("t{:03}_c{}.txt", self.turn, self.tool_calls));
        let mut env = std::env::vars().collect::<std::collections::HashMap<_, _>>();
        env.insert(
            "FREEHAND_HOME".into(),
            fs_util::freehand_home().to_string_lossy().into_owned(),
        );
        env.insert(
            "FREEHAND_SESSION".into(),
            self.root.to_string_lossy().into_owned(),
        );
        let env = bash::filter_env(&env, self.config.get("shell_environment_policy"));
        Ok(PreparedCall {
            call_id,
            command,
            timeout,
            workdir: self.workdir(),
            outpath,
            env,
        })
    }

    fn finish_call(
        &mut self,
        prepared: &PreparedCall,
        outcome: Result<bash::BashOutcome>,
        hooks: &HookRunner,
    ) -> Value {
        let text = match outcome {
            Ok(o) => {
                let body = if o.capped {
                    format!(
                        "{}[output exceeded the {} MB capture cap; process killed]",
                        o.output,
                        crate::bash::MAX_CAPTURE_BYTES / (1024 * 1024)
                    )
                } else if o.killed {
                    format!("{}[killed after {}s]", o.output, prepared.timeout)
                } else {
                    format!("{}[exit {}, {:.1}s]", o.output, o.exit_code, o.duration_s)
                };
                let maxchars = self
                    .config
                    .get("tool_output_max_chars")
                    .and_then(Value::as_u64)
                    .unwrap_or(40000) as usize;
                bash::truncate_middle(&body, maxchars, Some(&o.full_output_path))
            }
            Err(e) => format!("[harness] bash execution failed: {e}"),
        };
        hooks.run(
            "post_bash",
            json!({"command":prepared.command,"output":text}),
            Some(&self.cancel),
        );
        self.emit(
            json!({"type":"tool_end","name":"bash","result":text,"output_path":prepared.outpath}),
        );
        self.provider.tool_result(&prepared.call_id, &text)
    }

    async fn execute_calls_parallel(&mut self, calls: &[Value], hooks: &HookRunner) -> Result<()> {
        let mut results: Vec<Value> = Vec::new();
        let mut prepared = Vec::new();
        for call in calls.iter() {
            match self.prepare_call(call, hooks) {
                Err(result) => {
                    results.push(result.clone());
                    self.transcript.items.push(result);
                    let _ = self.transcript.save(true);
                }
                Ok(p) => prepared.push(p),
            }
        }
        let mut futures = futures_util::stream::FuturesUnordered::new();
        for p in prepared {
            let cancel = self.cancel.clone();
            futures.push(async move {
                let outcome = bash::execute_async(
                    p.command.clone(),
                    p.timeout,
                    p.workdir.clone(),
                    p.outpath.clone(),
                    p.env.clone(),
                    cancel,
                )
                .await;
                (p, outcome)
            });
        }
        while let Some((p, outcome)) = futures.next().await {
            let result_item = self.finish_call(&p, outcome, hooks);
            results.push(result_item.clone());
            self.transcript.items.push(result_item);
            if let Some(edit) = self.transcript.load_if_edited()? {
                if let Some(error) = &edit.error {
                    self.queue_note(format!("[harness] transcript.json was edited into invalid JSON and the last valid in-memory context was restored: {error}"));
                } else {
                    self.edit_boundary = Some(edit.after);
                }
                self.emit(json!({"type":"context_edit","before":edit.before,"after":edit.after,"tail":edit.tail,"bytes_before":edit.bytes_before,"bytes_after":edit.bytes_after,"error":edit.error}));
            }
            // Checkpoint after each completed tool call, not only after the whole parallel batch.
            // Completed results are valid framework items, so they may become the rollback
            // baseline whenever no unvalidated edit is pending.
            let _ = self.transcript.save(true);
            self.flush_notes();
        }
        if self.provider.name() == providers::ANTHROPIC && results.len() > 1 {
            // Anthropic requires parallel tool results grouped into one user message. Move the
            // result items themselves rather than slicing by a pre-edit index, so mid-turn
            // transcript edits that shrink or grow the context can never panic or corrupt it.
            let mut blocks = Vec::new();
            let mut other = Vec::new();
            for r in &results {
                if let Some(pos) = self.transcript.items.iter().rposition(|x| x == r) {
                    self.transcript.items.remove(pos);
                }
                if r.get("role").and_then(Value::as_str) == Some("user")
                    && let Some(arr) = r.get("content").and_then(Value::as_array)
                    && arr
                        .iter()
                        .all(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
                {
                    blocks.extend(arr.iter().cloned());
                } else {
                    other.push(r.clone());
                }
            }
            if !blocks.is_empty() {
                self.transcript
                    .items
                    .push(json!({"role":"user","content":blocks}));
            }
            self.transcript.items.extend(other);
        }
        Ok(())
    }

    pub async fn run(&mut self, max_turns: Option<usize>) -> Result<String> {
        let start_commit = (|| {
            let workdir = self.workdir();
            let snaps = crate::snapshots::Snapshots::new(&self.root, &workdir).ok()?;
            snaps
                .snapshot(&format!("before turn {}", self.turn + 1))
                .ok()
                .flatten()
        })();
        if let Some(commit) = start_commit {
            let _ = crate::session::update_last_message(&self.root, "commit", json!(commit));
            if let Some(message_id) = crate::session::last_message_id(&self.root) {
                let _ = crate::snapshots::set_last_message_id(&self.root, &message_id);
            }
        }
        let hooks = HookRunner::from_config(&self.config, self.workdir());
        hooks.run(
            "on_session_start",
            json!({"session":self.root}),
            Some(&self.cancel),
        );
        let limit = max_turns
            .or_else(|| {
                self.config
                    .get("max_turns")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
            })
            .unwrap_or(1000);
        let mut empty_streak = 0usize;
        let result:Result<String>=async{
            while self.turn<limit {
                if self.cancel.is_cancelled(){self.status="cancelled".into();anyhow::bail!("cancelled")}
                if let Some(cap)=self.config.get("max_cost_usd").and_then(Value::as_f64)
                    && cap>0.0 && self.cost_usd>=cap {
                    self.status="stopped_max_cost".into();
                    anyhow::bail!("max_cost_usd={cap} reached")
                }
                if let Some(edit)=self.transcript.load_if_edited()? {
                    if let Some(error)=&edit.error {
                        self.queue_note(format!("[harness] transcript.json was edited into invalid JSON and the last valid in-memory context was restored: {error}"));
                    } else {
                        self.edit_boundary=Some(edit.after);
                    }
                    self.emit(json!({"type":"context_edit","before":edit.before,"after":edit.after,"tail":edit.tail,"bytes_before":edit.bytes_before,"bytes_after":edit.bytes_after,"error":edit.error}));
                }
                self.flush_notes();
                // Deliver interactive steering only between model calls. Mid-turn WebSocket steering is handled by the provider.
                self.turn+=1;
                self.maybe_compact().await?;
                let tail_start=self.transcript.items.len();
                let resp=self.send_with_recovery().await?;
                self.request_ends.push(tail_start);
                if self.request_ends.len()>3 { self.request_ends.remove(0); }
                if let Some(chain)=resp.get("_chain_usage").and_then(Value::as_array){for u in chain {self.account_usage(u);}}
                let usage=resp.get("usage").cloned().unwrap_or_else(||json!({}));
                self.account_usage(&usage);
                let keep=self.config.get("keep_reasoning_items").and_then(Value::as_bool).unwrap_or(true);
                let (mut output,calls,text)=self.provider.digest(&resp,keep);
                if let Some(steered)=resp.get("_steered").and_then(Value::as_array){
                    for s in steered {
                        output.retain(|i|!(i.get("role").and_then(Value::as_str)==Some("user")&&providers::plain(i.get("content").unwrap_or(&Value::Null))==s.as_str().unwrap_or("")));
                    }
                }
                self.transcript.items.extend(output);
                if let Some(err)=resp.get("error") {
                    self.queue_note(format!("[harness] model response error: {err}"));
                }
                if resp.get("status").and_then(Value::as_str)==Some("incomplete") {
                    self.queue_note("[harness] The previous response was incomplete (the model hit an output limit); continue from where it stopped.");
                }
                if calls.is_empty() {
                    if text.trim().is_empty() {
                        empty_streak+=1;
                        if empty_streak<3 {
                            self.queue_note("[harness] The previous reply was empty. Continue the task; use bash if needed, or provide the final answer.");
                            self.turn-=1; // internal recovery does not burn a logical turn
                            continue;
                        }
                    }
                    empty_streak=0;
                    self.last_reply=text.clone();
                    let _ = crate::session::append_message(
                        &self.root,
                        json!({"kind":"assistant","text":text,"turn":self.turn}),
                    );
                    self.append_status_note();
                    self.transcript.save(true)?;
                    hooks.run("post_turn",json!({"turn":self.turn,"reply":text}),Some(&self.cancel));
                    self.status="completed".into();
                    return Ok(text);
                }
                empty_streak=0;
                self.execute_calls_parallel(&calls,&hooks).await?;
                self.drain_steer_inbox();
                self.append_status_note();
                self.transcript.save(true)?;
                hooks.run("post_turn",json!({"turn":self.turn,"tool_calls":calls.len()}),Some(&self.cancel));
                if tail_start>self.transcript.items.len(){self.turn=self.turn.saturating_sub(0);}
                self.flush_notes();
            }
            self.status="max_turns".into();
            anyhow::bail!("max turns reached")
        }.await;
        if result.is_err() {
            // Close any open calls so the next run starts with a pair-valid transcript.
            let open = self.provider.open_calls(&self.transcript.items);
            if !open.is_empty() {
                let note = "[harness] tool call interrupted before completion";
                let added = self.provider.pair_calls(&mut self.transcript.items, note);
                if added > 0 {
                    self.queue_note(note);
                }
            }
            let _ = self.transcript.save(false);
        }
        result
    }

    /// Mid-turn steering for providers without in-flight steering (everything except the
    /// responses WebSocket): deliver queued person messages as user input between model calls.
    fn drain_steer_inbox(&mut self) {
        if !self.interactive {
            return;
        }
        let mut drained = Vec::new();
        if let Ok(mut q) = self.steer_inbox.lock() {
            while let Some((text, images)) = q.pop_front() {
                drained.push((text, images));
            }
        }
        for (text, images) in drained {
            let mut parts: Vec<Value> = vec![json!({"type":"input_text","text":text})];
            parts.extend(images);
            let msg = self.provider.user(&parts);
            self.transcript.items.push(msg);
            self.emit(json!({"type":"steer_delivered","turn":self.turn}));
        }
    }

    fn account_usage(&mut self, usage: &Value) {
        let u = canonical_usage(usage);
        self.usage.input += u.input;
        self.last_context_tokens = u.input + u.cached + u.cache_write;
        self.usage.cached += u.cached;
        self.usage.cache_write += u.cache_write;
        self.usage.output += u.output;
        self.usage.reasoning += u.reasoning;
        let model = self
            .config
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(pricing) = meter::pricing_for(model, self.config.get("pricing_per_token")) {
            self.cost_usd += meter::cost_for(&pricing, u.input, u.cached, u.cache_write, u.output);
        }
    }

    pub fn usage_json(&self) -> Value {
        json!({"model_calls":self.model_calls,"tool_calls":self.tool_calls,"input_tokens":self.usage.input,"cached_tokens":self.usage.cached,"cache_write_tokens":self.usage.cache_write,"output_tokens":self.usage.output,"cost_usd":self.cost_usd,"last_context_tokens":self.last_context_tokens})
    }
}
