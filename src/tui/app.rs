use anyhow::Result;
use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_util::sync::CancellationToken;

use super::input::Input;
use super::scrollback::Scrollback;
use super::theme;

pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
    mouse: bool,
}

impl TerminalGuard {
    pub fn new(mouse: bool) -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
        if mouse {
            execute!(stdout, EnableMouseCapture)?;
        }
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal, mouse })
    }
    fn restore(&mut self) {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = execute!(out, DisableBracketedPaste);
        if self.mouse {
            let _ = execute!(out, DisableMouseCapture);
        }
        let _ = execute!(out, LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        self.restore()
    }
}

fn install_panic_hook() {
    let old = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let mut out = io::stdout();
        let _ = execute!(
            out,
            DisableBracketedPaste,
            DisableMouseCapture,
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        old(info);
    }));
}

fn apple_script_string(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ")
}

fn notify_macos(title: &str, body: &str) {
    if std::env::consts::OS != "macos" {
        return;
    }
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        apple_script_string(body),
        apple_script_string(title)
    );
    let _ = std::process::Command::new("osascript")
        .args(["-e", &script])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

async fn next_event(events: &mut Option<EventStream>) -> Option<std::io::Result<Event>> {
    match events.as_mut() {
        Some(e) => e.next().await,
        None => std::future::pending().await,
    }
}

fn run_editor_suspended(
    guard: &mut TerminalGuard,
    events: &mut Option<EventStream>,
    path: &Path,
    initial: &str,
) -> Result<String> {
    // The crossterm reader thread must not hold stdin while the editor owns the terminal,
    // and it cannot survive SIGSTOP; drop it before leaving and recreate it after.
    events.take();
    guard.restore();
    let result = open_editor_text(path, initial);
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
    if guard.mouse {
        execute!(out, EnableMouseCapture)?;
    }
    guard.terminal.clear()?;
    *events = Some(EventStream::new());
    result
}

fn suspend_and_resume(guard: &mut TerminalGuard, events: &mut Option<EventStream>) -> Result<()> {
    events.take();
    guard.restore();
    unsafe {
        libc::raise(libc::SIGSTOP);
    }
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
    if guard.mouse {
        execute!(out, EnableMouseCapture)?;
    }
    guard.terminal.clear()?;
    *events = Some(EventStream::new());
    Ok(())
}

struct ToolTail {
    path: PathBuf,
    command: String,
    modified: Option<std::time::SystemTime>,
    len: u64,
    cache: String,
}

impl ToolTail {
    fn new(path: PathBuf, command: String) -> Self {
        Self {
            path,
            command,
            modified: None,
            len: 0,
            cache: String::new(),
        }
    }
    fn refresh(&mut self) {
        let meta = std::fs::metadata(&self.path).ok();
        let modified = meta.as_ref().and_then(|m| m.modified().ok());
        let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        if meta.is_none() {
            self.cache = "[output file is not available yet]".into();
            self.modified = None;
            self.len = 0;
            return;
        }
        if self.modified == modified && self.len == len {
            return;
        }
        self.modified = modified;
        self.len = len;
        self.cache = match crate::bash::read_tail_bounded(&self.path, 64 * 1024) {
            Ok(mut tail) => {
                if tail.starts_with("$ ")
                    && let Some((_, rest)) = tail.split_once('\n')
                {
                    tail = rest.to_string();
                }
                if tail.is_empty() {
                    "[no output yet]".into()
                } else {
                    tail
                }
            }
            Err(e) => format!("[output tail unavailable: {e}]"),
        };
    }
}

#[derive(Debug, Clone)]
struct RewindTarget {
    message_id: String,
    commit: String,
    restore_files: bool,
}

#[derive(Debug)]
enum PickerAction {
    Model,
    Resume(std::collections::HashMap<String, PathBuf>),
    Theme,
    Skills,
    Mcp,
    Command,
    Rewind(std::collections::HashMap<String, RewindTarget>),
}

struct ActivePicker {
    picker: super::picker::Picker,
    action: PickerAction,
}

fn model_picker(current: &str) -> ActivePicker {
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    if !current.is_empty() {
        rows.push((current.to_string(), "current model".to_string()));
        seen.insert(current.to_string());
    }
    for (model, window) in crate::config::context_windows() {
        if seen.insert(model.to_string()) {
            rows.push((model.to_string(), format!("context {window}")));
        }
    }
    if let Some(models) = crate::config::models_cache()
        .get("models")
        .and_then(Value::as_object)
    {
        for (model, entry) in models {
            if seen.insert(model.clone()) {
                let desc = entry
                    .get("context_window")
                    .and_then(Value::as_u64)
                    .map(|w| format!("context {w}"))
                    .unwrap_or_default();
                rows.push((model.clone(), desc));
            }
        }
    }
    rows.sort();
    ActivePicker {
        picker: super::picker::Picker::new("Model — type to filter", rows),
        action: PickerAction::Model,
    }
}

