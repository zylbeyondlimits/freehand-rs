use crate::fs_util::{self, FileLock};
use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const RESPONSES: &str = "openai-responses";
pub const ANTHROPIC: &str = "anthropic";
pub const CHAT: &str = "openai-chat";
pub const DEFAULT_MODEL: &str = "gpt-6.1-sol";
pub const DEFAULT_CATALOG_URL: &str = "https://models.dev/api.json";

pub fn obj(pairs: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Object(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}

pub fn object_value() -> Map<String, Value> {
    Map::new()
}

pub fn settings_path() -> PathBuf {
    fs_util::freehand_home().join("config.json")
}

pub fn read_settings() -> Result<Value> {
    let path = settings_path();
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(json!({})),
        Err(e) => return Err(e).with_context(|| format!("{} cannot be read", path.display())),
    };
    let data: Value = serde_json::from_str(&text).with_context(|| {
        format!(
            "{} is not valid JSON. Fix it, or move the file away to start from the defaults.",
            path.display()
        )
    })?;
    if !data.is_object() {
        bail!(
            "{} must hold a JSON object ({{...}}). Fix it, or move the file away to start from the defaults.",
            path.display()
        );
    }
    crate::compaction::validate(data.get("compaction"))?;
    Ok(data)
}

pub fn load_settings() -> Value {
    read_settings().unwrap_or_else(|_| json!({}))
}

pub fn write_settings(data: &Value) -> Result<()> {
    fs_util::atomic_write_json(&settings_path(), data)?;
    Ok(())
}

pub fn settings_lock() -> Result<FileLock> {
    FileLock::lock(&fs_util::freehand_home().join("config.lock"))
}

pub fn save_setting(key: &str, value: Value) -> Result<()> {
    let _lock = settings_lock()?;
    let mut data = read_settings()?;
    if let Some(map) = data.as_object_mut() {
        map.insert(key.to_string(), value);
    }
    write_settings(&data)
}

pub fn services() -> BTreeMap<&'static str, Value> {
    let mut out = BTreeMap::new();
    let mut add = |name: &'static str,
                   label: &str,
                   provider: &str,
                   env: &str,
                   base: Option<&str>,
                   model: Option<&str>| {
        let mut v = object_value();
        v.insert("label".into(), json!(label));
        v.insert("provider".into(), json!(provider));
        v.insert("api_key_env".into(), json!(env));
        if let Some(base) = base {
            v.insert("api_base".into(), json!(base));
        }
        if let Some(model) = model {
            v.insert("model".into(), json!(model));
        }
        out.insert(name, Value::Object(v));
    };
    add("openai", "OpenAI", RESPONSES, "OPENAI_API_KEY", None, None);
    add(
        "anthropic",
        "Anthropic",
        ANTHROPIC,
        "ANTHROPIC_API_KEY",
        None,
        None,
    );
    add(
        "openrouter",
        "OpenRouter",
        CHAT,
        "OPENROUTER_API_KEY",
        Some("https://openrouter.ai/api/v1"),
        Some("anthropic/claude-opus-5.5"),
    );
    add(
        "gemini",
        "Google Gemini",
        CHAT,
        "GEMINI_API_KEY",
        Some("https://generativelanguage.googleapis.com/v1beta/openai"),
        Some("gemini-4-neon"),
    );
    add(
        "deepseek",
        "DeepSeek",
        CHAT,
        "DEEPSEEK_API_KEY",
        Some("https://api.deepseek.com/v1"),
        Some("deepseek-v4-pro"),
    );
    add(
        "kimi",
        "Moonshot Kimi",
        CHAT,
        "MOONSHOT_API_KEY",
        Some("https://api.moonshot.ai/v1"),
        Some("kimi-k3.1-pro"),
    );
    add(
        "kimi-cn",
        "Moonshot Kimi (CN)",
        CHAT,
        "MOONSHOT_API_KEY",
        Some("https://api.moonshot.cn/v1"),
        Some("kimi-k3.1-pro"),
    );
    add(
        "qwen",
        "Alibaba Qwen",
        CHAT,
        "DASHSCOPE_API_KEY",
        Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1"),
        Some("qwen3.8-max"),
    );
    add(
        "qwen-cn",
        "Alibaba Qwen (CN)",
        CHAT,
        "DASHSCOPE_API_KEY",
        Some("https://dashscope.aliyuncs.com/compatible-mode/v1"),
        Some("qwen3.8-max"),
    );
    add(
        "zai",
        "Z.ai GLM",
        CHAT,
        "ZAI_API_KEY",
        Some("https://api.z.ai/api/paas/v4"),
        Some("glm-5.3"),
    );
    add(
        "zhipu",
        "Zhipu GLM (CN)",
        CHAT,
        "ZHIPU_API_KEY",
        Some("https://open.bigmodel.cn/api/paas/v4"),
        Some("glm-5.3"),
    );
    add(
        "minimax",
        "MiniMax",
        CHAT,
        "MINIMAX_API_KEY",
        Some("https://api.minimax.io/v1"),
        Some("MiniMax-M3"),
    );
    add(
        "minimax-cn",
        "MiniMax (CN)",
        CHAT,
        "MINIMAX_API_KEY",
        Some("https://api.minimax.cn/v1"),
        Some("MiniMax-M3"),
    );
    add(
        "xai",
        "xAI",
        CHAT,
        "XAI_API_KEY",
        Some("https://api.x.ai/v1"),
        Some("grok-4.7"),
    );
    add(
        "groq",
        "Groq",
        CHAT,
        "GROQ_API_KEY",
        Some("https://api.groq.com/openai/v1"),
        Some("openai/gpt-oss-120b"),
    );
    add(
        "mistral",
        "Mistral",
        CHAT,
        "MISTRAL_API_KEY",
        Some("https://api.mistral.ai/v1"),
        Some("mistral-large-4"),
    );
    out
}

