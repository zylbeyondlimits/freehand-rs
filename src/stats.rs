use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;

fn empty() -> Value {
    json!({"sessions":0,"input_tokens":0,"cached_tokens":0,"cache_write_tokens":0,"output_tokens":0,"cost_usd":0.0})
}

pub fn freehand_stats() -> Value {
    let mut total = empty();
    for info in crate::session::list_fast() {
        total["sessions"] = json!(total["sessions"].as_u64().unwrap_or(0) + 1);
        if let Some(u) = info.get("usage") {
            for (jk, uk) in [
                ("input_tokens", "input_tokens"),
                ("cached_tokens", "cached_tokens"),
                ("cache_write_tokens", "cache_write_tokens"),
                ("output_tokens", "output_tokens"),
            ] {
                total[jk] = json!(
                    total[jk].as_u64().unwrap_or(0)
                        + u.get(uk).and_then(Value::as_u64).unwrap_or(0)
                );
            }
            total["cost_usd"] = json!(
                total["cost_usd"].as_f64().unwrap_or(0.0)
                    + u.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)
            );
        }
    }
    total
}

fn add_file_tokens(total: &mut Value, input: u64, cached: u64, output: u64) {
    total["sessions"] = json!(total["sessions"].as_u64().unwrap_or(0) + 1);
    total["input_tokens"] = json!(total["input_tokens"].as_u64().unwrap_or(0) + input);
    total["cached_tokens"] = json!(total["cached_tokens"].as_u64().unwrap_or(0) + cached);
    total["output_tokens"] = json!(total["output_tokens"].as_u64().unwrap_or(0) + output);
}

pub fn codex_stats() -> Value {
    let mut total = empty();
    let Some(home) = dirs::home_dir() else {
        return total;
    };
    for pattern in [home
        .join(".codex/sessions/**/*.jsonl")
        .to_string_lossy()
        .into_owned()]
    {
        for path in glob::glob(&pattern).into_iter().flatten().flatten() {
            let Ok(text) = fs::read_to_string(path) else {
                continue;
            };
            let mut last = None;
            for line in text.lines() {
                if let Ok(v) = serde_json::from_str::<Value>(line)
                    && v.get("type").and_then(Value::as_str) == Some("token_count")
                {
                    last = Some(v)
                }
            }
            if let Some(v) = last {
                let usage = v
                    .get("info")
                    .and_then(|i| i.get("total_token_usage"))
                    .cloned()
                    .unwrap_or(v);
                add_file_tokens(
                    &mut total,
                    usage
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    usage
                        .get("cached_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    usage
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                );
            }
        }
    }
    total
}

pub fn claude_stats() -> Value {
    let mut total = empty();
    let mut seen = HashSet::new();
    let Some(home) = dirs::home_dir() else {
        return total;
    };
    for path in glob::glob(&home.join(".claude/projects/*/*.jsonl").to_string_lossy())
        .into_iter()
        .flatten()
        .flatten()
    {
        let Ok(text) = fs::read_to_string(path) else {
            continue;
        };
        for line in text.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if v.get("type").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            let msg = v.get("message").cloned().unwrap_or(v.clone());
            let id = format!(
                "{}:{}",
                msg.get("id").and_then(Value::as_str).unwrap_or(""),
                v.get("requestId").and_then(Value::as_str).unwrap_or("")
            );
            if !seen.insert(id) {
                continue;
            }
            if let Some(u) = msg.get("usage") {
                add_file_tokens(
                    &mut total,
                    u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                    u.get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                );
            }
        }
    }
    total
}

pub fn report() -> Value {
    json!({"freehand":freehand_stats(),"codex":codex_stats(),"claude_code":claude_stats()})
}

pub fn format_report(v: &Value) -> String {
    let mut out = String::new();
    for (name, label) in [
        ("freehand", "Freehand"),
        ("codex", "Codex"),
        ("claude_code", "Claude Code"),
    ] {
        let t = v.get(name).cloned().unwrap_or_else(empty);
        out += &format!(
            "{label}: {} sessions, input {} (cached {}), output {}",
            t.get("sessions").and_then(Value::as_u64).unwrap_or(0),
            t.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
            t.get("cached_tokens").and_then(Value::as_u64).unwrap_or(0),
            t.get("output_tokens").and_then(Value::as_u64).unwrap_or(0)
        );
        if name == "freehand" {
            out += &format!(
                ", cost ${:.4}",
                t.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)
            )
        }
        out.push('\n');
    }
    out
}
