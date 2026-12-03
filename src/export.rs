use anyhow::Result;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub struct Message {
    pub role: String,
    pub text: String,
    pub turn: usize,
    pub images: Vec<(usize, String)>,
}

fn image_urls(content: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for part in content.as_array().cloned().unwrap_or_default() {
        match part.get("type").and_then(Value::as_str) {
            Some("input_image") => {
                if let Some(u) = part.get("image_url").and_then(Value::as_str) {
                    out.push(u.to_string());
                }
            }
            Some("image_url") => {
                if let Some(u) = part
                    .get("image_url")
                    .and_then(|x| x.get("url"))
                    .and_then(Value::as_str)
                {
                    out.push(u.to_string());
                }
            }
            Some("image") => {
                let source = part.get("source").cloned().unwrap_or_else(|| json!({}));
                let media = source
                    .get("media_type")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png");
                let data = source.get("data").and_then(Value::as_str).unwrap_or("");
                if !data.is_empty() {
                    out.push(format!("data:{media};base64,{data}"));
                }
            }
            _ => {}
        }
    }
    out
}

pub fn collect(items: &[Value]) -> Vec<Message> {
    let mut out = Vec::new();
    let mut turn = 0usize;
    let mut next_image = 1usize;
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
                    images: vec![],
                })
            }
            Some("function_call_output") => {
                let embedded = it
                    .get("output")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let text = full_output_path(&embedded)
                    .and_then(|p| bash_output_capped(&p).ok())
                    .unwrap_or(embedded);
                out.push(Message {
                    role: "tool-result".into(),
                    text,
                    turn,
                    images: vec![],
                })
            }
            _ => {
                let role = it.get("role").and_then(Value::as_str).unwrap_or("user");
                let content = it.get("content").cloned().unwrap_or(Value::Null);
                // Native Anthropic and Chat Completions tool items render the same way as
                // Responses-native calls instead of vanishing from the export.
                if role == "assistant"
                    && let Some(arr) = content.as_array()
                {
                    for b in arr {
                        if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                            turn += 1;
                            out.push(Message {
                                role: "tool".into(),
                                text: format!(
                                    "`{}`: {}",
                                    b.get("name").and_then(Value::as_str).unwrap_or("bash"),
                                    b.get("input")
                                        .and_then(|i| i.get("command"))
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                ),
                                turn,
                                images: vec![],
                            });
                        }
                    }
                }
                if role == "assistant"
                    && let Some(calls) = it.get("tool_calls").and_then(Value::as_array)
                {
                    for c in calls {
                        turn += 1;
                        out.push(Message {
                            role: "tool".into(),
                            text: format!(
                                "`bash`: {}",
                                c.pointer("/function/arguments")
                                    .and_then(Value::as_str)
                                    .unwrap_or("{}")
                            ),
                            turn,
                            images: vec![],
                        });
                    }
                }
                if role == "user"
                    && let Some(arr) = content.as_array()
                {
                    for b in arr {
                        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                            let embedded = b
                                .get("content")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let text = full_output_path(&embedded)
                                .and_then(|p| bash_output_capped(&p).ok())
                                .unwrap_or(embedded);
                            out.push(Message {
                                role: "tool-result".into(),
                                text,
                                turn,
                                images: vec![],
                            });
                        }
                    }
                }
                if role == "tool" {
                    let embedded = crate::providers::plain(&content);
                    let text = full_output_path(&embedded)
                        .and_then(|p| bash_output_capped(&p).ok())
                        .unwrap_or(embedded);
                    out.push(Message {
                        role: "tool-result".into(),
                        text,
                        turn,
                        images: vec![],
                    });
                    continue;
                }
                let text = crate::providers::plain(it.get("content").unwrap_or(&Value::Null));
                let image_list = image_urls(it.get("content").unwrap_or(&Value::Null));
                if !text.is_empty() || !image_list.is_empty() {
                    let images = image_list
                        .into_iter()
                        .map(|url| {
                            let id = next_image;
                            next_image += 1;
                            (id, url)
                        })
                        .collect();
                    out.push(Message {
                        role: role.into(),
                        text,
                        turn,
                        images,
                    })
                }
            }
        }
    }
    out
}

fn full_output_path(text: &str) -> Option<PathBuf> {
    let marker = "; full output: ";
    let start = text.find(marker)? + marker.len();
    let end = text[start..].find(']')? + start;
    Some(PathBuf::from(text[start..end].trim()))
}

/// Read at most 32 KiB from each end of a bash output capture. Export must never read a multi-hundred-megabyte
/// output file into memory; vanished files and invalid UTF-8 are non-fatal.
pub fn bash_output_capped(path: &Path) -> std::io::Result<String> {
    let raw = crate::bash::read_bounded_head_tail(path, 32 * 1024)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
    let text = String::from_utf8_lossy(&raw).replace('\0', "");
    Ok(text
        .split_once('\n')
        .map(|(_, rest)| rest)
        .unwrap_or("")
        .to_string())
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
        for (n, _) in &m.images {
            out += &format!("[Image #{n}]\n\n");
        }
    }
    out
}

pub fn html(items: &[Value], title: &str) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let mut body = String::new();
    for m in collect(items) {
        body += &format!(
            "<section class=\"{}\"><h2>{}</h2><pre>{}</pre></section>",
            esc(&m.role),
            esc(&m.role),
            esc(&m.text)
        );
        for (n, url) in &m.images {
            body += &format!("<img class=att alt=\"Image #{n}\" src=\"{}\">", esc(url));
        }
    }
    format!(
        "<!doctype html><meta charset=utf-8><title>{}</title><style>body{{font-family:-apple-system,sans-serif;max-width:900px;margin:2em auto}}pre{{white-space:pre-wrap;background:#f6f6f6;padding:1em;border-radius:8px}}.att{{max-width:100%;border-radius:8px;margin:.5em 0}}.user pre{{background:#eef5ff}}</style><h1>{}</h1>{body}",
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

pub fn store_image(root: &Path, mime: &str, bytes: &[u8]) -> Result<PathBuf> {
    let folder = root.join("images");
    std::fs::create_dir_all(&folder)?;
    let ext = match mime {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        _ => ".bin",
    };
    let n = std::fs::read_dir(&folder).map(|rd| rd.count()).unwrap_or(0) + 1;
    let path = folder.join(format!("{n:04}{ext}"));
    crate::fs_util::atomic_write_bytes(&path, bytes, None)?;
    Ok(path)
}

fn fs_read_title(root: &Path) -> String {
    crate::fs_util::read_json(&root.join("session.json"))
        .ok()
        .flatten()
        .and_then(|v| v.get("title").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "Freehand session".into())
}
