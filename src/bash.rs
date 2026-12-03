use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const DEFAULT_TIMEOUT_S: u64 = 120;
pub const MAX_TIMEOUT_S: u64 = 86400;
pub const MAX_CAPTURE_BYTES: usize = 64 * 1024 * 1024;
pub const LIVE_TAIL_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct BashOutcome {
    pub exit_code: i32,
    pub killed: bool,
    pub capped: bool,
    pub duration_s: f64,
    pub output: String,
    pub full_output_path: PathBuf,
    pub bytes_written: u64,
    pub bytes_omitted: u64,
}

pub fn modern_bash() -> String {
    for path in ["/opt/homebrew/bin/bash", "/usr/local/bin/bash", "/bin/bash"] {
        if Path::new(path).is_file() {
            return path.to_string();
        }
    }
    which::bash().unwrap_or_else(|| "/bin/sh".to_string())
}

mod which {
    use std::path::Path;
    pub fn bash() -> Option<String> {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|d| d.join("bash"))
                .find(|p| Path::new(p).is_file())
                .map(|p| p.to_string_lossy().into_owned())
        })
    }
}

pub fn shell_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".into();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn login_command_preserving_path(command: &str) -> String {
    let path = std::env::var("PATH").unwrap_or_default();
    login_command_with_path(command, &path)
}

pub fn login_command_with_path(command: &str, path: &str) -> String {
    // Use the filtered environment's PATH, not the parent process's, so
    // shell_environment_policy restrictions are honored inside the login shell.
    // Login shells on macOS evaluate path_helper before running the command. Restore the inherited PATH after
    // those startup files so Homebrew, rustup, uv, nvm and active virtual environments keep their precedence.
    format!("export PATH={}; \n{}", shell_quote(path), command)
}

pub fn filter_env(
    env: &HashMap<String, String>,
    policy: Option<&Value>,
) -> HashMap<String, String> {
    let Some(policy) = policy.filter(|v| v.is_object()) else {
        return env.clone();
    };
    let inherit = policy
        .get("inherit")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .to_ascii_lowercase();
    const CORE: &[&str] = &[
        "HOME",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "LOGNAME",
        "PATH",
        "SHELL",
        "TERM",
        "TMPDIR",
        "USER",
        "TZ",
        "FREEHAND_HOME",
        "FREEHAND_SESSION",
    ];
    let mut out = match inherit.as_str() {
        "none" => HashMap::new(),
        "core" => env
            .iter()
            .filter(|(k, _)| CORE.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        _ => env.clone(),
    };
    let mut excludes: Vec<String> = Vec::new();
    if policy
        .get("ignore_default_excludes")
        .and_then(Value::as_bool)
        != Some(true)
    {
        excludes.extend([
            "*KEY*".to_string(),
            "*SECRET*".to_string(),
            "*TOKEN*".to_string(),
        ]);
    }
    if let Some(arr) = policy.get("exclude").and_then(Value::as_array) {
        excludes.extend(arr.iter().filter_map(Value::as_str).map(str::to_uppercase));
    }
    if !excludes.is_empty() {
        out.retain(|k, _| !excludes.iter().any(|p| glob_match_case_insensitive(k, p)));
    }
    if let Some(arr) = policy.get("include_only").and_then(Value::as_array) {
        let pats: Vec<String> = arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_uppercase)
            .collect();
        if !pats.is_empty() {
            out.retain(|k, _| pats.iter().any(|p| glob_match_case_insensitive(k, p)));
        }
    }
    if let Some(set) = policy.get("set").and_then(Value::as_object) {
        for (k, v) in set {
            if !v.is_null() {
                out.insert(
                    k.clone(),
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string()),
                );
            }
        }
    }
    out
}

fn glob_match_case_insensitive(text: &str, pattern: &str) -> bool {
    let text = text.as_bytes();
    let pat = pattern.as_bytes();
    fn inner(t: &[u8], p: &[u8]) -> bool {
        if p.is_empty() {
            return t.is_empty();
        }
        match p[0] {
            b'*' => (0..=t.len()).any(|i| inner(&t[i..], &p[1..])),
            b'?' => !t.is_empty() && inner(&t[1..], &p[1..]),
            c => !t.is_empty() && t[0].eq_ignore_ascii_case(&c) && inner(&t[1..], &p[1..]),
        }
    }
    inner(text, pat)
}

