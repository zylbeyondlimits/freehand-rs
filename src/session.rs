use crate::{
    config,
    fs_util::{self, FileLock},
    prompt,
};
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

pub fn sessions_root() -> PathBuf {
    fs_util::freehand_home().join("sessions")
}

pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

pub fn session_root(id: &str) -> PathBuf {
    sessions_root().join(id)
}

pub fn shell_name() -> String {
    crate::bash::modern_bash()
}

pub fn first_user_text(text: &str) -> String {
    let after = text.split("</context>").nth(1).unwrap_or(text).trim();
    if after.chars().count() <= 80 {
        return after.to_string();
    }
    let cut = 80;
    let mut s = after.chars().take(cut).collect::<String>();
    if let Some(pos) = s.rfind(char::is_whitespace) {
        s.truncate(pos)
    }
    s.push('…');
    s
}

fn project_key(cwd: &Path) -> String {
    let canonical = crate::fs_util::canonicalize(cwd);
    let git = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&canonical)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| o.stdout);
    if let Some(out) = git {
        let root = String::from_utf8_lossy(&out).trim().to_string();
        if !root.is_empty() {
            return root;
        }
    }
    canonical.to_string_lossy().into_owned()
}

pub fn set_trust(cwd: &Path, trusted: bool) -> Result<()> {
    let _lock = crate::config::settings_lock()?;
    let mut settings = crate::config::read_settings()?;
    if settings.get("projects").is_none() {
        settings["projects"] = json!({});
    }
    let key = project_key(cwd);
    settings["projects"][&key] = json!(if trusted { "trusted" } else { "untrusted" });
    crate::config::write_settings(&settings)
}

/// The person's recorded trust decision for this project (`projects` in settings):
/// true/false once decided, None while undecided. Undecided folders are not given
/// project-file trust implicitly.
pub fn trust(cwd: &Path) -> Option<bool> {
    let projects = crate::config::load_settings();
    let key = project_key(cwd);
    match projects
        .get("projects")
        .and_then(|p| p.get(&key))
        .and_then(Value::as_str)
    {
        Some("trusted") => Some(true),
        Some("untrusted") => Some(false),
        _ => None,
    }
}

/// Interactive or resume-time model switch: re-route through the gateway for the new model,
/// convert transcript.json when the provider protocol changes, and preserve an explicitly
/// chosen reasoning effort unless the new protocol cannot express it. Returns a short
/// human-readable summary of what changed.
pub fn apply_model_switch(root: &Path, new_model: &str) -> Result<String> {
    let path = root.join("config.json");
    let mut raw = fs_util::read_json(&path)?.unwrap_or_else(|| json!({}));
    if !raw.is_object() {
        raw = json!({});
    }
    let merged = load_config(root).unwrap_or_else(|_| json!({}));
    let old_provider = merged
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(crate::config::RESPONSES)
        .to_string();
    let old_model = merged
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    // An effort counts as explicitly chosen when it differs from the old model's default.
    let old_default_effort = crate::config::model_changes(&merged, &old_model)
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let current_effort = merged
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let explicit_effort = if !current_effort.is_empty() && current_effort != old_default_effort {
        Some(current_effort)
    } else {
        None
    };

    raw["model"] = json!(new_model);
    if let Some(obj) = crate::config::model_changes(&merged, new_model).as_object() {
        for (k, v) in obj {
            if !v.is_null() {
                raw[k.clone()] = v.clone();
            }
        }
    }
    // low/medium/high mean the same thing on every protocol; provider-specific levels
    // (none/off/minimal/xhigh) do not transfer and fall back to the new model's default.
    if let Some(effort) = explicit_effort {
        if matches!(effort.as_str(), "low" | "medium" | "high") {
            raw["reasoning_effort"] = json!(effort);
        }
    }

    // Behind a multi-family gateway the provider and api_base follow the model family.
    let gateway = merged.get("gateway").cloned().filter(|g| g.is_object());
    if let Some(gw) = &gateway {
        if let Some(route) = crate::config::gateway_route(new_model, gw).as_object() {
            for (k, v) in route {
                if !v.is_null() {
                    raw[k.clone()] = v.clone();
                }
            }
        }
    }

    let new_provider = raw
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(&old_provider)
        .to_string();
    let mut summary = format!("model: {new_model}");
    if new_provider != old_provider {
        let transcript_path = root.join("transcript.json");
        if let Some(doc) = fs_util::read_json(&transcript_path)? {
            let items = doc
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let Some(converted) = crate::providers::convert(&items, &old_provider, &new_provider)
            else {
                anyhow::bail!("a session cannot move from {old_provider} to {new_provider}");
            };
            let note = format!(
                "[harness] the person switched the model from {old_model} to {new_model}. transcript.json was converted to the {new_provider} API format; earlier reasoning could not be carried over."
            );
            let mut items = converted;
            items.push(json!({"role":"user","content":note}));
            let out = json!({"items": items});
            crate::fs_util::atomic_write_json(&transcript_path, &out)?;
            // The converted transcript is the new known-good state: no turn is in flight.
            crate::fs_util::atomic_write_json(&root.join("transcript.last_good.json"), &out)?;
            summary = format!(
                "model: {new_model} (transcript converted {old_provider} -> {new_provider})"
            );
        }
    }
    crate::fs_util::atomic_write_json(&path, &raw)?;
    Ok(summary)
}

