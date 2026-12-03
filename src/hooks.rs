use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct HookRunner {
    pub workdir: PathBuf,
    pub config: Value,
}

#[derive(Debug, Clone)]
pub struct HookResult {
    pub blocked: bool,
    pub reason: Option<String>,
    pub outputs: Vec<String>,
}

impl HookRunner {
    pub fn from_config(config: &Value, workdir: PathBuf) -> Self {
        let root = crate::fs_util::freehand_home().join("config.json");
        let global = crate::fs_util::read_json(&root)
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let hooks = global
            .get("hooks")
            .cloned()
            .or_else(|| config.get("hooks").cloned())
            .unwrap_or_else(|| json!({}));
        Self {
            workdir,
            config: json!({"hooks":hooks}),
        }
    }

    fn entries(&self, event: &str) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        if let Some(arr) = self
            .config
            .get("hooks")
            .and_then(|h| h.get(event))
            .and_then(Value::as_array)
        {
            for e in arr {
                if let Some(s) = e.as_str() {
                    out.push((s.to_string(), 15));
                } else if let Some(cmd) = e.get("command").and_then(Value::as_str) {
                    let t = e
                        .get("timeout_s")
                        .and_then(Value::as_u64)
                        .unwrap_or(15)
                        .clamp(1, 120);
                    out.push((cmd.to_string(), t));
                }
            }
        }
        out
    }

    pub fn run(
        &self,
        event: &str,
        payload: Value,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> HookResult {
        let entries = self.entries(event);
        if entries.is_empty() {
            return HookResult {
                blocked: false,
                reason: None,
                outputs: Vec::new(),
            };
        }
        let input =
            serde_json::to_string(&json!({"event":event,"data":payload,"workdir":self.workdir}))
                .unwrap_or_else(|_| "{}".into());
        let mut outputs = Vec::new();
        for (cmdline, timeout) in entries {
            let expanded = if cmdline.starts_with("~/") {
                dirs::home_dir()
                    .map(|h| cmdline.replacen('~', &h.to_string_lossy(), 1))
                    .unwrap_or(cmdline.clone())
            } else {
                cmdline.clone()
            };
            let shell = crate::bash::modern_bash();
            let mut command = Command::new(shell);
            let stdout_file = match tempfile::NamedTempFile::new() {
                Ok(f) => f,
                Err(e) => {
                    outputs.push(format!("hook output capture failed: {e}"));
                    continue;
                }
            };
            let stderr_file = match tempfile::NamedTempFile::new() {
                Ok(f) => f,
                Err(e) => {
                    outputs.push(format!("hook output capture failed: {e}"));
                    continue;
                }
            };
            let stdout_copy = match stdout_file.reopen() {
                Ok(f) => f,
                Err(e) => {
                    outputs.push(format!("hook output capture failed: {e}"));
                    continue;
                }
            };
            let stderr_copy = match stderr_file.reopen() {
                Ok(f) => f,
                Err(e) => {
                    outputs.push(format!("hook output capture failed: {e}"));
                    continue;
                }
            };
            command
                .args([
                    "-lc",
                    &crate::bash::login_command_preserving_path(&expanded),
                ])
                .current_dir(&self.workdir)
                .stdin(Stdio::piped())
                .stdout(Stdio::from(stdout_copy))
                .stderr(Stdio::from(stderr_copy))
                .env_clear()
                .envs(std::env::vars().collect::<HashMap<_, _>>());
            unsafe {
                use std::os::unix::process::CommandExt;
                command.pre_exec(|| {
                    if libc::setsid() == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = match command.spawn() {
                Ok(c) => c,
                Err(e) => {
                    outputs.push(format!("hook failed to start: {e}"));
                    continue;
                }
            };
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(input.as_bytes());
            }
            let start = Instant::now();
            let timeoutd = Duration::from_secs(timeout);
            let mut killed = false;
            let status = loop {
                if let Ok(Some(s)) = child.try_wait() {
                    break Some(s);
                }
                if cancel.is_some_and(|c| c.is_cancelled()) || start.elapsed() >= timeoutd {
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGTERM);
                    }
                    std::thread::sleep(Duration::from_millis(300));
                    if child.try_wait().ok().flatten().is_none() {
                        unsafe {
                            libc::kill(-(child.id() as i32), libc::SIGKILL);
                        }
                        killed = true;
                    }
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(20));
            };
            let mut out = String::new();
            let mut err = String::new();
            if let Ok(f) = stdout_file.reopen() {
                use std::io::Read;
                let mut buf = Vec::new();
                let _ = f.take(256 * 1024).read_to_end(&mut buf);
                out = String::from_utf8_lossy(&buf).into_owned();
            }
            if let Ok(f) = stderr_file.reopen() {
                use std::io::Read;
                let mut buf = Vec::new();
                let _ = f.take(256 * 1024).read_to_end(&mut buf);
                err = String::from_utf8_lossy(&buf).into_owned();
            }
            let text = [out.trim(), err.trim()]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if !text.is_empty() {
                outputs.push(text.clone());
            }
            if event == "pre_bash" && (killed || status.is_none_or(|s| !s.success())) {
                return HookResult {
                    blocked: true,
                    reason: Some(if text.is_empty() {
                        "blocked by pre_bash hook".into()
                    } else {
                        text
                    }),
                    outputs,
                };
            }
        }
        HookResult {
            blocked: false,
            reason: None,
            outputs,
        }
    }
}