fn spawn_process_group(
    shell: &str,
    wrapped: &str,
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Result<Child> {
    let mut cmd = Command::new(shell);
    cmd.args(["-lc", wrapped])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.env_clear().envs(env);
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("spawn bash")
}

fn kill_group(pgid: i32, sig: i32) {
    unsafe {
        let rc = libc::kill(-pgid, sig);
        if rc != 0 {
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            let _ = err; // ESRCH and EPERM are intentionally ignored.
        }
    }
}

fn wait_child(
    child: &mut Child,
    timeout: Duration,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    output_path: Option<&Path>,
) -> Result<(i32, bool, bool)> {
    let start = Instant::now();
    let mut term_at: Option<Instant> = None;
    let mut kill_sent = false;
    let mut capped = false;
    loop {
        if let Some(status) = child.try_wait()? {
            if term_at.is_some() {
                // The login shell may exit promptly on SIGTERM while a child traps it. Finish the bounded cleanup
                // of the whole process group instead of leaving that grandchild behind.
                kill_group(child.id() as i32, libc::SIGKILL);
            }
            return Ok((
                status.code().unwrap_or(-1),
                term_at.is_some() || kill_sent,
                capped,
            ));
        }
        let over_cap = output_path
            .and_then(|p| fs::metadata(p).ok())
            .is_some_and(|m| m.len() as usize > MAX_CAPTURE_BYTES);
        if over_cap {
            capped = true;
        }
        if cancel.is_some_and(|c| c.is_cancelled()) || start.elapsed() >= timeout || over_cap {
            let pgid = child.id() as i32;
            if term_at.is_none() {
                kill_group(pgid, libc::SIGTERM);
                term_at = Some(Instant::now());
            } else if !kill_sent && term_at.is_some_and(|t| t.elapsed() >= Duration::from_secs(1)) {
                kill_group(pgid, libc::SIGKILL);
                kill_sent = true;
            }
            if cancel.is_some_and(|c| c.is_cancelled()) && !kill_sent {
                kill_group(pgid, libc::SIGKILL);
                kill_sent = true;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub fn execute(
    command: &str,
    timeout_s: u64,
    cwd: &Path,
    output_path: &Path,
    env: HashMap<String, String>,
    cancel: Option<tokio_util::sync::CancellationToken>,
) -> Result<BashOutcome> {
    if !(1..=MAX_TIMEOUT_S).contains(&timeout_s) {
        anyhow::bail!("timeout_s must be between 1 and 86400 seconds, got {timeout_s}");
    }
    crate::fs_util::validate_existing_dir(cwd)?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut capture = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(output_path)?;
    writeln!(capture, "$ {command}")?;
    capture.flush()?;
    drop(capture);

    let shell = modern_bash();
    let inner = match env.get("PATH") {
        Some(path) => login_command_with_path(command, path),
        None => login_command_preserving_path(command),
    };
    // Redirect inside the login shell rather than through a pipe. A detached background child therefore cannot keep
    // a pipe open forever and make the harness wait for output after the foreground shell has exited.
    let wrapped = format!(
        "exec >> {} 2>&1\n{inner}",
        shell_quote(&output_path.to_string_lossy())
    );
    let mut child = spawn_process_group(&shell, &wrapped, cwd, &env)?;
    let timeout = Duration::from_secs(timeout_s);
    let start = Instant::now();
    let cancel_ref = cancel.as_ref();
    let (code, killed, capped) = wait_child(&mut child, timeout, cancel_ref, Some(output_path))?;
    let duration = start.elapsed().as_secs_f64();
    if cancel.is_some_and(|c| c.is_cancelled()) {
        anyhow::bail!("cancelled");
    }
    let size = fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
    let raw = read_bounded_head_tail(output_path, 2_000_000)?;
    let mut text = String::from_utf8_lossy(&raw).replace('\0', "");
    let prefix = format!("$ {command}\n");
    if text.starts_with(&prefix) {
        text = text[prefix.len()..].to_string();
    }
    Ok(BashOutcome {
        exit_code: code,
        killed,
        capped,
        duration_s: duration,
        output: text,
        full_output_path: output_path.to_path_buf(),
        bytes_written: size,
        bytes_omitted: size.saturating_sub(4_000_000),
    })
}

/// Read only the final `limit` bytes of a capture file. The file may disappear while a command is being cleaned
/// up; callers receive that IO error rather than a partial synthetic result. UTF-8 is decoded lossily at the tail
/// boundary and NUL bytes are removed before display.
pub fn read_tail_bounded(path: &Path, limit: usize) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = File::open(path)?;
    let size = f.metadata()?.len();
    let start = size.saturating_sub(limit as u64);
    f.seek(SeekFrom::Start(start))?;
    let mut raw = Vec::with_capacity(limit.min(1024 * 1024));
    f.read_to_end(&mut raw)?;
    Ok(String::from_utf8_lossy(&raw).replace('\0', ""))
}

pub fn read_bounded_head_tail(path: &Path, each: usize) -> Result<Vec<u8>> {
    let mut f = File::open(path)?;
    let size = f.metadata()?.len() as usize;
    if size <= each * 2 {
        let mut out = Vec::new();
        f.read_to_end(&mut out)?;
        return Ok(out);
    }
    let mut out = vec![0u8; each];
    let n = f.read(&mut out)?;
    out.truncate(n);
    let notice = format!(
        "\n…[{} bytes omitted here; full output: {}]…\n",
        size - each * 2,
        path.display()
    );
    out.extend_from_slice(notice.as_bytes());
    use std::io::{Seek, SeekFrom};
    f.seek(SeekFrom::Start((size - each) as u64))?;
    let mut tail = vec![0u8; each];
    let n = f.read(&mut tail)?;
    tail.truncate(n);
    out.extend_from_slice(&tail);
    Ok(out)
}

pub fn truncate_middle(text: &str, limit: usize, full_path: Option<&Path>) -> String {
    if limit == 0 || text.chars().count() <= limit {
        return text.to_string();
    }
    let head_n = limit / 2;
    let tail_n = limit - head_n;
    let total = text.chars().count();
    let head: String = text.chars().take(head_n).collect();
    let tail: String = text.chars().skip(total - tail_n).collect();
    let where_ = full_path
        .map(|p| format!("; full output: {}", p.display()))
        .unwrap_or_default();
    format!(
        "{head}\n…[{} chars truncated{where_}]…\n{tail}",
        total - head_n - tail_n
    )
}

pub async fn execute_async(
    command: String,
    timeout_s: u64,
    cwd: PathBuf,
    output_path: PathBuf,
    env: HashMap<String, String>,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<BashOutcome> {
    tokio::task::spawn_blocking(move || {
        execute(&command, timeout_s, &cwd, &output_path, env, Some(cancel))
    })
    .await?
}