fn resume_picker(cwd: &Path) -> ActivePicker {
    let mut rows = Vec::new();
    let mut paths = std::collections::HashMap::new();
    for session in crate::session::list_fast() {
        let Some(path) = session.get("path").and_then(Value::as_str) else {
            continue;
        };
        let root = PathBuf::from(path);
        let same = crate::fs_util::read_json(&root.join("config.json"))
            .ok()
            .flatten()
            .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
            .is_some_and(|w| {
                crate::fs_util::canonicalize(Path::new(&w)) == crate::fs_util::canonicalize(cwd)
            });
        if !same {
            continue;
        }
        let id = session
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let title = session
            .get("title")
            .or_else(|| session.get("preview"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let created = session.get("created").and_then(Value::as_str).unwrap_or("");
        rows.push((id.clone(), format!("{created}  {title}")));
        paths.insert(id, root);
    }
    ActivePicker {
        picker: super::picker::Picker::new("Resume session — type to filter", rows),
        action: PickerAction::Resume(paths),
    }
}

fn theme_picker() -> ActivePicker {
    ActivePicker {
        picker: super::picker::Picker::new(
            "Theme — type to filter",
            vec![
                (
                    "auto".into(),
                    "follow the terminal/system appearance".into(),
                ),
                ("dark".into(), "dark theme".into()),
                ("light".into(), "light theme".into()),
            ],
        ),
        action: PickerAction::Theme,
    }
}

fn skills_picker(cwd: &Path) -> ActivePicker {
    let rows = crate::commands::skills_list(cwd)
        .into_iter()
        .map(|(name, desc, path)| (name, format!("{desc} ({})", path.display())))
        .collect();
    ActivePicker {
        picker: super::picker::Picker::new("Skills — type to filter", rows),
        action: PickerAction::Skills,
    }
}

fn mcp_picker() -> ActivePicker {
    let rows = crate::mcp::servers()
        .into_iter()
        .map(|(name, cfg)| {
            let desc = cfg
                .get("command")
                .and_then(Value::as_str)
                .or_else(|| cfg.get("url").and_then(Value::as_str))
                .unwrap_or("")
                .to_string();
            (name, desc)
        })
        .collect();
    ActivePicker {
        picker: super::picker::Picker::new("MCP servers — type to filter", rows),
        action: PickerAction::Mcp,
    }
}

fn rewind_picker(root: &Path) -> ActivePicker {
    let mut rows = Vec::new();
    let mut targets = std::collections::HashMap::new();
    let messages = crate::fs_util::read_json(&root.join("messages.json"))
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let snapshot_entries = crate::snapshots::entries(root);
    let end_by_commit: std::collections::HashMap<String, String> = snapshot_entries
        .iter()
        .filter_map(|e| {
            Some((
                e.get("commit")?.as_str()?.to_string(),
                e.get("end")?.as_str()?.to_string(),
            ))
        })
        .collect();
    let snapshots = crate::session::load_config(root)
        .ok()
        .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
        .and_then(|w| crate::snapshots::Snapshots::new(root, Path::new(&w)).ok());
    for message in messages.iter().rev() {
        if message.get("kind").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(id) = message.get("id").and_then(Value::as_str) else {
            continue;
        };
        let Some(commit) = message.get("commit").and_then(Value::as_str) else {
            continue;
        };
        let text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let preview = text
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect::<String>();
        let files = end_by_commit.get(commit).and_then(|end| {
            snapshots.as_ref().and_then(|s| {
                s.changes_between(commit, end).ok().map(|changes| {
                    changes
                        .into_iter()
                        .map(|(_, p)| p)
                        .take(4)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
            })
        });
        let files = if files.as_deref().is_some_and(|f| !f.is_empty()) {
            files.unwrap()
        } else if end_by_commit.contains_key(commit) {
            "no owned file changes".into()
        } else {
            "files not yet bounded".into()
        };
        let short = &id[..id.len().min(8)];
        for (suffix, label, restore) in [
            ("conversation", "conversation only", false),
            ("files", "conversation + files", true),
        ] {
            let key = format!("{short} {label}");
            rows.push((key.clone(), format!("{preview} · {files}")));
            targets.insert(
                key,
                RewindTarget {
                    message_id: id.to_string(),
                    commit: commit.to_string(),
                    restore_files: restore,
                },
            );
            let _ = suffix;
        }
    }
    ActivePicker {
        picker: super::picker::Picker::new("Rewind — type to filter", rows),
        action: PickerAction::Rewind(targets),
    }
}

fn picker_area(area: ratatui::layout::Rect) -> ratatui::layout::Rect {
    let width = (area.width * 3 / 4).max(40).min(area.width);
    let height = (area.height * 2 / 3).max(10).min(area.height);
    ratatui::layout::Rect {
        x: (area.width.saturating_sub(width)) / 2,
        y: (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

fn render_picker(f: &mut ratatui::Frame<'_>, active: &ActivePicker) {
    let popup = picker_area(f.area());
    f.render_widget(Clear, popup);
    let picker = &active.picker;
    let rows = picker.filtered();
    let inner_height = popup.height.saturating_sub(4) as usize;
    let start = if picker.selected >= inner_height && inner_height > 0 {
        picker.selected + 1 - inner_height
    } else {
        0
    };
    let mut lines = vec![
        Line::from(format!("filter: {}", picker.query)),
        Line::from(""),
    ];
    for (pos, (name, desc)) in rows.iter().enumerate().skip(start).take(inner_height) {
        let marker = if pos == picker.selected { "›" } else { " " };
        lines.push(Line::from(format!("{marker} {name:<24} {desc}")));
    }
    if rows.is_empty() {
        lines.push(Line::from("  no matches"));
    }
    let title = format!("{} — Enter selects, Esc closes", picker.title);
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(title)),
        popup,
    );
}

fn render_session_history(scroll: &mut Scrollback, root: &Path) {
    let messages = crate::fs_util::read_json(&root.join("messages.json"))
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let start = messages.len().saturating_sub(50);
    for m in &messages[start..] {
        match m.get("kind").and_then(Value::as_str) {
            Some("user") => {
                let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    scroll.push(Line::from(format!("› {text}")));
                }
            }
            Some("assistant") => {
                let text = m.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.is_empty() {
                    scroll.push_markdown(text);
                }
            }
            _ => {}
        }
    }
}

fn apply_picker_choice(
    active: ActivePicker,
    root: &mut PathBuf,
    input: &mut Input,
    status: &mut String,
    scroll: &mut Scrollback,
) {
    let Some(choice) = active.picker.choose() else {
        *status = "no selection".into();
        return;
    };
    match active.action {
        PickerAction::Model => {
            *status = match crate::session::apply_model_switch(root, &choice) {
                Ok(msg) => msg,
                Err(e) => format!("model change failed: {e}"),
            };
        }
        PickerAction::Resume(paths) => {
            if let Some(path) = paths.get(&choice) {
                *root = path.clone();
                // Reload the conversation view and working directory context for the new
                // session; stale content from the previous session must not survive.
                *scroll = Scrollback::new(20_000);
                render_session_history(scroll, root);
                *status = format!("resumed {}", root.display());
            } else {
                *status = "session not found".into();
            }
        }
        PickerAction::Theme => {
            let _ = crate::config::save_setting("theme", json!(choice));
            *status = format!("theme preference saved: {choice}; restart to repaint fully");
        }
        PickerAction::Skills => {
            input.text = format!("/{choice} ");
            input.cursor = input.text.len();
            *status = "skill command prepared; add arguments and press Enter".into();
        }
        PickerAction::Mcp => {
            input.text = format!("/mcp {choice}");
            input.cursor = input.text.len();
            *status = "MCP command prepared; press Enter to list tools".into();
        }
        PickerAction::Command => {
            input.text = format!("{choice} ");
            input.cursor = input.text.len();
            *status = "command prepared".into();
        }
        PickerAction::Rewind(targets) => {
            let Some(target) = targets.get(&choice).cloned() else {
                *status = "rewind checkpoint not found".into();
                return;
            };
            if target.restore_files {
                let restored = crate::session::load_config(root)
                    .ok()
                    .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
                    .and_then(|w| crate::snapshots::Snapshots::new(root, Path::new(&w)).ok())
                    .map(|s| s.rewind_to(&target.commit));
                match restored {
                    Some(Ok(paths)) => {
                        *status = format!("restored {} owned file changes", paths.len());
                    }
                    Some(Err(e)) => {
                        *status = format!("file rewind refused; conversation left unchanged: {e}");
                        return;
                    }
                    None => {
                        *status = "file rewind unavailable; conversation left unchanged".into();
                        return;
                    }
                }
            }
            match crate::session::rewind_conversation(root, &target.message_id) {
                Ok(text) => {
                    if !target.restore_files {
                        let _ = crate::snapshots::truncate_from(root, &target.commit);
                    }
                    input.text = text.clone();
                    input.cursor = input.text.len();
                    input.history_pos = None;
                    *status = format!(
                        "rewound before “{}”; edit it or send it again",
                        text.lines().next().unwrap_or("")
                    );
                }
                Err(e) => *status = format!("rewind failed: {e}"),
            }
        }
    }
}

enum AgentMsg {
    Text(String),
    Reasoning(String),
    Line(String),
    Tool {
        line: String,
        path: Option<PathBuf>,
        command: Option<String>,
    },
    Done(Result<String, String>),
    Notice(String),
}

async fn run_turn(
    root: PathBuf,
    text: String,
    tx: tokio::sync::mpsc::UnboundedSender<AgentMsg>,
    cancel: CancellationToken,
    steer_inbox: crate::providers::SteerInbox,
    images: Vec<Value>,
    append_user: bool,
) {
    let r = async {
        let cfg = crate::session::load_config(&root).map_err(|e| e.to_string())?;
        let (events, mut rx) = unbounded_channel::<Value>();
        let mut agent = crate::agent::Agent::new(&root, cfg, true, Some(events), cancel)
            .map_err(|e| e.to_string())?;
        agent.steer_inbox = steer_inbox;
        if append_user && images.is_empty() {
            agent.append_user(&text);
        } else if append_user {
            use base64::Engine;
            let mut stored_images = Vec::new();
            for image in &images {
                if let Some(url) = image.get("image_url").and_then(Value::as_str)
                    && let Some((meta, data)) = url.split_once(',')
                    && let Some(mime) = meta
                        .strip_prefix("data:")
                        .and_then(|m| m.strip_suffix(";base64"))
                    && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data)
                    && let Ok(path) = crate::export::store_image(&root, mime, &bytes)
                {
                    stored_images.push(
                        json!({"id":uuid::Uuid::new_v4().to_string(),"path":path,"mime":mime}),
                    );
                }
            }
            let mut parts = vec![json!({"type":"input_text","text":text})];
            parts.extend(images);
            agent.append_user_parts(parts, stored_images);
        }
        agent.transcript.save(false).map_err(|e| e.to_string())?;
        let tx_events = tx.clone();
        let forward = tokio::spawn(async move {
            while let Some(v) = rx.recv().await {
                if v.get("type").and_then(Value::as_str) == Some("text") {
                    let _ = tx_events.send(AgentMsg::Text(
                        v.get("delta")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ));
                    continue;
                }
                if v.get("type").and_then(Value::as_str) == Some("reasoning") {
                    let _ = tx_events.send(AgentMsg::Reasoning(
                        v.get("delta")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ));
                    continue;
                }
                let line = match v.get("type").and_then(Value::as_str) {
                    Some("tool_start") => format!(
                        "\n$ {}",
                        v.get("args")
                            .and_then(|a| a.get("command"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    ),
                    Some("tool_end") => format!(
                        "\n{}",
                        v.get("result").and_then(Value::as_str).unwrap_or("")
                    ),
                    Some("retry") => format!(
                        "[retrying: {}]",
                        v.get("error").and_then(Value::as_str).unwrap_or("")
                    ),
                    _ => String::new(),
                };
                if !line.is_empty() {
                    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(kind, "tool_start" | "tool_end") {
                        let path = v
                            .get("output_path")
                            .and_then(Value::as_str)
                            .map(PathBuf::from);
                        let command = v
                            .get("args")
                            .and_then(|a| a.get("command"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let _ = tx_events.send(AgentMsg::Tool {
                            line,
                            path,
                            command,
                        });
                    } else {
                        let _ = tx_events.send(AgentMsg::Line(line));
                    }
                }
            }
        });
        let result = agent.run(None).await.map_err(|e| e.to_string());
        crate::session::update_meta(&root, &agent).ok();
        let _ = crate::snapshots::finish_for(&root);
        // The agent produces no more events once run returns; dropping it closes the channel
        // so the forwarder drains whatever is still queued instead of losing it to an abort.
        drop(agent);
        let _ = forward.await;
        result
    }
    .await;
    let _ = tx.send(AgentMsg::Done(r));
}

fn editor_command(path: &Path, text: &str) -> Vec<String> {
    let raw = std::env::var("VISUAL")
        .or_else(|_| std::env::var("EDITOR"))
        .unwrap_or_else(|_| {
            if std::process::Command::new("nano")
                .arg("--version")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok()
            {
                "nano".into()
            } else {
                "vi".into()
            }
        });
    let mut parts = shell_words::split(&raw).unwrap_or_else(|_| vec![raw]);
    let lines = text.split('\n').count();
    let col = text
        .rsplit('\n')
        .next()
        .map(|s| s.chars().count() + 1)
        .unwrap_or(1);
    let name = std::path::Path::new(parts.first().map(String::as_str).unwrap_or("vi"))
        .file_stem()
        .and_then(|n| n.to_str())
        .unwrap_or("vi")
        .split('.')
        .next()
        .unwrap_or("vi")
        .to_string();
    if ["vim", "nvim", "gvim", "mvim"].contains(&name.as_str()) {
        parts.push("+normal! G$".into())
    } else if ["vi", "nvi", "pico"].contains(&name.as_str()) {
        parts.push(format!("+{lines}"))
    } else if ["nano", "rnano"].contains(&name.as_str()) {
        parts.push(format!("+{lines},{col}"))
    } else if ["emacs", "emacsclient", "micro"].contains(&name.as_str()) {
        parts.push(format!("+{lines}:{col}"))
    }
    parts.push(path.to_string_lossy().into_owned());
    parts
}

fn open_editor_text(path: &Path, initial: &str) -> Result<String> {
    crate::fs_util::atomic_write_text(path, initial)?;
    let parts = editor_command(path, initial);
    if let Some((cmd, args)) = parts.split_first() {
        let status = std::process::Command::new(cmd).args(args).status()?;
        if !status.success() {
            anyhow::bail!("editor exited with {status}")
        }
    }
    Ok(std::fs::read_to_string(path).unwrap_or_default())
}

pub async fn run_interactive(root: &Path, mouse: bool) -> Result<()> {
    install_panic_hook();
    let _session_guard = crate::session::lock(root)
        .map_err(|e| anyhow::anyhow!("session is already in use: {e}"))?;
    let mut guard = TerminalGuard::new(mouse)?;
    let theme = theme::detect_nonblocking();
    let mut events = Some(EventStream::new());
    let workdir = crate::session::load_config(root)
        .ok()
        .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let (file_tx, mut file_rx) = unbounded_channel::<Vec<PathBuf>>();
    let index_root = workdir.clone();
    tokio::spawn(async move {
        let files = super::file_index::index_files(index_root, 5000).await;
        let _ = file_tx.send(files);
    });
    let mut files = Vec::new();
    let mut input = Input::default();
    let history_path = crate::fs_util::freehand_home().join("history");
    let history_before: Vec<String> = std::fs::read_to_string(&history_path)
        .ok()
        .map(|h| h.lines().map(str::to_string).collect())
        .unwrap_or_default();
    input.history = history_before.clone();
    if crate::config::load_settings()
        .get("editor_mode")
        .and_then(Value::as_str)
        == Some("vim")
    {
        input.mode = super::input::InputMode::ViInsert;
    }
    let mut scroll = Scrollback::new(20_000);
    let mut running = false;
    let mut cancel = CancellationToken::new();
    let (tx, mut rx): (_, UnboundedReceiver<AgentMsg>) = unbounded_channel();
    let steer_inbox: crate::providers::SteerInbox = Arc::new(Mutex::new(VecDeque::new()));
    let mut status = "ready".to_string();
    scroll.push(Line::from(
        "Freehand — type a message. /help lists commands; Ctrl-C or Esc cancels a running turn.",
    ));
    if crate::session::trust(&workdir).is_none() {
        scroll.push(Line::from(format!(
            "project guidance files (AGENTS.md/CLAUDE.md) in {} are not trusted yet — /trust on enables them for this folder, /trust off keeps them out",
            workdir.display()
        )));
    }
    let mut current_root = root.to_path_buf();
    let mut mouse_enabled = mouse;
    let mut attachments: HashMap<String, Value> = HashMap::new();
    let mut pastes: HashMap<String, String> = HashMap::new();
    let mut next_image = 1usize;
    let mut next_paste = 1usize;
    let mut last_esc: Option<Instant> = None;
    let mut history_query: Option<String> = None;
    let mut scroll_query: Option<(String, usize)> = None;
    let mut title_spawned = false;
    let mut show_tools = true;
    let mut latest_tool: Option<(PathBuf, String)> = None;
    let mut stream_text = String::new();
    let mut stream_reasoning = String::new();
    let mut tail_view: Option<ToolTail> = None;
    let mut active_picker: Option<ActivePicker> = None;
    if let Ok(mut agent_probe) = crate::transcript::Transcript::new(&current_root)
        .load_initial()
        .map(|_| ())
    {
        let _ = &mut agent_probe;
    }
    let meta_zero = crate::fs_util::read_json(&current_root.join(".state/meta.json"))
        .ok()
        .flatten()
        .and_then(|m| m.get("model_calls").and_then(Value::as_u64))
        .unwrap_or(0)
        == 0;
    let has_task = crate::fs_util::read_json(&current_root.join("session.json"))
        .ok()
        .flatten()
        .and_then(|t| {
            t.get("preview")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
        })
        .unwrap_or(false);
    if meta_zero && has_task {
        running = true;
        status = "working…".into();
        let tx2 = tx.clone();
        let r = current_root.clone();
        let c = cancel.clone();
        let inbox = steer_inbox.clone();
        tokio::spawn(run_turn(r, String::new(), tx2, c, inbox, vec![], false));
    }
    loop {
        guard.terminal.draw(|f| {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Min(1),
                    Constraint::Length(3),
                    Constraint::Length(1),
                ])
                .split(f.area());
            let width = chunks[0].width.saturating_sub(1) as usize;
            let reserved = usize::from(scroll.scroll > 0);
            let height = (chunks[0].height as usize).saturating_sub(reserved);
            let visible = scroll.visible_lines(width, height);
            let content_area = ratatui::layout::Rect {
                height: height as u16,
                ..chunks[0]
            };
            let p = Paragraph::new(visible)
                .block(Block::default().borders(Borders::NONE))
                .wrap(Wrap { trim: false });
            f.render_widget(p, content_area);
            if scroll.scroll > 0 {
                let indicator_area = ratatui::layout::Rect {
                    y: chunks[0].y + height as u16,
                    height: 1,
                    ..chunks[0]
                };
                let indicator = Paragraph::new(format!("↑ {} more lines", scroll.scroll))
                    .style(ratatui::style::Style::default().fg(theme.muted));
                f.render_widget(indicator, indicator_area);
            }
            let inp = Paragraph::new(input.text.as_str())
                .block(Block::default().borders(Borders::ALL).title("message"));
            f.render_widget(inp, chunks[1]);
            let st = Paragraph::new(status.as_str())
                .style(ratatui::style::Style::default().fg(theme.muted));
            f.render_widget(st, chunks[2]);
            if let Some(view) = tail_view.as_mut() {
                view.refresh();
                let area = f.area();
                let width = (area.width * 4 / 5).max(30).min(area.width);
                let height = (area.height * 3 / 5).max(8).min(area.height);
                let popup = ratatui::layout::Rect {
                    x: (area.width.saturating_sub(width)) / 2,
                    y: (area.height.saturating_sub(height)) / 2,
                    width,
                    height,
                };
                f.render_widget(Clear, popup);
                let title = format!("$ {} — live tail (Ctrl-O collapses)", view.command);
                let body = Paragraph::new(view.cache.as_str())
                    .block(Block::default().borders(Borders::ALL).title(title))
                    .wrap(Wrap { trim: false });
                f.render_widget(body, popup);
            }
            if let Some(picker) = active_picker.as_ref() {
                render_picker(f, picker);
            }
            let before_cursor = &input.text[..input.cursor.min(input.text.len())];
            let x = chunks[1].x + 1 + unicode_width::UnicodeWidthStr::width(before_cursor) as u16;
            f.set_cursor_position((x.min(chunks[1].right().saturating_sub(1)), chunks[1].y + 1));
        })?;
        tokio::select! {
            Some(Ok(ev)) = next_event(&mut events) => {
                match ev {
                    Event::Key(KeyEvent { code, modifiers, .. }) => {
                        if active_picker.is_some() {
                            match code {
                                KeyCode::Esc => {
                                    active_picker = None;
                                    status = "picker closed".into();
                                }
                                KeyCode::Enter => {
                                    if let Some(active) = active_picker.take() {
                                        apply_picker_choice(active, &mut current_root, &mut input, &mut status, &mut scroll);
                                    }
                                }
                                KeyCode::Up => active_picker.as_mut().unwrap().picker.move_up(),
                                KeyCode::Down => active_picker.as_mut().unwrap().picker.move_down(),
                                KeyCode::Backspace => active_picker.as_mut().unwrap().picker.backspace(),
                                KeyCode::Char(c) if !modifiers.contains(KeyModifiers::CONTROL) => {
                                    active_picker.as_mut().unwrap().picker.insert_query(&c.to_string());
                                }
                                _ => {}
                            }
                            continue;
                        }
                        match (code, modifiers) {
                            (KeyCode::Char('z'), m) if m.contains(KeyModifiers::CONTROL) => {
                                if let Err(e) = suspend_and_resume(&mut guard, &mut events) { status = format!("resume failed: {e}"); }
                            }
                            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                                if running { cancel.cancel(); status = "cancelling…".into(); } else { break; }
                            }
                            (KeyCode::Char('d'), m) if m.contains(KeyModifiers::CONTROL) && input.text.is_empty() && !running => break,
                            (KeyCode::Esc, _) if input.mode == super::input::InputMode::ViInsert => {
                                input.mode = super::input::InputMode::ViNormal;
                            }
                            (KeyCode::Esc, _) if input.mode == super::input::InputMode::ViVisualBlock => {
                                input.mode = super::input::InputMode::ViNormal;
                            }
                            (KeyCode::Esc, _) if running => { cancel.cancel(); status = "cancelling…".into(); }
                            (KeyCode::Esc, _) if !input.text.is_empty() => { input.text.clear(); input.cursor = 0; last_esc = None; }
                            (KeyCode::Esc, _) => {
                                let now = Instant::now();
                                if last_esc.is_some_and(|t| now.duration_since(t) < Duration::from_millis(1500)) {
                                    let picker = rewind_picker(&current_root);
                                    if picker.picker.items.is_empty() {
                                        status = "no rewind checkpoints yet".into();
                                    } else {
                                        active_picker = Some(picker);
                                        status = "choose a rewind point".into();
                                    }
                                    last_esc = None;
                                } else {
                                    last_esc = Some(now);
                                    status = "press Esc again to rewind the last message".into();
                                }
                            }
                            (KeyCode::Enter, _) => {
                                history_query = None;
                                scroll_query = None;
                                if let Some(mut text) = input.submit() {
                                    for (token, body) in pastes.drain() {
                                        if text.contains(&token) {
                                            text = text.replace(&token, &body);
                                        }
                                    }
                                    if let Some(last) = input.history.last_mut() {
                                        *last = text.clone();
                                    }
                                    let mut images = Vec::new();
                                    for (token, part) in attachments.drain() {
                                        if text.contains(&token) {
                                            text = text.replace(&token, "");
                                            images.push(part);
                                        } else {
                                            // An edited-out token must not retain bytes in the session.
                                            drop(part);
                                        }
                                    }
                                    text = text.trim().to_string();
                                    if text.starts_with('/') {
                                        let handled = handle_command(&text, &mut current_root, &mut scroll, &mut status, &mut input, &mut mouse_enabled, &mut guard, tx.clone(), &mut active_picker, &mut events).await;
                                        if handled == "quit" { break; }
                                        if let Some(prompt) = handled.strip_prefix("submit:") {
                                            let prompt = prompt.to_string();
                                            if !running {
                                                running = true; cancel = CancellationToken::new(); status = "working…".into();
                                                let tx2 = tx.clone(); let r = current_root.clone(); let c = cancel.clone(); let inbox = steer_inbox.clone();
                                                tokio::spawn(run_turn(r, prompt, tx2, c, inbox, vec![], true));
                                            } else if let Ok(mut q) = steer_inbox.lock() { q.push_back((prompt, vec![])); }
                                        }
                                    } else if let Some(cmd) = text.strip_prefix("!!") {
                                        scroll.push(Line::from(format!("[running in background] !{}", cmd.trim())));
                                        let root2 = root.to_path_buf(); let tx_bg = tx.clone(); let cmd = cmd.to_string();
                                        tokio::spawn(async move {
                                            let out = run_bang(&cmd, &root2).await;
                                            let _ = tx_bg.send(AgentMsg::Notice(format!("!{cmd} finished\n{out}")));
                                        });
                                    } else if let Some(cmd) = text.strip_prefix('!') {
                                        let out = run_bang(cmd, root).await;
                                        scroll.push(Line::from(out));
                                    } else if !running {
                                        running = true; cancel = CancellationToken::new();
                                        status = "working…".into();
                                        let tx2 = tx.clone(); let r = current_root.clone(); let c = cancel.clone();
                                        let inbox = steer_inbox.clone();
                                        tokio::spawn(run_turn(r, text, tx2, c, inbox, images, true));
                                    } else {
                                        if let Ok(mut q) = steer_inbox.lock() { q.push_back((text.clone(), images.clone())); }
                                        scroll.push(Line::from("[steering input queued]"));
                                    }
                                }
                            }
                            (KeyCode::Char('r'), m) if m.contains(KeyModifiers::CONTROL) => {
                                if input.history.is_empty() {
                                    status = "no history".into();
                                } else {
                                    let query = history_query.get_or_insert_with(|| input.text.clone()).clone();
                                    let start = input.history_pos.unwrap_or(input.history.len());
                                    let mut found = None;
                                    for pos in (0..start).rev() {
                                        if input.history[pos].contains(&query) {
                                            found = Some(pos);
                                            break;
                                        }
                                    }
                                    if let Some(pos) = found.or_else(|| input.history.iter().rposition(|h| h.contains(&query))) {
                                        input.history_pos = Some(pos);
                                        input.text = input.history[pos].clone();
                                        input.cursor = input.text.len();
                                        status = format!("history search: {query}");
                                    } else {
                                        status = format!("no history match: {query}");
                                    }
                                }
                            }
                            (KeyCode::Char('f'), m) if m.contains(KeyModifiers::CONTROL) => {
                                let query = scroll_query.as_ref().map(|(q, _)| q.clone()).unwrap_or_else(|| input.text.clone());
                                if query.trim().is_empty() {
                                    status = "type a search query, then press Ctrl-F".into();
                                } else {
                                    let plain_lines: Vec<String> = scroll.plain_lines(guard.terminal.size()?.width.saturating_sub(2) as usize);
                                    let start = scroll_query.as_ref().map(|(_, p)| *p).unwrap_or(plain_lines.len());
                                    let mut found = None;
                                    for pos in (0..start.min(plain_lines.len())).rev() {
                                        if plain_lines[pos].contains(&query) { found = Some(pos); break; }
                                    }
                                    if let Some(pos) = found.or_else(|| plain_lines.iter().rposition(|l| l.contains(&query))) {
                                        scroll_query = Some((query.clone(), pos));
                                        scroll.scroll = plain_lines.len().saturating_sub(pos + 1);
                                        status = format!("scrollback search: {query}");
                                    } else {
                                        status = format!("no scrollback match: {query}");
                                    }
                                }
                            }
                            (KeyCode::Char('o'), m) if m.contains(KeyModifiers::CONTROL) => {
                                if tail_view.is_some() {
                                    tail_view = None;
                                    status = "tool output collapsed".into();
                                } else if let Some((path, command)) = latest_tool.clone() {
                                    tail_view = Some(ToolTail::new(path, command));
                                    status = "tool output expanded; Ctrl-O collapses it".into();
                                } else {
                                    show_tools = !show_tools;
                                    status = if show_tools { "tool output expanded".into() } else { "tool output collapsed".into() };
                                }
                            }
                            (KeyCode::Char('g'), m) if m.contains(KeyModifiers::CONTROL) => {
                                let path = std::env::temp_dir().join(format!("freehand-input-{}.txt", std::process::id()));
                                match run_editor_suspended(&mut guard, &mut events, &path, &input.text) {
                                    Ok(text) => { input.text = text.trim_end().to_string(); input.cursor = input.text.len(); }
                                    Err(e) => status = format!("editor failed: {e}"),
                                }
                                let _ = std::fs::remove_file(path);
                            }
                            (KeyCode::Char('v'), m) if m.contains(KeyModifiers::CONTROL) && input.mode == super::input::InputMode::ViNormal => {
                                input.mode = super::input::InputMode::ViVisualBlock;
                            }
                            (KeyCode::Char('v'), m) if m.contains(KeyModifiers::CONTROL) && !matches!(input.mode, super::input::InputMode::ViNormal | super::input::InputMode::ViVisualBlock) => {
                                match crate::clipboard::paste_image(4_000_000) {
                                    Ok(Some((mime, bytes))) => {
                                        let token = format!("[Image #{next_image}]");
                                        next_image += 1;
                                        attachments.insert(token.clone(), crate::clipboard::image_part(&mime, &bytes));
                                        input.insert_str(&(token + " "));
                                    }
                                    Ok(None) => status = "no image on the clipboard".into(),
                                    Err(e) => status = format!("clipboard image failed: {e}"),
                                }
                            }
                            (KeyCode::Tab, _) => {
                                let matches = super::file_index::complete_at(&input.text[..input.cursor], &files);
                                if let Some(first) = matches.first()
                                    && let Some(pos) = input.text[..input.cursor].rfind('@')
                                {
                                    input.text.replace_range(pos + 1..input.cursor, first);
                                    input.cursor = pos + 1 + first.len();
                                }
                            }
                            (KeyCode::Char('/'), _) if input.text.is_empty() => { input.insert('/'); }
                            (KeyCode::Char('i'), _) if input.mode == super::input::InputMode::ViNormal => {
                                input.mode = super::input::InputMode::ViInsert;
                            }
                            (KeyCode::Char('a'), _) if input.mode == super::input::InputMode::ViNormal => {
                                if input.cursor < input.text.len() { input.cursor += input.text[input.cursor..].chars().next().map(char::len_utf8).unwrap_or(0); }
                                input.mode = super::input::InputMode::ViInsert;
                            }
                            (KeyCode::Char('A'), _) if input.mode == super::input::InputMode::ViNormal => {
                                input.cursor = input.text.len();
                                input.mode = super::input::InputMode::ViInsert;
                            }
                            (KeyCode::Char('h'), _) if input.mode == super::input::InputMode::ViNormal => {
                                input.cursor = input.text[..input.cursor].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
                            }
                            (KeyCode::Char('l'), _) if input.mode == super::input::InputMode::ViNormal => {
                                if input.cursor < input.text.len() { input.cursor += input.text[input.cursor..].chars().next().map(char::len_utf8).unwrap_or(0); }
                            }
                            (KeyCode::Char('0'), _) if input.mode == super::input::InputMode::ViNormal => input.cursor = 0,
                            (KeyCode::Char('$'), _) if input.mode == super::input::InputMode::ViNormal => input.cursor = input.text.len(),
                            (KeyCode::Char('x'), _) if input.mode == super::input::InputMode::ViNormal => {
                                if input.cursor < input.text.len() {
                                    let end = input.cursor + input.text[input.cursor..].chars().next().map(char::len_utf8).unwrap_or(0);
                                    input.text.replace_range(input.cursor..end, "");
                                }
                            }
                            (KeyCode::Char(c), m) if input.mode != super::input::InputMode::ViNormal && input.mode != super::input::InputMode::ViVisualBlock && !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) => input.insert(c),
                            (KeyCode::Backspace, _) => { input.backspace(); history_query = None; },
                            (KeyCode::Left, _) => {
                                input.cursor = input.text[..input.cursor].char_indices().next_back().map(|(i, _)| i).unwrap_or(0);
                            }
                            (KeyCode::Right, _) => {
                                if input.cursor < input.text.len() {
                                    input.cursor += input.text[input.cursor..].chars().next().map(char::len_utf8).unwrap_or(0);
                                }
                            }
                            (KeyCode::Home, _) => input.cursor = 0,
                            (KeyCode::End, _) => input.cursor = input.text.len(),
                            (KeyCode::Char('p'), m) if m.contains(KeyModifiers::ALT) => {
                                let cfg = crate::session::load_config(&current_root).unwrap_or_else(|_| json!({}));
                                active_picker = Some(model_picker(cfg.get("model").and_then(Value::as_str).unwrap_or("")));
                                status = "choose a model".into();
                            }
                            (KeyCode::Up, m) if m.contains(KeyModifiers::ALT) => scroll.scroll = scroll.scroll.saturating_add(10),
                            (KeyCode::Down, m) if m.contains(KeyModifiers::ALT) => scroll.scroll = scroll.scroll.saturating_sub(10),
                            (KeyCode::Up, _) => {
                                if !input.history.is_empty() {
                                    let pos = input.history_pos.unwrap_or(input.history.len()).saturating_sub(1);
                                    input.history_pos = Some(pos);
                                    input.text = input.history[pos].clone();
                                    input.cursor = input.text.len();
                                }
                            }
                            (KeyCode::Down, _) => {
                                if let Some(pos) = input.history_pos {
                                    if pos + 1 < input.history.len() {
                                        input.history_pos = Some(pos + 1);
                                        input.text = input.history[pos + 1].clone();
                                    } else {
                                        input.history_pos = None;
                                        input.text.clear();
                                    }
                                    input.cursor = input.text.len();
                                }
                            },
                            _ => {}
                        }
                    }
                    Event::Paste(text) => {
                        if let Some(active) = active_picker.as_mut() {
                            active.picker.insert_query(&text);
                            continue;
                        }
                        let trimmed = text.trim().trim_matches('\'').trim_matches('"').replace("\\ ", " ");
                        let path = PathBuf::from(&trimmed);
                        let image_ext = path.extension().and_then(|e| e.to_str()).map(|e| ["png","jpg","jpeg","gif","webp"].contains(&e.to_ascii_lowercase().as_str())).unwrap_or(false);
                        let mut handled = false;
                        if text.lines().count() == 1
                            && image_ext
                            && path.is_file()
                            && let Ok(bytes) = std::fs::read(&path)
                            && bytes.len() <= 4_000_000
                            && crate::clipboard::image_mime(&bytes).is_some()
                        {
                            let mime = crate::clipboard::image_mime(&bytes).unwrap();
                            let token = format!("[Image #{next_image}]");
                            next_image += 1;
                            attachments.insert(token.clone(), crate::clipboard::image_part(mime, &bytes));
                            input.insert_str(&(token + " "));
                            handled = true;
                        }
                        if !handled {
                            let lines = text.lines().count();
                            if text.len() > 1500 || lines > 20 {
                                let token = format!("[Pasted text #{next_paste} +{lines} lines]");
                                next_paste += 1;
                                pastes.insert(token.clone(), text);
                                input.insert_str(&(token + " "));
                            } else {
                                for c in text.chars() { input.insert(c); }
                            }
                        }
                    }
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }
            Some(indexed) = file_rx.recv() => {
                files = indexed;
            }
            Some(msg) = rx.recv() => {
                match msg {
                    AgentMsg::Text(delta) => {
                        stream_text += &delta;
                        scroll.set_stream(&stream_text.clone(), true);
                    }
                    AgentMsg::Reasoning(delta) => {
                        stream_reasoning += &delta;
                        let show = crate::config::load_settings()
                            .get("show_thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("titles")
                            != "off";
                        if show && stream_text.is_empty() {
                            scroll.set_stream(&format!("*{}*", stream_reasoning.clone()), true);
                        }
                    }
                    AgentMsg::Line(line) => {
                        scroll.push_markdown(&line);
                    }
                    AgentMsg::Tool { line, path, command } => {
                        if let (Some(path), Some(command)) = (path, command) {
                            latest_tool = Some((path, command));
                        }
                        if show_tools {
                            scroll.push_markdown(&line);
                        } else if line.starts_with("\n$ ") {
                            scroll.push(Line::from(format!("$ {} …", line.trim_start_matches("\n$ "))));
                        }
                    }
                    AgentMsg::Notice(msg) => {
                        status = msg.clone();
                        scroll.push(Line::from(format!("[auth] {msg}")));
                    }
                    AgentMsg::Done(result) => {
                        running = false;
                        match result {
                            Ok(reply) => {
                                if !title_spawned {
                                    title_spawned = true;
                                    let title_root = current_root.clone();
                                    tokio::spawn(async move { let _ = crate::session::auto_title(&title_root).await; });
                                }
                                status = "ready".into();
                                if crate::config::load_settings().get("notifications").and_then(Value::as_bool).unwrap_or(true) {
                                    notify_macos("Freehand", if reply.trim().is_empty() { "turn completed" } else { reply.lines().next().unwrap_or("turn completed") });
                                }
                                if scroll.streaming() {
                                    // Streamed deltas already form the reply block; finish it in place.
                                    if !reply.trim().is_empty() {
                                        scroll.set_stream(&reply, true);
                                    }
                                    scroll.end_stream();
                                } else if !reply.trim().is_empty() {
                                    scroll.push_markdown(&reply);
                                }
                                stream_text.clear();
                                stream_reasoning.clear();
                            }
                            Err(e) => { status = format!("error: {e}"); scroll.push(Line::from(format!("[error] {e}"))); }
                        }
                    }
                }
            }
            // A slow spinner/status tick is the only timer; idle consumes no redraw frames.
            _ = tokio::time::sleep(Duration::from_millis(250)), if running => {}
        }
    }
    // Merge this session's new entries into the shared history file, bounded like the input.
    // input.history starts as a copy of the persisted file and only grows by pushes,
    // so everything past the original length is this session's contribution.
    let mut merged = history_before;
    for entry in input.history.iter().skip(merged.len()) {
        if !entry.trim().is_empty() {
            merged.push(entry.clone());
        }
    }
    let keep = merged.len().saturating_sub(1000);
    let body = merged[keep..].join("\n");
    if !body.is_empty() {
        let _ =
            crate::fs_util::atomic_write_bytes(&history_path, format!("{body}\n").as_bytes(), None);
    }
    Ok(())
}

async fn run_bang(cmd: &str, root: &Path) -> String {
    let cwd = crate::session::load_config(root)
        .ok()
        .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let env = std::env::vars().collect();
    let output_path = std::env::temp_dir().join(format!(
        "freehand-bang-{}-{}.out",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let command = cmd.to_string();
    let path = output_path.clone();
    // Shell escapes run unbounded shell code; never block the event loop on them.
    let result = tokio::task::spawn_blocking(move || {
        crate::bash::execute(&command, 120, &cwd, &path, env, None)
    })
    .await;
    let _ = std::fs::remove_file(&output_path);
    match result {
        Ok(Ok(o)) => format!("{}[exit {}]", o.output, o.exit_code),
        Ok(Err(e)) => format!("[shell error] {e}"),
        Err(e) => format!("[shell task error] {e}"),
    }
}

fn write_session_setting(root: &Path, key: &str, value: Value) -> Result<()> {
    let path = root.join("config.json");
    let mut raw = crate::fs_util::read_json(&path)?.unwrap_or_else(|| json!({}));
    if !raw.is_object() {
        raw = json!({});
    }
    raw[key] = value;
    crate::fs_util::atomic_write_json(&path, &raw)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_command(
    text: &str,
    root: &mut PathBuf,
    scroll: &mut Scrollback,
    status: &mut String,
    input: &mut Input,
    mouse_enabled: &mut bool,
    guard: &mut TerminalGuard,
    notice_tx: tokio::sync::mpsc::UnboundedSender<AgentMsg>,
    active_picker: &mut Option<ActivePicker>,
    events: &mut Option<EventStream>,
) -> String {
    let aliased;
    let text = if text.starts_with("/clear") {
        aliased = text.replacen("/clear", "/new", 1);
        aliased.as_str()
    } else if text.starts_with("/branch") {
        aliased = text.replacen("/branch", "/fork", 1);
        aliased.as_str()
    } else {
        text
    };
    let (name, args) = crate::commands::split_unicode(text);
    if name == "/" {
        *active_picker = Some(ActivePicker {
            picker: super::picker::Picker::commands(),
            action: PickerAction::Command,
        });
        return String::new();
    }
    match name.as_str() {
        "/quit" | "/exit" => return "quit".into(),
        "/help" => {
            for (n, d) in crate::commands::MENU {
                scroll.push(Line::from(format!("{n:<12} {d}")));
            }
        }
        "/copy" => {
            let sub = args.split_whitespace().next().unwrap_or("reply");
            let text = if sub == "transcript" {
                scroll.copy_text()
            } else {
                scroll.last_text()
            };
            let _ = crate::clipboard::copy_text(&text).await;
            *status = "copied".into();
        }
        "/diff" => {
            let diff = crate::session::load_config(root)
                .ok()
                .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
                .and_then(|w| {
                    crate::snapshots::Snapshots::new(root, Path::new(&w))
                        .ok()?
                        .diff()
                        .ok()
                })
                .unwrap_or_default();
            scroll.push(Line::from(if diff.is_empty() {
                "no changes".into()
            } else {
                diff
            }));
        }
        "/undo" => {
            let workdir = crate::session::load_config(root)
                .ok()
                .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string));
            *status = match workdir {
                None => "no workdir configured".into(),
                Some(w) => match crate::snapshots::Snapshots::new(root, Path::new(&w)) {
                    Err(e) => format!("undo failed: {e}"),
                    Ok(snaps) => match snaps.undo() {
                        Ok(true) => "undo applied".into(),
                        Ok(false) => "nothing to undo".into(),
                        Err(e) => {
                            scroll.push(Line::from(format!("[undo failed] {e}")));
                            format!("undo failed: {e}")
                        }
                    },
                },
            };
        }
        "/export" => {
            match crate::export::export(root, if args == "html" { "html" } else { "md" }, None) {
                Ok(p) => *status = format!("exported {}", p.display()),
                Err(e) => *status = format!("export failed: {e}"),
            }
        }
        "/context" => {
            let path = root.join("transcript.json");
            let initial = std::fs::read_to_string(&path).unwrap_or_default();
            match run_editor_suspended(guard, events, &path, &initial) {
                Ok(_) => *status = "context edited; the next turn adopts transcript.json".into(),
                Err(e) => *status = format!("editor failed: {e}"),
            }
        }
        "/model" => {
            if args.is_empty() {
                let raw = crate::fs_util::read_json(&root.join("config.json"))
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| json!({}));
                let current = raw.get("model").and_then(Value::as_str).unwrap_or("");
                *active_picker = Some(model_picker(current));
            } else {
                match crate::session::apply_model_switch(root, &args) {
                    Ok(msg) => *status = msg,
                    Err(e) => *status = format!("model change failed: {e}"),
                }
            }
        }
        "/effort" => {
            if args.is_empty() {
                let cfg = crate::session::load_config(root).unwrap_or_else(|_| json!({}));
                scroll.push(Line::from(format!(
                    "reasoning effort: {}",
                    cfg.get("reasoning_effort")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                )));
            } else if crate::config::validate_effort(&args) {
                match write_session_setting(root, "reasoning_effort", json!(args)) {
                    Ok(_) => *status = format!("reasoning effort: {args}"),
                    Err(e) => *status = format!("effort change failed: {e}"),
                }
            } else {
                *status = "effort must be none, off, low, medium, high, xhigh or max".into();
            }
        }
        "/usage" => {
            let meta = crate::fs_util::read_json(&root.join(".state/meta.json"))
                .ok()
                .flatten()
                .unwrap_or_else(|| json!({}));
            let input_tokens = meta
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = meta
                .get("cached_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output = meta
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let calls = meta.get("model_calls").and_then(Value::as_u64).unwrap_or(0);
            let cost = meta.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0);
            scroll.push(Line::from(format!("this session: {calls} model calls · in {input_tokens} ({cached} cached) · out {output} · ${cost:.4}")));
        }
        "/thinking" => {
            let mode = if args.is_empty() {
                "titles"
            } else {
                args.as_str()
            };
            if ["titles", "full", "off"].contains(&mode) {
                let _ = crate::config::save_setting("show_thinking", json!(mode));
                *status = format!("reasoning summaries: {mode}");
            } else {
                *status = "use /thinking titles, /thinking full or /thinking off".into();
            }
        }
        "/theme" => {
            if args.is_empty() {
                *active_picker = Some(theme_picker());
            } else if ["auto", "dark", "light"].contains(&args.as_str()) {
                let _ = crate::config::save_setting("theme", json!(args));
                *status = format!("theme preference saved: {args}; restart to repaint fully");
            } else {
                *status = "use /theme auto, /theme dark or /theme light".into();
            }
        }
        "/vim" => {
            let on = if args == "on" {
                true
            } else if args == "off" {
                false
            } else {
                input.mode != super::input::InputMode::ViInsert
            };
            input.mode = if on {
                super::input::InputMode::ViInsert
            } else {
                super::input::InputMode::Emacs
            };
            let _ =
                crate::config::save_setting("editor_mode", json!(if on { "vim" } else { "emacs" }));
            *status = if on {
                "vim input on".into()
            } else {
                "vim input off".into()
            };
        }
        "/trust" => {
            let cwd = crate::session::load_config(root)
                .ok()
                .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            match args.as_str() {
                "on" | "yes" => {
                    let _ = crate::session::set_trust(&cwd, true);
                    *status = "folder trusted — project files load in new sessions".into();
                }
                "off" | "no" => {
                    let _ = crate::session::set_trust(&cwd, false);
                    *status = "folder untrusted".into();
                }
                _ => {
                    *status = match crate::session::trust(&cwd) {
                        Some(true) => "this folder is trusted".into(),
                        Some(false) => "this folder is untrusted".into(),
                        None => "undecided — /trust on or /trust off".into(),
                    };
                }
            }
        }
        "/mouse" => {
            let on = if args == "on" {
                true
            } else if args == "off" {
                false
            } else {
                !*mouse_enabled
            };
            *mouse_enabled = on;
            guard.mouse = on;
            let _ = crate::config::save_setting("mouse", json!(on));
            if on {
                let _ = execute!(io::stdout(), EnableMouseCapture);
            } else {
                let _ = execute!(io::stdout(), DisableMouseCapture);
            }
            *status = if on {
                "mouse capture on".into()
            } else {
                "mouse capture off; terminal selection enabled".into()
            };
        }
        "/skills" => {
            let cwd = crate::session::load_config(root)
                .ok()
                .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let picker = skills_picker(&cwd);
            if picker.picker.items.is_empty() {
                scroll.push(Line::from("no skills found"));
            } else {
                *active_picker = Some(picker);
            }
        }
        "/mcp" => {
            let servers = crate::mcp::servers();
            if args.is_empty() {
                if servers.is_empty() {
                    scroll.push(Line::from("no MCP servers configured"));
                } else {
                    *active_picker = Some(mcp_picker());
                }
            } else {
                match crate::mcp::tools(&args, None).await {
                    Ok(tools) => scroll.push(Line::from(
                        serde_json::to_string_pretty(&tools).unwrap_or_default(),
                    )),
                    Err(e) => *status = format!("MCP error: {e}"),
                }
            }
        }
        "/rename" => {
            if args.is_empty() {
                *status = "usage: /rename <title>".into();
            } else if let Ok(Some(mut info)) = crate::fs_util::read_json(&root.join("session.json"))
            {
                info["title"] = json!(args);
                let _ = crate::fs_util::atomic_write_json(&root.join("session.json"), &info);
                *status = format!("renamed: {args}");
            }
        }
        "/fork" => match crate::session::fork(root) {
            Ok(new) => {
                *root = new;
                *status = format!(
                    "forked to {}",
                    root.file_name().and_then(|n| n.to_str()).unwrap_or("")
                );
                scroll.push(Line::from(format!("[forked session {}]", root.display())));
            }
            Err(e) => *status = format!("fork failed: {e}"),
        },
        "/new" => {
            let cwd = crate::session::load_config(root)
                .ok()
                .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            match crate::session::create(&cwd, "", true, &json!({})) {
                Ok(new) => {
                    *root = new;
                    scroll.push(Line::from(format!("[new session {}]", root.display())));
                }
                Err(e) => *status = format!("new session failed: {e}"),
            }
        }
        "/resume" => {
            let cwd = crate::session::load_config(root)
                .ok()
                .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            if args.is_empty() {
                let picker = resume_picker(&cwd);
                if picker.picker.items.is_empty() {
                    *status = "no sessions for this directory".into();
                } else {
                    *active_picker = Some(picker);
                }
            } else {
                match crate::session::find(Some(args.as_str()), &cwd) {
                    Ok(new) => {
                        *root = new;
                        scroll.push(Line::from(format!("[resumed {}]", root.display())));
                    }
                    Err(e) => *status = format!("resume failed: {e}"),
                }
            }
        }
        "/login" => {
            *status = "browser sign-in started; complete it in the browser".into();
            let tx2 = notice_tx.clone();
            tokio::spawn(async move {
                let msg = match crate::auth::login(
                    false,
                    crate::auth::DEFAULT_PORT,
                    true,
                    Duration::from_secs(600),
                )
                .await
                {
                    Ok((acct, first)) => format!(
                        "signed in as {}{}",
                        acct.get("email")
                            .and_then(Value::as_str)
                            .unwrap_or("ChatGPT account"),
                        if first { "" } else { " (updated sign-in)" }
                    ),
                    Err(e) => format!("sign-in failed: {e}"),
                };
                let _ = tx2.send(AgentMsg::Notice(msg));
            });
        }
        "/logout" => {
            let tx2 = notice_tx.clone();
            tokio::spawn(async move {
                let revoked = crate::auth::logout().await.unwrap_or(false);
                let store = crate::auth::Store::default();
                let msg = match store.lock().and_then(|_lock| {
                    store.write(&json!({"active":null,"accounts":{},"api_keys":{}}))
                }) {
                    Ok(_) => format!(
                        "removed Freehand credentials{}",
                        if revoked {
                            ""
                        } else {
                            " (server revocation unconfirmed)"
                        }
                    ),
                    Err(e) => format!("logout failed: {e}"),
                };
                let _ = tx2.send(AgentMsg::Notice(msg));
            });
            *status = "signing out…".into();
        }
        "/status" => {
            let cfg = crate::session::load_config(root)
                .ok()
                .unwrap_or_else(|| json!({}));
            scroll.push(Line::from(format!(
                "model: {}  provider: {}  root: {}",
                cfg.get("model").and_then(Value::as_str).unwrap_or(""),
                cfg.get("provider").and_then(Value::as_str).unwrap_or(""),
                root.display()
            )));
        }
        _ => {
            if let Some(expanded) = crate::commands::expand_custom(
                text,
                &std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            ) {
                return format!("submit:{expanded}");
            } else {
                *status = format!("unknown command {name}");
            }
        }
    }
    String::new()
}