pub fn context_block(cwd: &Path, trusted: bool) -> String {
    let os = std::env::consts::OS;
    let date = chrono::Local::now().format("%Y-%m-%d");
    let git = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let mut parts = vec![format!(
        "<environment>\ncwd: {}\nos: {}\nshell: {}\ndate: {}",
        cwd.display(),
        os,
        shell_name(),
        date
    )];
    if let Some(g) = git {
        parts.push(format!("git repo: {g}"))
    }
    parts.push("</environment>".into());
    if trusted {
        for name in ["AGENTS.md", "CLAUDE.md"] {
            let p = cwd.join(name);
            if let Ok(s) = fs::read_to_string(&p) {
                parts.push(format!("<{name}>\n{s}\n</{name}>"));
            }
        }
    }
    let skills = crate::commands::skills_list(cwd);
    if !skills.is_empty() {
        let body = skills
            .iter()
            .map(|(n, d, p)| format!("- {n}: {d} ({})", p.display()))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!("<skills>\n{body}\n</skills>"));
    }
    let settings = crate::config::load_settings();
    if settings
        .get("mcp_servers")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty())
    {
        parts.push("<mcp_servers>\nMCP servers the person has set up, reached from bash: `freehand mcp tools <server>` lists a server's tools, `freehand mcp tools <server> <tool>` shows one with its input schema, and `freehand mcp call <server> <tool> '<JSON arguments>'` calls it.\n</mcp_servers>".into());
    }
    format!("<context>\n{}\n</context>\n\n", parts.join("\n"))
}

pub fn append_message(root: &Path, mut entry: Value) -> Result<String> {
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    entry["id"] = json!(id);
    if entry.get("time").is_none() {
        entry["time"] = json!(chrono::Utc::now().to_rfc3339());
    }
    let path = root.join("messages.json");
    let mut messages = fs_util::read_json(&path)?.unwrap_or_else(|| json!([]));
    if !messages.is_array() {
        messages = json!([]);
    }
    messages.as_array_mut().unwrap().push(entry);
    fs_util::atomic_write_json(&path, &messages)?;
    Ok(messages
        .as_array()
        .unwrap()
        .last()
        .unwrap()
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string())
}

pub fn update_last_message(root: &Path, key: &str, value: Value) -> Result<()> {
    let path = root.join("messages.json");
    if let Some(mut messages) = fs_util::read_json(&path)?
        && let Some(last) = messages.as_array_mut().and_then(|a| a.last_mut())
    {
        last[key] = value;
        fs_util::atomic_write_json(&path, &messages)?;
    }
    Ok(())
}

