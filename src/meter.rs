use crate::config::{base_model, models_cache};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const LONG_CONTEXT_ABOVE: u64 = 272_000;

fn pm(input: f64, cached: f64, write: f64, output: f64) -> Value {
    json!({"input": input / 1e6, "cached_input": cached / 1e6, "cache_write": write / 1e6, "output": output / 1e6})
}

fn with_long(
    input: f64,
    cached: f64,
    write: f64,
    output: f64,
    long: Value,
    above: Option<u64>,
) -> Value {
    let mut v = pm(input, cached, write, output);
    let m = v.as_object_mut().unwrap();
    m.insert("long".into(), long);
    if let Some(a) = above {
        m.insert("long_above".into(), json!(a));
    }
    v
}

pub fn pricing_table() -> BTreeMap<&'static str, Value> {
    let mut t = BTreeMap::new();
    t.insert(
        "gpt-6.2-astra",
        with_long(8.0, 0.40, 10.0, 40.0, pm(16.0, 0.80, 20.0, 60.0), None),
    );
    t.insert(
        "gpt-6.2-sol",
        with_long(2.0, 0.10, 2.50, 10.0, pm(4.0, 0.20, 5.0, 15.0), None),
    );
    t.insert(
        "gpt-6.1-sol",
        with_long(2.0, 0.10, 2.50, 10.0, pm(4.0, 0.20, 5.0, 15.0), None),
    );
    t.insert(
        "gpt-6.1-terra",
        with_long(1.0, 0.05, 1.25, 5.0, pm(2.0, 0.10, 2.50, 7.50), None),
    );
    t.insert(
        "gpt-6-astra",
        with_long(10.0, 1.0, 12.50, 50.0, pm(20.0, 2.0, 25.0, 75.0), None),
    );
    t.insert(
        "gpt-6-sol",
        with_long(2.0, 0.20, 2.50, 10.0, pm(4.0, 0.40, 5.0, 15.0), None),
    );
    t.insert(
        "gpt-6-luna",
        with_long(0.10, 0.01, 0.125, 0.50, pm(0.20, 0.02, 0.25, 0.75), None),
    );
    t.insert(
        "gpt-5.6-sol",
        with_long(4.0, 0.40, 5.0, 20.0, pm(8.0, 0.80, 10.0, 30.0), None),
    );
    t.insert(
        "gpt-5.6-terra",
        with_long(2.0, 0.20, 2.50, 12.0, pm(4.0, 0.40, 5.0, 18.0), None),
    );
    t.insert(
        "gpt-5.6-luna",
        with_long(0.20, 0.02, 0.25, 1.20, pm(0.40, 0.04, 0.50, 1.80), None),
    );
    for (k, v) in [
        ("claude-fable-5-2", pm(8.0, 0.20, 10.0, 40.0)),
        ("claude-fable-5-1", pm(10.0, 0.25, 12.50, 50.0)),
        ("claude-fable-5", pm(10.0, 1.0, 12.50, 50.0)),
        ("claude-opus-5-5", pm(4.0, 0.20, 5.0, 20.0)),
        ("claude-opus-5", pm(5.0, 0.50, 6.25, 25.0)),
        ("claude-opus-4-8", pm(5.0, 0.50, 6.25, 25.0)),
        ("claude-opus-4-7", pm(5.0, 0.50, 6.25, 25.0)),
        ("claude-opus-4-6", pm(5.0, 0.50, 6.25, 25.0)),
        ("claude-sonnet-4-6", pm(3.0, 0.30, 3.75, 15.0)),
        ("claude-sonnet-5-5", pm(2.0, 0.20, 2.50, 10.0)),
        ("claude-sonnet-5", pm(2.0, 0.20, 2.50, 10.0)),
        ("claude-haiku-4-5", pm(1.0, 0.10, 1.25, 5.0)),
        ("claude-sonnet-4-5", pm(3.0, 0.30, 3.75, 15.0)),
        ("claude-opus-4-5", pm(5.0, 0.50, 6.25, 25.0)),
        ("gemini-4-neon", pm(3.0, 0.15, 3.0, 15.0)),
        ("gemini-4-hydrogen", pm(1.5, 0.075, 1.5, 7.5)),
        ("gemini-4-carbon", pm(2.0, 0.10, 2.0, 10.0)),
        ("gemini-4-argon", pm(2.0, 0.10, 2.0, 10.0)),
        ("gemini-2.5-flash", pm(0.30, 0.03, 0.30, 2.50)),
        ("gemini-2.5-flash-lite", pm(0.10, 0.01, 0.10, 0.40)),
        ("deepseek-v4-pro", pm(0.66, 0.022, 0.66, 1.98)),
        ("deepseek-v4.1-flash", pm(0.15, 0.003, 0.15, 0.60)),
        ("deepseek-v4-flash", pm(0.15, 0.003, 0.15, 0.60)),
        ("deepseek-chat", pm(0.28, 0.028, 0.28, 0.42)),
        ("deepseek-reasoner", pm(0.28, 0.028, 0.28, 0.42)),
        ("kimi-k3.1-pro", pm(2.0, 0.20, 2.0, 10.0)),
        ("kimi-k3", pm(2.0, 0.20, 3.0, 10.0)),
        ("kimi-k2.7-code", pm(0.60, 0.10, 0.60, 3.50)),
        ("kimi-k2.6", pm(0.60, 0.10, 0.60, 3.0)),
        ("qwen3.8-max", pm(2.0, 0.25, 2.50, 6.0)),
        ("qwen3.8-flash", pm(0.15, 0.016, 0.20, 0.47)),
        ("glm-5.3", pm(1.40, 0.26, 1.40, 4.40)),
        ("glm-5", pm(1.0, 0.20, 1.0, 3.20)),
        ("glm-4.7", pm(0.60, 0.11, 0.60, 2.20)),
        ("minimax-m3.1-flash", pm(0.15, 0.015, 0.15, 0.60)),
        ("mistral-large-4", pm(0.70, 0.07, 0.70, 2.10)),
        ("gpt-oss-120b", pm(0.15, 0.075, 0.15, 0.60)),
        ("grok-4", pm(3.0, 0.75, 3.0, 15.0)),
    ] {
        t.insert(k, v);
    }
    t.insert(
        "claude-haiku-5-5",
        with_long(
            0.10,
            0.01,
            0.125,
            0.50,
            pm(0.50, 0.05, 0.625, 2.50),
            Some(100_000),
        ),
    );
    t.insert(
        "gemini-2.5-pro",
        with_long(
            1.25,
            0.125,
            1.25,
            10.0,
            pm(2.50, 0.25, 2.50, 15.0),
            Some(200_000),
        ),
    );
    t.insert(
        "minimax-m3",
        with_long(
            0.30,
            0.06,
            0.30,
            1.20,
            pm(0.60, 0.12, 0.60, 2.40),
            Some(512_000),
        ),
    );
    t.insert(
        "grok-4.7",
        with_long(2.0, 0.50, 2.0, 6.0, pm(4.0, 1.0, 4.0, 12.0), Some(200_000)),
    );
    t
}