pub fn default_config() -> Value {
    json!({
        "model": DEFAULT_MODEL,
        "api_base": "https://api.openai.com/v1",
        "provider": RESPONSES,
        "api_key_env": "OPENAI_API_KEY",
        "auth": "auto",
        "stream": true,
        "prompt_cache_key": true,
        "reasoning_effort": "high",
        "reasoning_summary": null,
        "progress_updates": false,
        "max_output_tokens": null,
        "parallel_tool_calls": true,
        "keep_reasoning_items": true,
        "compaction": {"enabled": false, "threshold_tokens": null, "reserve_tokens": 16384, "keep_recent_tokens": 20000},
        "workdir": "/app",
        "bash_timeout_s": 120,
        "tool_output_max_chars": 40000,
        "image_max_bytes": 4000000,
        "status_line": true,
        "max_turns": 1000,
        "max_cost_usd": null,
        "pricing_per_token": null,
        "context_window": null,
        "shell_environment_policy": null,
        "send_reasoning": "auto",
        "request_extra": null,
        "accounts": null,
        "retry_budget_s": null,
        "request_max_retries": 4,
        "stream_max_retries": 5,
        "unbounded_connection_retries": true,
        "stream_idle_timeout_ms": 300000
    })
}

pub fn merge_defaults(data: &Value) -> Value {
    let mut out = default_config();
    if let (Some(dst), Some(src)) = (out.as_object_mut(), data.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    out
}

pub fn context_windows() -> BTreeMap<&'static str, u64> {
    [
        ("gpt-6.2-astra", 1050000),
        ("gpt-6.2-sol", 1050000),
        ("gpt-6.1-terra", 1050000),
        ("gpt-6.1-sol", 500000),
        ("gpt-6-astra", 272000),
        ("gpt-6-sol", 272000),
        ("gpt-6-luna", 272000),
        ("gpt-5.6-sol", 272000),
        ("gpt-5.6-terra", 272000),
        ("gpt-5.6-luna", 272000),
        ("claude-fable-5-2", 1000000),
        ("claude-fable-5-1", 1000000),
        ("claude-fable-5", 1000000),
        ("claude-opus-5-5", 1000000),
        ("claude-opus-5", 1000000),
        ("claude-opus-4-8", 1000000),
        ("claude-opus-4-7", 1000000),
        ("claude-opus-4-6", 1000000),
        ("claude-sonnet-4-6", 1000000),
        ("claude-sonnet-5-5", 1000000),
        ("claude-sonnet-5", 1000000),
        ("claude-haiku-5-5", 1000000),
        ("claude-haiku-4-5", 200000),
        ("claude-sonnet-4-5", 200000),
        ("claude-opus-4-5", 200000),
        ("gemini-4-neon", 1048576),
        ("gemini-4-hydrogen", 1048576),
        ("gemini-4-carbon", 1048576),
        ("gemini-4-argon", 1048576),
        ("gemini-3.8-flash", 1048576),
        ("gemini-3.1-pro-preview", 1048576),
        ("gemini-2.5-pro", 1048576),
        ("gemini-2.5-flash", 1048576),
        ("deepseek-v4-pro", 1048576),
        ("deepseek-v4.1-flash", 1048576),
        ("deepseek-v4-flash", 1048576),
        ("deepseek-chat", 128000),
        ("deepseek-reasoner", 128000),
        ("kimi-k3.1-pro", 1048576),
        ("kimi-k3", 1048576),
        ("kimi-k2.7-code", 262144),
        ("kimi-k2.6", 262144),
        ("qwen4-max", 1000000),
        ("qwen3.8-max", 1000000),
        ("qwen3.8-flash", 1000000),
        ("glm-5.3", 1048576),
        ("glm-5.3-flash", 1048576),
        ("glm-5", 200000),
        ("glm-4.7", 200000),
        ("MiniMax-M3", 1000000),
        ("MiniMax-M3.1-Flash", 1048576),
        ("minimax-m3", 1000000),
        ("minimax-m3.1-flash", 1048576),
        ("mistral-large-4", 1048576),
        ("mistral-large-4-0", 1048576),
        ("devstral-2512", 262144),
        ("gpt-oss-120b", 131072),
        ("grok-4.7", 500000),
        ("grok-4.6", 500000),
        ("grok-4.5", 500000),
        ("grok-4", 256000),
    ]
    .into_iter()
    .collect()
}

