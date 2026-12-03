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
                let read = u
                    .get("cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let created = u
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                add_file_tokens(
                    &mut total,
                    u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0) + read + created,
                    read,
                    u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                );
            }
        }
    }
    total
}

#[derive(Default, Clone)]
struct Totals {
    sessions: std::collections::HashSet<String>,
    calls: u64,
    input: u64,
    cached: u64,
    written: u64,
    output: u64,
    cost: f64,
    unpriced: u64,
}

#[allow(clippy::too_many_arguments)]
fn add_total(
    t: &mut Totals,
    sid: String,
    model: Option<&str>,
    calls: u64,
    input: u64,
    cached: u64,
    written: u64,
    output: u64,
    cost: Option<f64>,
) {
    t.sessions.insert(sid);
    t.calls += calls;
    t.input += input;
    t.cached += cached;
    t.written += written;
    t.output += output;
    let cost = cost.or_else(|| {
        crate::meter::pricing_for(model.unwrap_or(""), None)
            .map(|p| crate::meter::cost_for(&p, input, cached, written, output))
    });
    if let Some(c) = cost {
        t.cost += c
    } else {
        t.unpriced += input
    }
}

fn merge_total(dst: &mut Totals, src: Totals) {
    dst.sessions.extend(src.sessions);
    dst.calls += src.calls;
    dst.input += src.input;
    dst.cached += src.cached;
    dst.written += src.written;
    dst.output += src.output;
    dst.cost += src.cost;
    dst.unpriced += src.unpriced;
}

fn within_days_rfc3339(s: Option<&str>, days: f64) -> bool {
    let Some(s) = s else { return true };
    let Ok(ts) = chrono::DateTime::parse_from_rfc3339(s) else {
        return true;
    };
    ts.timestamp() as f64 >= (chrono::Utc::now().timestamp() as f64 - days * 86400.0)
}

