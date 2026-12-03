use crate::fs_util;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

fn unmark_cache(item: &Value) -> Value {
    let mut item = item.clone();
    if let Some(content) = item.get_mut("content").and_then(Value::as_array_mut) {
        for part in content {
            if let Some(obj) = part.as_object_mut() {
                obj.remove("cache_control");
            }
        }
    }
    item
}

pub struct CallTrace {
    pub dir: PathBuf,
    pub request_n: usize,
    blobs: HashMap<String, usize>,
    last: Vec<String>,
    hash_cache: HashMap<Vec<u8>, String>,
    hash_cache_bytes: usize,
    hash_computations: usize,
}

impl CallTrace {
    pub fn new(session_root: &Path) -> Result<Option<Self>> {
        let home = fs_util::freehand_home();
        let dir = if session_root
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "sessions")
        {
            let id = session_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session");
            home.join("trace").join(id)
        } else {
            let name = session_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("session");
            session_root
                .parent()
                .unwrap_or(Path::new("."))
                .join(format!(".{name}.trace"))
        };
        fs::create_dir_all(&dir)?;
        let mut me = Self {
            dir,
            request_n: 0,
            blobs: HashMap::new(),
            last: Vec::new(),
            hash_cache: HashMap::new(),
            hash_cache_bytes: 0,
            hash_computations: 0,
        };
        me.rebuild_index();
        Ok(Some(me))
    }
    fn rebuild_index(&mut self) {
        let path = self.dir.join("blobs.jsonl");
        if let Ok(file) = fs::File::open(path) {
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line)
                    && let Some(h) = v.get("h").and_then(Value::as_str)
                {
                    self.blobs.insert(h.to_string(), self.blobs.len());
                }
            }
        }
        if let Ok(file) = fs::File::open(self.dir.join("requests.jsonl")) {
            self.request_n = 0;
            self.last.clear();
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                let Ok(v) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if v.get("kind").and_then(Value::as_str) != Some("request") {
                    continue;
                }
                self.request_n = self
                    .request_n
                    .max(v.get("n").and_then(Value::as_u64).unwrap_or(0) as usize);
                let keep = v.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
                let mut hs = self.last[..keep.min(self.last.len())].to_vec();
                if let Some(add) = v.get("add").and_then(Value::as_array) {
                    hs.extend(add.iter().filter_map(Value::as_str).map(str::to_string));
                }
                self.last = hs;
            }
        }
    }
    fn blob(&mut self, file: &mut fs::File, value: &Value) -> Result<String> {
        let serialized = serde_json::to_vec(value)?;
        if let Some(h) = self.hash_cache.get(&serialized) {
            return Ok(h.clone());
        }
        // Multi-megabyte image items usually form an unchanged append-only prefix. Keep the digest keyed by their
        // exact serialized bytes so later requests do not repeat the expensive cryptographic hash over that prefix.
        let h = fs_util::sha256_hex(&serialized);
        self.hash_computations += 1;
        if serialized.len() <= 16 * 1024 * 1024
            && self.hash_cache_bytes + serialized.len() <= 128 * 1024 * 1024
        {
            self.hash_cache_bytes += serialized.len();
            self.hash_cache.insert(serialized, h.clone());
        }
        if !self.blobs.contains_key(&h) {
            let line = serde_json::to_string(&json!({"h":h,"v":value}))? + "\n";
            file.write_all(line.as_bytes())?;
            file.flush()?;
            self.blobs.insert(h.clone(), self.blobs.len());
        }
        Ok(h)
    }

    pub fn hash_computations(&self) -> usize {
        self.hash_computations
    }
    pub fn record_request(
        &mut self,
        body: &Value,
        key: &str,
        turn: usize,
        cache_points: Option<Vec<usize>>,
    ) -> Result<()> {
        self.request_n += 1;
        let raw = serde_json::to_vec(body)?;
        let mut blobs = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("blobs.jsonl"))?;
        let unmarked_items: Vec<Value> = body
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(unmark_cache)
            .collect();
        let hs = unmarked_items
            .iter()
            .map(|v| self.blob(&mut blobs, v))
            .collect::<Result<Vec<_>>>()?;
        let mut keep = 0;
        while keep < hs.len().min(self.last.len()) && hs[keep] == self.last[keep] {
            keep += 1;
        }
        let mut frame = body.clone();
        frame[key] = json!("<items>");
        let frame = self.blob(&mut blobs, &frame)?;
        let mut rec = json!({"n":self.request_n,"kind":"request","ts":chrono::Utc::now().to_rfc3339(),"turn":turn,"frame":frame,"key":key,"keep":keep,"add":hs[keep..],"items":hs.len(),"sha":fs_util::sha256_hex(&raw),"bytes":raw.len()});
        if let Some(points) = cache_points {
            rec["cache_points"] = json!(points);
        }
        self.last = hs;
        self.append(&rec)
    }
    pub fn record(&mut self, kind: &str, turn: usize, data: Value) -> Result<()> {
        let rec = json!({"kind":kind,"ts":chrono::Utc::now().to_rfc3339(),"turn":turn,"data":data});
        self.append(&rec)
    }
    fn append(&mut self, rec: &Value) -> Result<()> {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.dir.join("requests.jsonl"))?;
        serde_json::to_writer(&mut file, rec)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    }
}

/// Serialize exactly like Python's `json.dumps` defaults (`, ` / `: ` separators, ASCII escaping
/// with lowercase `\uXXXX` and surrogate pairs), so traces written by Python 0.1.0 verify exactly.
pub fn python_json_dumps(v: &Value) -> String {
    let mut out = String::new();
    write_python_json(v, &mut out);
    out
}