fn normalize_model_slug(slug: &str) -> String {
    // Dotted version numbers are hyphenated in pricing/context tables (claude-opus-5.5 -> claude-opus-5-5).
    let mut out = String::with_capacity(slug.len());
    let chars: Vec<char> = slug.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if *c == '.'
            && i > 0
            && chars[i - 1].is_ascii_digit()
            && i + 1 < chars.len()
            && chars[i + 1].is_ascii_digit()
        {
            out.push('-');
        } else {
            out.push(*c);
        }
    }
    // Provider-pinned date suffixes (-20250514, -2025-09-29) do not change the model family.
    let bytes = out.as_bytes();
    let mut len = bytes.len();
    for width in [8usize, 10] {
        if len > width + 1 && bytes[len - width - 1] == b'-' {
            let tail = &out[len - width..len];
            let is_date = if width == 8 {
                tail.chars().all(|c| c.is_ascii_digit())
            } else {
                let parts: Vec<&str> = tail.split('-').collect();
                parts.len() == 3
                    && parts
                        .iter()
                        .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
            };
            if is_date {
                len -= width + 1;
                break;
            }
        }
    }
    out[..len].to_string()
}

pub fn base_model(model: &str) -> String {
    let name = model.split('@').next().unwrap_or(model);
    let slug = name
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .split(':')
        .next()
        .unwrap_or(name);
    let low = normalize_model_slug(&slug.to_ascii_lowercase());
    let pricing_keys = crate::meter::pricing_keys();
    if pricing_keys.contains(&low.as_str()) {
        return low;
    }
    for fam in [
        "claude-",
        "gemini-",
        "deepseek-",
        "kimi-",
        "qwen",
        "glm-",
        "minimax-",
        "grok-",
    ] {
        if let Some(i) = low.find(fam) {
            return low[i..].to_string();
        }
    }
    let mut best: Option<&str> = None;
    for key in pricing_keys {
        if low.ends_with(&format!("-{key}")) && best.is_none_or(|b| key.len() > b.len()) {
            best = Some(key);
        }
    }
    best.unwrap_or(low.as_str()).to_string()
}

pub fn models_cache() -> Value {
    fs_util::read_json(&fs_util::freehand_home().join("models.json"))
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({}))
}

pub fn context_window(model: &str) -> Option<u64> {
    if let Some(entry) = models_cache().get("models").and_then(|m| m.get(model))
        && let Some(v) = entry.get("context_window").and_then(Value::as_u64)
    {
        return Some(v);
    }
    let bm = base_model(model);
    let table = context_windows();
    table
        .get(model)
        .copied()
        .or_else(|| table.get(bm.as_str()).copied())
        .or_else(|| table.get(bm.to_ascii_lowercase().as_str()).copied())
}