pub fn pricing_keys() -> Vec<&'static str> {
    pricing_table().keys().copied().collect()
}

pub fn cached_pricing(model: &str) -> Option<Value> {
    let models = models_cache().get("models")?.as_object()?.clone();
    let bm = base_model(model);
    for key in [model.to_string(), bm.clone(), bm.to_ascii_lowercase()] {
        if let Some(p) = models.get(&key).and_then(|e| e.get("pricing")) {
            return Some(p.clone());
        }
    }
    None
}

pub fn pricing_for(model: &str, configured: Option<&Value>) -> Option<Value> {
    if let Some(v) = configured.filter(|v| v.is_object()) {
        return Some((*v).clone());
    }
    let bm = base_model(model);
    pricing_table()
        .get(bm.as_str())
        .cloned()
        .or_else(|| cached_pricing(model))
}

pub fn cost_for(pricing: &Value, input: u64, cached: u64, written: u64, output: u64) -> f64 {
    let long_above = pricing
        .get("long_above")
        .and_then(Value::as_u64)
        .unwrap_or(LONG_CONTEXT_ABOVE);
    let rate = if pricing.get("long").is_some() && input > long_above {
        pricing.get("long").unwrap()
    } else {
        pricing
    };
    let get = |k: &str, default: f64| rate.get(k).and_then(Value::as_f64).unwrap_or(default);
    let input_rate = get("input", 0.0);
    let plain = input.saturating_sub(cached).saturating_sub(written) as f64;
    plain * input_rate
        + cached as f64 * get("cached_input", 0.0)
        + written as f64 * get("cache_write", input_rate)
        + output as f64 * get("output", 0.0)
}