fn write_python_json(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(_) => out.push_str(&serde_json::to_string(v).unwrap_or_else(|_| "0".into())),
        Value::String(s) => write_python_string(s, out),
        Value::Array(arr) => {
            out.push('[');
            for (i, x) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_python_json(x, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, x)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_python_string(k, out);
                out.push_str(": ");
                write_python_json(x, out);
            }
            out.push('}');
        }
    }
}

fn write_python_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c if (c as u32) < 0x7f => out.push(c),
            c => {
                let mut buf = [0u16; 2];
                for unit in c.encode_utf16(&mut buf) {
                    out.push_str(&format!("\\u{:04x}", unit));
                }
            }
        }
    }
    out.push('"');
}

/// Rebuild request `n` exactly as it was sent, or None when its blobs are missing.
pub fn rebuild_request(dir: &Path, n: usize) -> Option<Value> {
    let mut blob_values = HashMap::new();
    if let Ok(file) = fs::File::open(dir.join("blobs.jsonl")) {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && let (Some(h), Some(value)) = (v.get("h").and_then(Value::as_str), v.get("v"))
            {
                blob_values.insert(h.to_string(), value.clone());
            }
        }
    }
    let file = fs::File::open(dir.join("requests.jsonl")).ok()?;
    let mut last: Vec<String> = Vec::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let Ok(rec) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if rec.get("kind").and_then(Value::as_str) != Some("request") {
            continue;
        }
        let keep = rec.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
        let mut hs = last[..keep.min(last.len())].to_vec();
        if let Some(add) = rec.get("add").and_then(Value::as_array) {
            hs.extend(add.iter().filter_map(Value::as_str).map(str::to_string));
        }
        if rec.get("n").and_then(Value::as_u64) == Some(n as u64) {
            return rebuild_from(&rec, &hs, &blob_values);
        }
        last = hs;
    }
    None
}

fn rebuild_from(rec: &Value, hs: &[String], blob_values: &HashMap<String, Value>) -> Option<Value> {
    let frame_h = rec.get("frame").and_then(Value::as_str)?;
    let mut body = blob_values.get(frame_h)?.clone();
    let key = rec.get("key").and_then(Value::as_str).unwrap_or("input");
    let mut items = Vec::new();
    for h in hs {
        items.push(blob_values.get(h)?.clone());
    }
    if let Some(points) = rec.get("cache_points").and_then(Value::as_array) {
        for p in points.iter().filter_map(Value::as_u64) {
            if let Some(item) = items.get_mut(p as usize)
                && let Some(content) = item.get_mut("content").and_then(Value::as_array_mut)
                && let Some(last_part) = content.last_mut()
            {
                last_part["cache_control"] = json!({"type":"ephemeral"});
            }
        }
    }
    body[key] = json!(items);
    Some(body)
}

#[derive(Debug)]
pub struct VerifyResult {
    pub total: usize,
    pub exact: usize,
    pub bad: Vec<usize>,
}

pub fn verify(dir: &Path) -> Result<VerifyResult> {
    let mut total = 0;
    let mut exact = 0;
    let mut bad = Vec::new();
    let mut blob_values = HashMap::new();
    if let Ok(file) = fs::File::open(dir.join("blobs.jsonl")) {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && let (Some(h), Some(value)) = (v.get("h").and_then(Value::as_str), v.get("v"))
            {
                blob_values.insert(h.to_string(), value.clone());
            }
        }
    }
    let file = fs::File::open(dir.join("requests.jsonl"))
        .with_context(|| format!("open {}", dir.join("requests.jsonl").display()))?;
    let mut last: Vec<String> = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if rec.get("kind").and_then(Value::as_str) != Some("request") {
            continue;
        }
        total += 1;
        let n = rec.get("n").and_then(Value::as_u64).unwrap_or(0) as usize;
        let keep = rec.get("keep").and_then(Value::as_u64).unwrap_or(0) as usize;
        let mut hs = last[..keep.min(last.len())].to_vec();
        if let Some(add) = rec.get("add").and_then(Value::as_array) {
            hs.extend(add.iter().filter_map(Value::as_str).map(str::to_string));
        }
        let ok = (|| {
            let body = rebuild_from(&rec, &hs, &blob_values)?;
            let expect = rec.get("sha").and_then(Value::as_str)?;
            // Rust writes compact UTF-8 JSON; Python 0.1.0 hashed json.dumps with its default
            // separators and ASCII escaping. A trace is exact when either encoding matches.
            let compact = serde_json::to_vec(&body).ok()?;
            Some(
                fs_util::sha256_hex(&compact) == expect
                    || fs_util::sha256_hex(python_json_dumps(&body).as_bytes()) == expect,
            )
        })()
        .unwrap_or(false);
        if ok {
            exact += 1
        } else {
            bad.push(n)
        }
        last = hs;
    }
    Ok(VerifyResult { total, exact, bad })
}

pub fn latest_trace(cwd: &Path) -> Option<PathBuf> {
    let sessions = fs_util::freehand_home().join("sessions");
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    if let Ok(rd) = fs::read_dir(&sessions) {
        for e in rd.flatten() {
            let root = e.path();
            let cfg = fs::read_to_string(root.join("config.json"))
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok());
            let same = cfg
                .and_then(|c| c.get("workdir").and_then(Value::as_str).map(str::to_string))
                .is_some_and(|w| {
                    fs_util::canonicalize(Path::new(&w)) == fs_util::canonicalize(cwd)
                });
            if same {
                let trace = fs_util::freehand_home().join("trace").join(e.file_name());
                if trace.join("requests.jsonl").exists() {
                    let t = fs::metadata(trace.join("requests.jsonl"))
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                        best = Some((t, trace));
                    }
                }
            }
        }
    }
    best.map(|p| p.1)
}
