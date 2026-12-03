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
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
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
            LeaveAlternateScreen
        );
        old(info);
    }));
}

enum AgentMsg {
    Line(String),
    Done(Result<String, String>),
}

async fn run_turn(
    root: PathBuf,
    text: String,
    tx: tokio::sync::mpsc::UnboundedSender<AgentMsg>,
    cancel: CancellationToken,
    steer_inbox: crate::providers::SteerInbox,
) {
    let r = async {
        let cfg = crate::session::load_config(&root).map_err(|e| e.to_string())?;
        let (events, mut rx) = unbounded_channel::<Value>();
        let mut agent = crate::agent::Agent::new(&root, cfg, true, Some(events), cancel)
            .map_err(|e| e.to_string())?;
        agent.steer_inbox = steer_inbox;
        agent.append_user(&text);
        agent.transcript.save(false).map_err(|e| e.to_string())?;
        let tx_events = tx.clone();
        let forward = tokio::spawn(async move {
            while let Some(v) = rx.recv().await {
                let line = match v.get("type").and_then(Value::as_str) {
                    Some("text") => v
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    Some("reasoning") => v
                        .get("delta")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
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
                    let _ = tx_events.send(AgentMsg::Line(line));
                }
            }
        });
        let result = agent.run(None).await.map_err(|e| e.to_string());
        crate::session::update_meta(&root, &agent).ok();
        let _ = crate::snapshots::finish_for(&root);
        forward.abort();
        result
    }
    .await;
    let _ = tx.send(AgentMsg::Done(r));
}

fn open_editor(path: &Path) -> Result<()> {
    let editor = std::env::var("EDITOR").unwrap_or_else(|_| {
        if cfg!(target_os = "macos") {
            "open -W -t".into()
        } else {
            "vi".into()
        }
    });
    let parts = shell_words::split(&editor).unwrap_or_else(|_| vec![editor.clone()]);
    if let Some((cmd, args)) = parts.split_first() {
        let status = std::process::Command::new(cmd)
            .args(args)
            .arg(path)
            .status()?;
        if !status.success() {
            anyhow::bail!("editor exited with {status}")
        }
    }
    Ok(())
}