pub fn gateway() -> Option<Value> {
    let gw = load_settings().get("gateway")?.clone();
    if gw.is_object() && gw.get("api_base").and_then(Value::as_str).is_some() {
        Some(gw)
    } else {
        None
    }
}

pub fn gateway_route(model: &str, gw: &Value) -> Value {
    let base = gw
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    let mut route = object_value();
    route.insert(
        "api_key_env".into(),
        gw.get("api_key_env").cloned().unwrap_or(Value::Null),
    );
    route.insert("auth".into(), json!("api_key"));
    route.insert(
        "accounts".into(),
        gw.get("accounts").cloned().unwrap_or(Value::Null),
    );
    let low = model.to_ascii_lowercase();
    if low.contains("claude-") {
        route.insert("provider".into(), json!(ANTHROPIC));
        let abase = gw
            .get("anthropic_api_base")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if base.ends_with("/v1") {
                    base[..base.len() - 3].to_string()
                } else {
                    base.clone()
                }
            });
        route.insert("api_base".into(), json!(abase));
    } else if low.contains("gemini-")
        || low.contains("deepseek")
        || low.contains("qwen")
        || low.contains("kimi")
        || low.contains("grok")
        || low.contains("llama")
        || low.contains("glm")
        || low.contains("minimax")
        || low.contains("mistral")
    {
        route.insert("provider".into(), json!(CHAT));
        route.insert("api_base".into(), json!(base));
    } else {
        route.insert("provider".into(), json!(RESPONSES));
        route.insert("api_base".into(), json!(base));
    }
    Value::Object(route)
}

pub fn provider_default_api_base(provider: &str) -> &'static str {
    match provider {
        RESPONSES => "https://api.openai.com/v1",
        ANTHROPIC => "https://api.anthropic.com",
        _ => "",
    }
}

pub fn provider_default_key(provider: &str) -> &'static str {
    match provider {
        ANTHROPIC => "ANTHROPIC_API_KEY",
        _ => "OPENAI_API_KEY",
    }
}

pub fn provider_default_model(provider: &str) -> Option<&'static str> {
    match provider {
        RESPONSES => Some(DEFAULT_MODEL),
        ANTHROPIC => Some("claude-opus-5-5"),
        _ => None,
    }
}