fn collect_grouped(days: f64) -> std::collections::BTreeMap<String, Totals> {
    let mut by: std::collections::BTreeMap<String, Totals> = std::collections::BTreeMap::new();
    let now = chrono::Utc::now().timestamp() as f64;
    for info in crate::session::list_fast() {
        let path = info.get("path").and_then(Value::as_str).unwrap_or("");
        let root = std::path::PathBuf::from(path);
        let cfg = crate::fs_util::read_json(&root.join("config.json"))
            .ok()
            .flatten()
            .unwrap_or_else(|| json!({}));
        let model = cfg
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let sid = info
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(path)
            .to_string();
        let key = format!("Freehand|{model}");
        // Python 0.1.0 sessions record every model call in log/journal.jsonl; those
        // per-call entries are the authoritative source and carry their own timestamps.
        let mut journaled = false;
        if let Ok(text) = fs::read_to_string(root.join("log/journal.jsonl")) {
            for line in text.lines() {
                let Ok(ev) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if ev.get("kind").and_then(Value::as_str) != Some("model_call") {
                    continue;
                }
                let ts = ev.get("ts").and_then(Value::as_f64).unwrap_or(now);
                if ts < now - days * 86400.0 {
                    continue;
                }
                journaled = true;
                let emodel = ev
                    .get("request_model")
                    .or_else(|| ev.get("model"))
                    .and_then(Value::as_str)
                    .unwrap_or(&model)
                    .to_string();
                let input = ev.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                let cached = ev.get("cached_tokens").and_then(Value::as_u64).unwrap_or(0);
                let written = ev
                    .get("cache_write_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output = ev.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                // cost_usd is null for unpriced models; recompute from the price table when possible.
                let cost = match ev.get("cost_usd") {
                    Some(Value::Null) | None => crate::meter::pricing_for(&emodel, None)
                        .map(|p| crate::meter::cost_for(&p, input, cached, written, output)),
                    Some(v) => v.as_f64(),
                };
                add_total(
                    by.entry(format!("Freehand|{emodel}")).or_default(),
                    sid.clone(),
                    Some(&emodel),
                    1,
                    input,
                    cached,
                    written,
                    output,
                    cost,
                );
            }
        }
        if journaled {
            continue;
        }
        // Rust sessions (and 0.1.0 sessions without a journal) fall back to aggregate usage.
        if !within_days_rfc3339(
            info.get("updated")
                .and_then(Value::as_str)
                .or_else(|| info.get("created").and_then(Value::as_str)),
            days,
        ) {
            continue;
        }
        let u = info.get("usage").cloned().unwrap_or_else(|| json!({}));
        let calls = u.get("model_calls").and_then(Value::as_u64).unwrap_or(0);
        if calls == 0 {
            continue;
        }
        add_total(
            by.entry(key).or_default(),
            sid,
            Some(&model),
            calls,
            u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
            u.get("cached_tokens").and_then(Value::as_u64).unwrap_or(0),
            u.get("cache_write_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
            u.get("cost_usd").and_then(Value::as_f64),
        );
    }
    if let Some(home) = dirs::home_dir() {
        let cutoff = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs_f64(days * 86400.0));
        for path in glob::glob(
            &home
                .join(".codex/sessions/**/rollout-*.jsonl")
                .to_string_lossy(),
        )
        .into_iter()
        .flatten()
        .flatten()
        {
            if cutoff.is_some_and(|c| {
                path.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .is_some_and(|m| m < c)
            }) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let (mut model, mut total, mut calls) = (None, None, 0u64);
            for line in text.lines() {
                let Ok(ev) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let payload = ev.get("payload").cloned().unwrap_or_else(|| json!({}));
                if ev.get("type").and_then(Value::as_str) == Some("turn_context") {
                    model = payload
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                if payload.get("type").and_then(Value::as_str) == Some("token_count") {
                    calls += 1;
                    total = payload
                        .get("info")
                        .and_then(|i| i.get("total_token_usage"))
                        .cloned()
                        .or(total);
                }
            }
            if let Some(u) = total {
                let m = model.as_deref().unwrap_or("unknown");
                add_total(
                    by.entry(format!("Codex|{m}")).or_default(),
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    Some(m),
                    calls,
                    u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                    u.get("cached_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    u.get("cache_write_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                    None,
                );
            }
        }
        for path in glob::glob(&home.join(".claude/projects/*/*.jsonl").to_string_lossy())
            .into_iter()
            .flatten()
            .flatten()
        {
            if cutoff.is_some_and(|c| {
                path.metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .is_some_and(|m| m < c)
            }) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let mut seen = HashSet::new();
            for line in text.lines() {
                let Ok(ev) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let msg = ev.get("message").cloned().unwrap_or_else(|| json!({}));
                let Some(u) = msg.get("usage") else { continue };
                if ev.get("type").and_then(Value::as_str) != Some("assistant") {
                    continue;
                }
                let key = (
                    msg.get("id").cloned().unwrap_or(Value::Null),
                    ev.get("requestId").cloned().unwrap_or(Value::Null),
                );
                if !seen.insert(key) {
                    continue;
                }
                let m = msg
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                let read = u
                    .get("cache_read_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let written = u
                    .get("cache_creation_input_tokens")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                add_total(
                    by.entry(format!("Claude Code|{m}")).or_default(),
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    Some(m),
                    1,
                    u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0) + read + written,
                    read,
                    written,
                    u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                    None,
                );
            }
        }
    }
    by
}

pub fn filtered_report(days: f64, by_model: bool) -> Value {
    let mut groups: std::collections::BTreeMap<String, Totals> = std::collections::BTreeMap::new();
    for (key, t) in collect_grouped(days) {
        let (tool, model) = key.split_once('|').unwrap_or((key.as_str(), ""));
        let name = if by_model {
            format!("{tool} · {model}")
        } else {
            tool.to_string()
        };
        merge_total(groups.entry(name).or_default(), t);
    }
    let obj=groups.into_iter().map(|(name,t)| (name,json!({"sessions":t.sessions.len(),"calls":t.calls,"input_tokens":t.input,"cached_tokens":t.cached,"cache_write_tokens":t.written,"output_tokens":t.output,"cost_usd":t.cost,"unpriced_input_tokens":t.unpriced}))).collect::<serde_json::Map<_,_>>();
    json!({"days":days,"by_model":by_model,"groups":obj})
}

pub fn format_filtered_report(v: &Value) -> String {
    let mut out =
        String::from("              sessions   calls     input  cached    output  est. cost\n");
    let mut rows = v
        .get("groups")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect::<Vec<_>>();
    rows.sort_by_key(|(_, t)| {
        std::cmp::Reverse(t.get("input_tokens").and_then(Value::as_u64).unwrap_or(0))
    });
    for (name, t) in rows {
        let input = t.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cached = t.get("cached_tokens").and_then(Value::as_u64).unwrap_or(0);
        let pct = if input > 0 {
            format!("{:.0}%", 100.0 * cached as f64 / input as f64)
        } else {
            "-".into()
        };
        let mut cost = format!(
            "${:.2}",
            t.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)
        );
        if t.get("unpriced_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
        {
            cost.push_str(" + unpriced")
        }
        out += &format!(
            "{name:14}  {:>8}  {:>6}  {:>7.2}M  {pct:>6}  {:>7.3}M  {cost}\n",
            t.get("sessions").and_then(Value::as_u64).unwrap_or(0),
            t.get("calls").and_then(Value::as_u64).unwrap_or(0),
            input as f64 / 1e6,
            t.get("output_tokens").and_then(Value::as_u64).unwrap_or(0) as f64 / 1e6
        );
    }
    out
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