pub async fn run_interactive(root: &Path, mouse: bool) -> Result<()> {
    install_panic_hook();
    let mut guard = TerminalGuard::new(mouse)?;
    let theme = theme::detect_nonblocking();
    let mut events = EventStream::new();
    let mut input = Input::default();
    let mut scroll = Scrollback::new(20_000);
    let mut running = false;
    let mut cancel = CancellationToken::new();
    let (tx, mut rx): (_, UnboundedReceiver<AgentMsg>) = unbounded_channel();
    let steer_inbox: crate::providers::SteerInbox = Arc::new(Mutex::new(VecDeque::new()));
    let mut status = "ready".to_string();
    scroll.push(Line::from(
        "Freehand — type a message. /help lists commands; Ctrl-C or Esc cancels a running turn.",
    ));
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
            let height = chunks[0].height as usize;
            let total = scroll.lines.len();
            let end = total.saturating_sub(scroll.scroll);
            let start = end.saturating_sub(height);
            let visible: Vec<Line> = scroll
                .lines
                .iter()
                .skip(start)
                .take(height)
                .cloned()
                .collect();
            let p = Paragraph::new(visible)
                .block(Block::default().borders(Borders::NONE))
                .wrap(Wrap { trim: false });
            f.render_widget(p, chunks[0]);
            let inp = Paragraph::new(input.text.as_str())
                .block(Block::default().borders(Borders::ALL).title("message"));
            f.render_widget(inp, chunks[1]);
            let st = Paragraph::new(status.as_str())
                .style(ratatui::style::Style::default().fg(theme.muted));
            f.render_widget(st, chunks[2]);
            let before_cursor = &input.text[..input.cursor.min(input.text.len())];
            let x = chunks[1].x + 1 + unicode_width::UnicodeWidthStr::width(before_cursor) as u16;
            f.set_cursor_position((x.min(chunks[1].right().saturating_sub(1)), chunks[1].y + 1));
        })?;
        tokio::select! {
            Some(Ok(ev)) = events.next() => {
                match ev {
                    Event::Key(KeyEvent { code, modifiers, .. }) => {
                        match (code, modifiers) {
                            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                                if running { cancel.cancel(); status = "cancelling…".into(); } else { break; }
                            }
                            (KeyCode::Esc, _) if running => { cancel.cancel(); status = "cancelling…".into(); }
                            (KeyCode::Enter, _) => {
                                if let Some(text) = input.submit() {
                                    if text.starts_with('/') {
                                        let handled = handle_command(&text, root, &mut scroll, &mut status).await;
                                        if handled == "quit" { break; }
                                    } else if let Some(cmd) = text.strip_prefix('!') {
                                        let out = run_bang(cmd, root).await;
                                        scroll.push(Line::from(out));
                                    } else if !running {
                                        running = true; cancel = CancellationToken::new();
                                        status = "working…".into();
                                        let tx2 = tx.clone(); let r = root.to_path_buf(); let c = cancel.clone();
                                        let inbox = steer_inbox.clone();
                                        tokio::spawn(run_turn(r, text, tx2, c, inbox));
                                    } else {
                                        if let Ok(mut q) = steer_inbox.lock() { q.push_back((text.clone(), vec![])); }
                                        scroll.push(Line::from("[steering input queued]"));
                                    }
                                }
                            }
                            (KeyCode::Char('g'), m) if m.contains(KeyModifiers::CONTROL) => {
                                guard.restore();
                                let path = root.join("transcript.json");
                                let _ = open_editor(&path);
                                enable_raw_mode()?;
                                execute!(io::stdout(), EnterAlternateScreen)?;
                            }
                            (KeyCode::Char('/'), _) if input.text.is_empty() => { input.insert('/'); }
                            (KeyCode::Char(c), _) => input.insert(c),
                            (KeyCode::Backspace, _) => input.backspace(),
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
                        for c in text.chars() { input.insert(c); }
                    }
                    Event::Resize(_, _) => {}
                    _ => {}
                }
            }
            Some(msg) = rx.recv() => {
                match msg {
                    AgentMsg::Line(line) => {
                        for l in super::markdown::render_markdown(&line, guard.terminal.size()?.width.saturating_sub(2) as usize) { scroll.push(l); }
                    }
                    AgentMsg::Done(result) => {
                        running = false;
                        match result {
                            Ok(reply) => { status = "ready".into(); if !reply.trim().is_empty() { for l in super::markdown::render_markdown(&reply, guard.terminal.size()?.width.saturating_sub(2) as usize) { scroll.push(l); } } }
                            Err(e) => { status = format!("error: {e}"); scroll.push(Line::from(format!("[error] {e}"))); }
                        }
                    }
                }
            }
            // A slow spinner/status tick is the only timer; idle consumes no redraw frames.
            _ = tokio::time::sleep(Duration::from_millis(250)), if running => {}
        }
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
    match crate::bash::execute(
        cmd,
        120,
        &cwd,
        &std::env::temp_dir().join("freehand-bang.out"),
        env,
        None,
    ) {
        Ok(o) => format!("{}[exit {}]", o.output, o.exit_code),
        Err(e) => format!("[shell error] {e}"),
    }
}

async fn handle_command(
    text: &str,
    root: &Path,
    scroll: &mut Scrollback,
    status: &mut String,
) -> &'static str {
    let (name, args) = crate::commands::split_unicode(text);
    match name.as_str() {
        "/quit" | "/exit" => return "quit",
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
                scroll
                    .lines
                    .last()
                    .map(|l| {
                        l.spans
                            .iter()
                            .map(|s| s.content.as_ref())
                            .collect::<String>()
                    })
                    .unwrap_or_default()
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
            let done = crate::session::load_config(root)
                .ok()
                .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
                .and_then(|w| {
                    crate::snapshots::Snapshots::new(root, Path::new(&w))
                        .ok()?
                        .undo()
                        .ok()
                })
                .unwrap_or(false);
            *status = if done {
                "undo applied".into()
            } else {
                "nothing to undo".into()
            };
        }
        "/export" => {
            match crate::export::export(root, if args == "html" { "html" } else { "md" }, None) {
                Ok(p) => *status = format!("exported {}", p.display()),
                Err(e) => *status = format!("export failed: {e}"),
            }
        }
        "/context" => {
            *status = "press Ctrl-G to edit context in $EDITOR".into();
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
                scroll.push(Line::from(format!(
                    "[custom command expanded: {}]",
                    expanded.lines().next().unwrap_or("")
                )));
            } else {
                *status = format!("unknown command {name}");
            }
        }
    }
    ""
}