pub fn model_changes(config: &Value, model: &str) -> Value {
    let mut out = object_value();
    let defaults = config
        .get("model_defaults")
        .cloned()
        .unwrap_or_else(|| json!({}));
    for key in ["context_window", "max_output_tokens", "request_extra"] {
        out.insert(
            key.into(),
            defaults.get(key).cloned().unwrap_or(Value::Null),
        );
    }
    out.insert(
        "reasoning_effort".into(),
        defaults
            .get("reasoning_effort")
            .cloned()
            .unwrap_or_else(|| json!("high")),
    );
    if let Some(opts) = config
        .get("model_options")
        .and_then(|v| v.get(model))
        .and_then(Value::as_object)
    {
        for (k, v) in opts {
            if !v.is_null() {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if out.get("context_window").is_none_or(Value::is_null) {
        out.insert(
            "context_window".into(),
            context_window(model).map_or(Value::Null, |v| json!(v)),
        );
    }
    Value::Object(out)
}

pub fn new_config(cwd: &Path, interactive: bool, overrides: &Value) -> Value {
    let settings = load_settings();
    let mut gw = settings
        .get("gateway")
        .cloned()
        .filter(|v| v.is_object() && v.get("api_base").is_some());
    if overrides.get("provider").and_then(Value::as_str).is_some() {
        gw = None;
    }
    let mut route = object_value();
    if let Some(g) = &gw {
        let model = overrides
            .get("model")
            .or(settings.get("model"))
            .and_then(Value::as_str)
            .unwrap_or(DEFAULT_MODEL);
        route.insert("model".into(), json!(model));
        if let Some(r) = gateway_route(model, g).as_object() {
            for (k, v) in r {
                route.insert(k.clone(), v.clone());
            }
        }
    }
    let name = route
        .get("provider")
        .or(overrides.get("provider"))
        .or(settings.get("provider"))
        .and_then(Value::as_str)
        .unwrap_or(RESPONSES)
        .to_string();
    let mut cfg = object_value();
    cfg.insert("provider".into(), json!(name));
    cfg.insert(
        "model".into(),
        provider_default_model(&name).map_or(Value::Null, |m| json!(m)),
    );
    cfg.insert("reasoning_effort".into(), json!("high"));
    cfg.insert("workdir".into(), json!(cwd.to_string_lossy()));
    cfg.insert("auth".into(), json!("auto"));
    cfg.insert("api_key_env".into(), json!(provider_default_key(&name)));
    cfg.insert("retry_budget_s".into(), Value::Null);
    let base = provider_default_api_base(&name);
    if !base.is_empty() {
        cfg.insert("api_base".into(), json!(base));
    }
    const USER_SETTINGS: &[&str] = &[
        "model",
        "reasoning_effort",
        "api_base",
        "auth",
        "api_key_env",
        "bash_timeout_s",
        "request_extra",
        "shell_environment_policy",
        "retry_budget_s",
        "request_max_retries",
        "stream_max_retries",
        "unbounded_connection_retries",
        "stream_idle_timeout_ms",
        "compaction",
        "progress_updates",
        "next_question",
        "context_window",
        "max_output_tokens",
        "model_options",
    ];
    const PROVIDER_SETTINGS: &[&str] = &[
        "model",
        "api_base",
        "auth",
        "api_key_env",
        "request_extra",
        "context_window",
        "max_output_tokens",
        "model_options",
    ];
    let same = !route.is_empty()
        || settings
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(RESPONSES)
            == name;
    if let Some(map) = settings.as_object() {
        for (k, v) in map {
            if USER_SETTINGS.contains(&k.as_str())
                && (same || !PROVIDER_SETTINGS.contains(&k.as_str()))
            {
                cfg.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in route {
        cfg.insert(k, v);
    }
    if interactive {
        cfg.insert("max_turns".into(), Value::Null);
        cfg.insert("reasoning_summary".into(), json!("auto"));
        let base = cfg.get("api_base").and_then(Value::as_str).unwrap_or("");
        let local = base.contains("127.0.0.1")
            || base.contains("localhost")
            || cfg.get("provider").and_then(Value::as_str) == Some("ollama");
        if !settings
            .as_object()
            .is_some_and(|m| m.contains_key("progress_updates"))
        {
            cfg.insert("progress_updates".into(), json!(!local));
        }
    }
    cfg.insert("gateway".into(), gw.clone().unwrap_or(Value::Null));
    cfg.insert(
        "connection_id".into(),
        settings
            .get("active_connection")
            .cloned()
            .unwrap_or_else(|| json!("current")),
    );
    let mut defaults = object_value();
    for k in [
        "reasoning_effort",
        "context_window",
        "max_output_tokens",
        "request_extra",
    ] {
        defaults.insert(
            k.into(),
            overrides
                .get(k)
                .or_else(|| cfg.get(k))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }
    cfg.insert("model_defaults".into(), Value::Object(defaults));
    let cfgv = Value::Object(cfg);
    let model = overrides
        .get("model")
        .or_else(|| cfgv.get("model"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut merged = cfgv.as_object().cloned().unwrap_or_default();
    if let Some(mc) = model_changes(&cfgv, &model).as_object() {
        for (k, v) in mc {
            merged.insert(k.clone(), v.clone());
        }
    }
    if let Some(ov) = overrides.as_object() {
        for (k, v) in ov {
            merged.insert(k.clone(), v.clone());
        }
    }
    if merged.get("context_window").is_none_or(Value::is_null)
        && let Some(w) = context_window(&model)
    {
        merged.insert("context_window".into(), json!(w));
    }
    Value::Object(merged)
}

pub fn credentials_problem(cfg: &Value) -> Option<String> {
    let provider = cfg
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(RESPONSES);
    let mode = cfg.get("auth").and_then(Value::as_str).unwrap_or("auto");
    let env = cfg
        .get("api_key_env")
        .and_then(Value::as_str)
        .unwrap_or(provider_default_key(provider));
    if mode == "none" || provider == CHAT {
        return None;
    }
    if cfg
        .get("api_base")
        .and_then(Value::as_str)
        .unwrap_or(provider_default_api_base(provider))
        .trim_end_matches('/')
        != provider_default_api_base(provider).trim_end_matches('/')
    {
        return None;
    }
    if provider == RESPONSES
        && matches!(mode, "auto" | "chatgpt")
        && crate::auth::Store::default().has_login()
    {
        return None;
    }
    if matches!(mode, "auto" | "api_key") && crate::auth::api_key(env).is_some() {
        return None;
    }
    if provider == ANTHROPIC {
        Some(format!(
            "No Anthropic API key. Save one with `freehand login anthropic`, or set {env}.\n(Claude subscriptions cannot be used; Claude models need an API key.)"
        ))
    } else if mode == "chatgpt" {
        Some("Not signed in with ChatGPT. Run `freehand login`.".into())
    } else {
        Some(format!(
            "Not signed in. One of these sets Freehand up:\n  freehand login             sign in with ChatGPT (uses your Plus or Pro plan)\n  freehand login openai      save an OpenAI API key (or set {env})\n  freehand login anthropic   save an Anthropic API key and use Claude models"
        ))
    }
}

pub fn validate_effort(value: &str) -> bool {
    matches!(
        value,
        "none" | "off" | "low" | "medium" | "high" | "xhigh" | "max"
    )
}

/// Sync context windows and per-token pricing from a models.dev-style JSON catalog into models.json.
pub async fn sync_catalog(url: Option<&str>) -> Result<usize> {
    let settings = load_settings();
    let target = url
        .map(str::to_string)
        .or_else(|| {
            settings
                .get("model_catalog_url")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "https://models.dev/api.json".into());
    if target.is_empty() || target == "null" {
        return Ok(0);
    }
    let raw: Value = reqwest::Client::new()
        .get(&target)
        .timeout(std::time::Duration::from_secs(15))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let mut updates = serde_json::Map::new();
    if let Some(providers) = raw.as_object() {
        for provider in providers.values() {
            let Some(models) = provider.get("models").and_then(Value::as_object) else {
                continue;
            };
            for (slug, info) in models {
                let mut entry = serde_json::Map::new();
                if let Some(name) = info.get("name").and_then(Value::as_str) {
                    entry.insert("display_name".into(), json!(name));
                }
                if let Some(ctx) = info
                    .get("limit")
                    .and_then(|l| l.get("context"))
                    .and_then(Value::as_f64)
                    && ctx > 0.0
                {
                    entry.insert("context_window".into(), json!(ctx as u64));
                }
                if let Some(cost) = info.get("cost").and_then(Value::as_object)
                    && cost.get("input").and_then(Value::as_f64).is_some()
                    && cost.get("output").and_then(Value::as_f64).is_some()
                {
                    let inp = cost.get("input").and_then(Value::as_f64).unwrap_or(0.0) / 1e6;
                    let out = cost.get("output").and_then(Value::as_f64).unwrap_or(0.0) / 1e6;
                    let cr = cost
                        .get("cache_read")
                        .and_then(Value::as_f64)
                        .unwrap_or(0.0)
                        / 1e6;
                    let cw = cost
                        .get("cache_write")
                        .and_then(Value::as_f64)
                        .map(|v| v / 1e6)
                        .unwrap_or(inp);
                    entry.insert(
                        "pricing".into(),
                        json!({"input":inp,"cached_input":cr,"cache_write":cw,"output":out}),
                    );
                }
                if !entry.is_empty() {
                    let bare = slug.rsplit('/').next().unwrap_or(slug);
                    updates.insert(slug.clone(), Value::Object(entry.clone()));
                    updates.insert(bare.to_string(), Value::Object(entry));
                }
            }
        }
    }
    if updates.is_empty() {
        return Ok(0);
    }
    let _lock = settings_lock()?;
    let path = crate::fs_util::freehand_home().join("models.json");
    let mut cache = crate::fs_util::read_json(&path)?.unwrap_or_else(|| json!({"models":{}}));
    if !cache.is_object() {
        cache = json!({"models":{}});
    }
    if cache.get("models").is_none() {
        cache["models"] = json!({});
    }
    let count = updates.len();
    for (slug, entry) in updates {
        let mut merged = cache["models"]
            .get(&slug)
            .cloned()
            .unwrap_or_else(|| json!({}));
        if let (Some(dst), Some(src)) = (merged.as_object_mut(), entry.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        cache["models"][slug] = merged;
    }
    cache["fetched"] = json!(chrono::Utc::now().timestamp());
    cache["catalog_synced"] = json!(chrono::Utc::now().timestamp());
    crate::fs_util::atomic_write_json(&path, &cache)?;
    Ok(count)
}
