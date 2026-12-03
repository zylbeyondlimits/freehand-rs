use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

pub const MENU: &[(&str, &str)] = &[
    ("/diff", "show project changes since the session started"),
    (
        "/undo",
        "restore files changed by the last undoable session turn",
    ),
    ("/copy", "copy the last reply, code, or transcript"),
    ("/fork", "fork this session at the current state"),
    ("/context", "open the editable transcript in $EDITOR"),
    ("/thinking", "show or hide reasoning output"),
    ("/export", "export this session as Markdown or HTML"),
    ("/new", "start a new session"),
    ("/resume", "resume another session"),
    ("/rename", "rename this session"),
    ("/status", "show session status"),
    ("/quit", "leave Freehand"),
    ("/model", "choose a model"),
    ("/effort", "choose reasoning effort"),
    ("/usage", "show token usage and cost"),
    ("/login", "sign in or save API keys"),
    ("/logout", "remove saved credentials"),
    ("/mcp", "manage MCP servers"),
    ("/skills", "list skills"),
    ("/theme", "choose a color theme"),
    ("/vim", "toggle Vi input mode"),
    ("/mouse", "toggle mouse capture"),
    ("/help", "show help"),
];

pub fn split_unicode(input: &str) -> (String, String) {
    let mut it = input.trim().splitn(2, char::is_whitespace);
    let name = it.next().unwrap_or("").to_string();
    let args = it.next().unwrap_or("").trim().to_string();
    (name, args)
}

pub fn command_dirs(cwd: &Path) -> Vec<PathBuf> {
    vec![
        crate::fs_util::freehand_home().join("commands"),
        cwd.join(".freehand/commands"),
    ]
}

pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(),Some(c) if c.is_ascii_lowercase()||c.is_ascii_digit())
        && name.len() <= 40
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

pub fn load_commands(cwd: &Path) -> Vec<(String, String, PathBuf)> {
    let mut out = Vec::new();
    for dir in command_dirs(cwd) {
        if let Ok(rd) = fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) != Some("md") {
                    continue;
                }
                let name = p
                    .file_stem()
                    .and_then(|x| x.to_str())
                    .unwrap_or("")
                    .to_string();
                if !valid_name(&name) {
                    continue;
                }
                let body = fs::read_to_string(&p).unwrap_or_default();
                let desc = body
                    .lines()
                    .take_while(|l| !l.trim().is_empty())
                    .find_map(|l| {
                        l.strip_prefix("description:")
                            .map(str::trim)
                            .map(str::to_string)
                    })
                    .unwrap_or_default();
                out.push((name, desc, p));
            }
        }
    }
    out
}

pub fn skills_roots(cwd: &Path) -> Vec<PathBuf> {
    vec![
        crate::fs_util::freehand_home().join("skills"),
        cwd.join(".agents/skills"),
        cwd.join(".freehand/skills"),
    ]
}

pub fn skills_list(cwd: &Path) -> Vec<(String, String, PathBuf)> {
    let mut out = Vec::new();
    for root in skills_roots(cwd) {
        if let Ok(rd) = fs::read_dir(&root) {
            for e in rd.flatten() {
                let p = e.path().join("SKILL.md");
                if !p.is_file() {
                    continue;
                }
                let text = fs::read_to_string(&p).unwrap_or_default();
                let (mut name, mut desc) =
                    (e.file_name().to_string_lossy().into_owned(), String::new());
                if text.starts_with("---")
                    && let Some(end) = text[3..].find("\n---")
                {
                    for line in text[3..3 + end].lines() {
                        if let Some((k, v)) = line.split_once(':') {
                            if k.trim() == "name" {
                                name = v.trim().to_string()
                            }
                            if k.trim() == "description" {
                                desc = v.trim().to_string()
                            }
                        }
                    }
                }
                out.push((name, desc, p));
            }
        }
    }
    out
}

pub fn expand_custom(input: &str, cwd: &Path) -> Option<String> {
    let (name, args) = split_unicode(input);
    let name = name.strip_prefix('/')?.to_ascii_lowercase();
    if !valid_name(&name) {
        return None;
    }
    for (n, _, path) in load_commands(cwd) {
        if n == name {
            let body = fs::read_to_string(path).ok()?;
            let body = body.split("\n---").last().unwrap_or(&body).to_string();
            return Some(if body.contains("$ARGUMENTS") {
                body.replace("$ARGUMENTS", &args)
            } else if args.is_empty() {
                body
            } else {
                format!("{body}\n\n{args}")
            });
        }
    }
    for (n, _, path) in skills_list(cwd) {
        if n == name {
            let body = format!(
                "Use the `{n}` skill: read {} first and follow it.\n\n$ARGUMENTS",
                path.display()
            );
            return Some(if args.is_empty() {
                body.replace("\n\n$ARGUMENTS", "")
            } else {
                body.replace("$ARGUMENTS", &args)
            });
        }
    }
    let builtin = match name.as_str() {
        "init" => Some(
            "Look through this repository and write an AGENTS.md at its root for coding agents that work here: how to set it up, build, lint and run the tests (the exact commands), how the code is laid out, and the conventions and rules that matter here. Keep it short and specific to this repository. If there is an AGENTS.md already, improve it rather than starting over.\n\n$ARGUMENTS",
        ),
        "review" => Some(
            "Review my uncommitted changes (`git diff` and `git diff --staged`, and new files) as a careful reviewer would: bugs, missed cases, and anything that does not do what it seems to mean, most important first, each with the file and line. Do not change any file.\n\n$ARGUMENTS",
        ),
        _ => None,
    };
    builtin.map(|body| {
        if args.is_empty() {
            body.replace("\n\n$ARGUMENTS", "")
        } else {
            body.replace("$ARGUMENTS", &args)
        }
    })
}

pub fn builtins_json() -> Value {
    json!(
        MENU.iter()
            .map(|(n, d)| json!({"name":n,"description":d}))
            .collect::<Vec<_>>()
    )
}