pub fn last_message_id(root: &Path) -> Option<String> {
    fs_util::read_json(&root.join("messages.json"))
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .and_then(|a| a.last().cloned())
        .and_then(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
}

pub fn update_message(root: &Path, id: &str, key: &str, value: Value) -> Result<()> {
    let path = root.join("messages.json");
    if let Some(mut messages) = fs_util::read_json(&path)?
        && let Some(entry) = messages.as_array_mut().and_then(|a| {
            a.iter_mut()
                .find(|m| m.get("id").and_then(Value::as_str) == Some(id))
        })
    {
        entry[key] = value;
        fs_util::atomic_write_json(&path, &messages)?;
    }
    Ok(())
}

pub const TITLE_PROMPT: &str = "You name conversations. Given the start of one, reply with a title for it and nothing else: at most six words, in the language the person writes in, without quotes, Markdown or a full stop. Do not call a tool.";

pub fn clean_title(reply: &str) -> String {
    let mut line = reply
        .trim()
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .to_string();
    for _ in 0..2 {
        line = line
            .trim()
            .trim_start_matches('#')
            .trim()
            .trim_matches(|c| {
                matches!(
                    c,
                    '*' | '_'
                        | '`'
                        | '"'
                        | '\''
                        | '“'
                        | '”'
                        | '‘'
                        | '’'
                        | '「'
                        | '」'
                        | '『'
                        | '』'
                )
            })
            .trim()
            .to_string();
        for prefix in ["title:", "Title:", "TITLE:", "标题:", "标题："] {
            if let Some(rest) = line.strip_prefix(prefix) {
                line = rest.trim().to_string();
            }
        }
    }
    line = line
        .trim_end_matches(['.', '。', '!', '！'])
        .trim()
        .chars()
        .take(80)
        .collect();
    line
}

pub fn auto_titles() -> bool {
    fs_util::read_json(&fs_util::freehand_home().join("config.json"))
        .ok()
        .flatten()
        .and_then(|c| {
            c.get("session_titles")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .as_deref()
        != Some("off")
}

pub fn set_title(root: &Path, title: &str) -> Result<()> {
    let path = root.join("session.json");
    if let Some(mut info) = fs_util::read_json(&path)? {
        info["title"] = json!(title);
        fs_util::atomic_write_json(&path, &info)?;
    }
    Ok(())
}

pub async fn auto_title(root: &Path) -> Option<String> {
    if !auto_titles() {
        return None;
    }
    let info = fs_util::read_json(&root.join("session.json"))
        .ok()
        .flatten()?;
    if info
        .get("title")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty())
    {
        return None;
    }
    let messages = fs_util::read_json(&root.join("messages.json"))
        .ok()
        .flatten()?;
    let arr = messages.as_array()?;
    let asked = arr
        .iter()
        .find(|e| e.get("kind").and_then(Value::as_str) == Some("user"))
        .and_then(|e| e.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .chars()
        .take(2000)
        .collect::<String>();
    if asked.is_empty() {
        return None;
    }
    let said = arr
        .iter()
        .find(|e| e.get("kind").and_then(Value::as_str) == Some("assistant"))
        .and_then(|e| e.get("text").and_then(Value::as_str))
        .unwrap_or("")
        .trim()
        .chars()
        .take(1000)
        .collect::<String>();
    let cfg = fs_util::read_json(&root.join("config.json"))
        .ok()
        .flatten()?;
    let mut text = format!("The person wrote:\n{asked}");
    if !said.is_empty() {
        text += &format!("\n\nThe reply began:\n{said}");
    }
    let (reply, had_calls) = crate::agent::one_shot(cfg, TITLE_PROMPT, &text)
        .await
        .ok()?;
    let title = clean_title(&reply);
    if title.is_empty() || had_calls {
        return None;
    }
    let latest = fs_util::read_json(&root.join("session.json"))
        .ok()
        .flatten()?;
    if latest
        .get("title")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty())
    {
        return None;
    }
    set_title(root, &title).ok()?;
    Some(title)
}

pub fn create(cwd: &Path, task: &str, interactive: bool, overrides: &Value) -> Result<PathBuf> {
    fs_util::ensure_private_dir(&fs_util::freehand_home())?;
    fs::create_dir_all(sessions_root())?;
    let id = new_id();
    let root = session_root(&id);
    fs::create_dir_all(root.join("log/outputs"))?;
    fs::create_dir_all(root.join(".state"))?;
    fs_util::atomic_write_text(&root.join("prompt.md"), prompt::RUNTIME_PROMPT)?;
    let mut cfg = config::new_config(cwd, interactive, overrides);
    if cfg.get("workdir").and_then(Value::as_str).is_none() {
        cfg["workdir"] = json!(cwd.to_string_lossy())
    }
    fs_util::atomic_write_json(&root.join("config.json"), &cfg)?;
    // Project files are only trusted when the person said so for this folder; undecided
    // interactive sessions are asked in the TUI, headless runs default to untrusted.
    let trusted = trust(cwd).unwrap_or(false);
    let task_text = format!("{}{}", context_block(cwd, trusted), task);
    fs_util::atomic_write_text(&root.join("task.md"), &task_text)?;
    let provider = crate::providers::get(cfg.get("provider").and_then(Value::as_str));
    let first = provider.user(&[json!({"type":"input_text","text":task_text})]);
    let initial_transcript = json!({"items":[first]});
    let initial_raw =
        fs_util::atomic_write_json(&root.join("transcript.json"), &initial_transcript)?;
    fs_util::atomic_write_bytes(
        &root.join(".state/transcript.last_good.json"),
        &initial_raw,
        None,
    )?;
    fs_util::atomic_write_json(&root.join("messages.json"), &json!([]))?;
    append_message(
        &root,
        json!({"kind":"user","text":first_user_text(task),"context":task_text,"items":0}),
    )?;
    fs_util::atomic_write_text(&root.join("log/journal.jsonl"), "")?;
    let info = json!({"id":id,"cwd":fs_util::canonicalize(cwd).to_string_lossy(),"project":cwd.file_name().and_then(|n|n.to_str()).unwrap_or(""),"created":chrono::Utc::now().to_rfc3339(),"interactive":interactive,"preview":first_user_text(task)});
    fs_util::atomic_write_json(&root.join("session.json"), &info)?;
    fs_util::atomic_write_json(
        &root.join(".state/meta.json"),
        &json!({"model_calls":0,"tool_calls":0,"input_tokens":0,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":0,"cost_usd":0}),
    )?;
    Ok(root)
}

pub fn load_config(root: &Path) -> Result<Value> {
    let v = fs_util::read_json(&root.join("config.json"))?.context("missing config.json")?;
    Ok(config::merge_defaults(&v))
}

pub fn lock(root: &Path) -> Result<FileLock> {
    FileLock::try_lock(&root.join(".state/session.lock"))?
        .ok_or_else(|| anyhow::anyhow!("session is already running"))
}

pub fn update_meta(root: &Path, agent: &crate::agent::Agent) -> Result<()> {
    fs_util::atomic_write_json(&root.join(".state/meta.json"), &agent.usage_json())?;
    if let Ok(Some(mut info)) = fs_util::read_json(&root.join("session.json")) {
        info["usage"] = agent.usage_json();
        info["updated"] = json!(chrono::Utc::now().to_rfc3339());
        fs_util::atomic_write_json(&root.join("session.json"), &info)?;
    }
    Ok(())
}

pub fn find(query: Option<&str>, cwd: &Path) -> Result<PathBuf> {
    let root = sessions_root();
    if let Some(q) = query {
        let direct = root.join(q);
        if direct.is_dir() {
            return Ok(direct);
        }
        let mut matches = Vec::new();
        if let Ok(rd) = fs::read_dir(&root) {
            for e in rd.flatten() {
                if e.file_name().to_string_lossy().starts_with(q) {
                    matches.push(e.path())
                }
            }
        }
        if matches.len() == 1 {
            return Ok(matches.remove(0));
        }
        if matches.len() > 1 {
            bail!("session id is ambiguous")
        }
        bail!("session not found")
    }
    let mut best: Option<(String, PathBuf)> = None;
    if let Ok(rd) = fs::read_dir(&root) {
        for e in rd.flatten() {
            let p = e.path();
            let cfg = load_config(&p).ok();
            let same = cfg
                .as_ref()
                .and_then(|c| c.get("workdir"))
                .and_then(Value::as_str)
                .is_some_and(|w| fs_util::canonicalize(Path::new(w)) == fs_util::canonicalize(cwd));
            if same {
                let created = fs::read_to_string(p.join("session.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                    .and_then(|v| v.get("created").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_default();
                if best.as_ref().is_none_or(|(b, _)| created > *b) {
                    best = Some((created, p))
                }
            }
        }
    }
    best.map(|x| x.1).context("no session for this directory")
}

pub fn rewind_conversation(root: &Path, message_id: &str) -> Result<String> {
    let mut transcript = crate::transcript::Transcript::new(root);
    transcript.load_initial()?;
    let path = root.join("messages.json");
    let mut messages = fs_util::read_json(&path)?.unwrap_or_else(|| json!([]));
    let Some(arr) = messages.as_array() else {
        anyhow::bail!("messages.json is not an array");
    };
    let Some((pos, record)) = arr
        .iter()
        .enumerate()
        .find(|(_, e)| e.get("id").and_then(Value::as_str) == Some(message_id))
    else {
        anyhow::bail!("message checkpoint not found");
    };
    if record.get("kind").and_then(Value::as_str) != Some("user") {
        anyhow::bail!("only user-message checkpoints can be rewound");
    }
    let text = record
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let cut = record
        .get("item_sha")
        .and_then(Value::as_str)
        .and_then(|sha| {
            transcript.items.iter().rposition(|item| {
                fs_util::sha256_hex(serde_json::to_string(item).unwrap_or_default().as_bytes())
                    == sha
            })
        })
        .or_else(|| {
            record
                .get("items")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
        })
        .unwrap_or(transcript.items.len());
    transcript.items.truncate(cut.min(transcript.items.len()));
    transcript.save(true)?;
    if let Some(a) = messages.as_array_mut() {
        a.truncate(pos);
    }
    fs_util::atomic_write_json(&path, &messages)?;
    Ok(text)
}

pub fn fork(root: &Path) -> Result<PathBuf> {
    // A live session may be forked, but the copy is taken under its lock so transcript, message, image and state
    // files are one consistent point in time.
    let _source_guard = FileLock::lock(&root.join(".state/session.lock"))?;
    let id = new_id();
    let dest = session_root(&id);
    fs::create_dir_all(&dest)?;
    for entry in fs::read_dir(root)? {
        let e = entry?;
        let name = e.file_name();
        if name == "session.json" || name == ".state" {
            continue;
        }
        let src = e.path();
        let dst = dest.join(&name);
        if src.is_dir() {
            copy_dir(&src, &dst)?
        } else {
            fs::copy(&src, &dst)?;
        }
    }
    if let Ok(Some(mut info)) = fs_util::read_json(&root.join("session.json")) {
        info["id"] = json!(id);
        info["forked_from"] = json!(root.file_name().and_then(|n| n.to_str()).unwrap_or(""));
        fs_util::atomic_write_json(&dest.join("session.json"), &info)?;
    }
    fs::create_dir_all(dest.join(".state"))?;
    if let Ok(rd) = fs::read_dir(root.join(".state")) {
        for e in rd.flatten() {
            let name = e.file_name();
            if name == "session.lock" {
                continue;
            }
            let src = e.path();
            if src.is_file() {
                let _ = fs::copy(&src, dest.join(".state").join(&name));
            }
        }
    }
    Ok(dest)
}

fn copy_dir(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let s = e.path();
        let d = dst.join(e.file_name());
        if s.is_dir() {
            copy_dir(&s, &d)?
        } else {
            fs::copy(&s, &d)?;
        }
    }
    Ok(())
}

pub fn trash(root: &Path) -> Result<PathBuf> {
    let _session_guard = FileLock::try_lock(&root.join(".state/session.lock"))?
        .ok_or_else(|| anyhow::anyhow!("session is running and cannot be removed"))?;
    let trash = fs_util::freehand_home().join("trash");
    fs::create_dir_all(&trash)?;
    let dest = trash.join(format!(
        "{}-{}",
        root.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("session"),
        chrono::Utc::now().timestamp()
    ));
    fs::rename(root, &dest)?;
    Ok(dest)
}

pub fn list_fast() -> Vec<Value> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(sessions_root()) {
        for e in rd.flatten() {
            if let Ok(Some(mut v)) = fs_util::read_json(&e.path().join("session.json")) {
                v["path"] = json!(e.path().to_string_lossy());
                out.push(v)
            }
        }
    }
    out.sort_by_key(|v| {
        v.get("created")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    });
    out.reverse();
    out
}
