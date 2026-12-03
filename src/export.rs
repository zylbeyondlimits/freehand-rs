use anyhow::Result;
use serde_json::Value;
use std::path::{Path, PathBuf};

pub struct Message {
    pub role: String,
    pub text: String,
    pub turn: usize,
}

pub fn collect(items: &[Value]) -> Vec<Message> {
    let mut out = Vec::new();
    let mut turn = 0usize;
    for it in items {
        match it.get("type").and_then(Value::as_str) {
            Some("function_call") => {
                turn += 1;
                out.push(Message {
                    role: "tool".into(),
                    text: format!(
                        "`bash`: {}",
                        it.get("arguments").and_then(Value::as_str).unwrap_or("{}")
                    ),
                    turn,
                })
            }
            Some("function_call_output") => out.push(Message {
                role: "tool-result".into(),
                text: it
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                turn,
            }),
            _ => {
                let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
                let text = crate::providers::plain(it.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() {
                    out.push(Message {
                        role: role.into(),
                        text,
                        turn,
                    })
                }
            }
        }
    }
    out
}

pub fn markdown(items: &[Value], title: &str) -> String {
    let mut out = format!("# {title}\n\n");
    for m in collect(items) {
        let label = match m.role.as_str() {
            "assistant" => "Assistant",
            "tool" => "Tool call",
            "tool-result" => "Tool result",
            _ => "User",
        };
        out += &format!("## {label}\n\n{}\n\n", m.text);
    }
    out
}

pub fn html(items: &[Value], title: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
    };
    let mut body = String::new();
    for m in collect(items) {
        body += &format!(
            "<section class=\"{}\"><h2>{}</h2><pre>{}</pre></section>",
            esc(&m.role),
            esc(&m.role),
            esc(&m.text)
        );
    }
    format!(
        "<!doctype html><meta charset=utf-8><title>{}</title><style>body{{font-family:-apple-system,sans-serif;max-width:900px;margin:2em auto}}pre{{white-space:pre-wrap;background:#f6f6f6;padding:1em;border-radius:8px}}.user pre{{background:#eef5ff}}</style><h1>{}</h1>{body}",
        esc(title),
        esc(title)
    )
}

pub fn export(root: &Path, format: &str, output: Option<PathBuf>) -> Result<PathBuf> {
    let raw = std::fs::read(root.join("transcript.json"))?;
    let items = crate::transcript::Transcript::parse_items(&raw)?;
    let title = fs_read_title(root);
    let (ext, text) = if format == "html" {
        ("html", html(&items, &title))
    } else {
        ("md", markdown(&items, &title))
    };
    let path = output.unwrap_or_else(|| {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(format!(
                "freehand-{}.{}",
                root.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("session"),
                ext
            ))
    });
    crate::fs_util::atomic_write_text(&path, &text)?;
    Ok(path)
}

fn fs_read_title(root: &Path) -> String {
    crate::fs_util::read_json(&root.join("session.json"))
        .ok()
        .flatten()
        .and_then(|v| v.get("title").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "Freehand session".into())
}
