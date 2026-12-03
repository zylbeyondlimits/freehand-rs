use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

use crate::fs_util;

#[derive(Debug, Clone)]
pub struct Transcript {
    pub path: PathBuf,
    pub state_dir: PathBuf,
    pub items: Vec<Value>,
    pub sha: String,
    pub saved_len: usize,
    pub saved_bytes: usize,
    pub edited_pending: bool,
}

#[derive(Debug, Clone)]
pub struct EditReport {
    pub before: usize,
    pub after: usize,
    pub tail: usize,
    pub bytes_before: usize,
    pub bytes_after: usize,
    pub error: Option<String>,
}

impl Transcript {
    pub fn new(root: &Path) -> Self {
        Self {
            path: root.join("transcript.json"),
            state_dir: root.join(".state"),
            items: Vec::new(),
            sha: String::new(),
            saved_len: 0,
            saved_bytes: 0,
            edited_pending: false,
        }
    }

    pub fn serialize(items: &[Value]) -> Value {
        json!({"items": items})
    }

    pub fn save(&mut self, good: bool) -> Result<Vec<u8>> {
        let raw = fs_util::atomic_write_json(&self.path, &Self::serialize(&self.items))?;
        self.sha = fs_util::sha256_hex(&raw);
        self.saved_len = self.items.len();
        self.saved_bytes = raw.len();
        // An edited transcript becomes "last good" only once the API has accepted it; a
        // crashed or unvalidated turn never does. Only API success clears edited_pending.
        if good && !self.edited_pending {
            fs_util::atomic_write_bytes(
                &self.state_dir.join("transcript.last_good.json"),
                &raw,
                None,
            )?;
        }
        Ok(raw)
    }

    pub fn parse_items(raw: &[u8]) -> Result<Vec<Value>> {
        let value: Value = serde_json::from_slice(raw)?;
        let items = if value.is_array() {
            value.as_array().unwrap().clone()
        } else if let Some(v) = value.get("items").and_then(Value::as_array) {
            v.clone()
        } else {
            bail!("expected an object with an items array, or a bare array")
        };
        if !items.iter().all(Value::is_object) {
            bail!("expected an object with an items array, or a bare array of objects");
        }
        Ok(items)
    }

    pub fn load_initial(&mut self) -> Result<bool> {
        let raw = match std::fs::read(&self.path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        match Self::parse_items(&raw) {
            Ok(items) => {
                self.sha = fs_util::sha256_hex(&raw);
                self.items = items;
                self.saved_len = self.items.len();
                self.saved_bytes = raw.len();
            }
            Err(_) => {
                let good = self.state_dir.join("transcript.last_good.json");
                if let Ok(good_raw) = std::fs::read(&good)
                    && let Ok(items) = Self::parse_items(&good_raw)
                {
                    self.items = items;
                    self.sha = String::new();
                    self.saved_len = self.items.len();
                    let _ = self.save(false);
                    return Ok(true);
                }
                self.items = Vec::new();
                self.sha = String::new();
                self.saved_len = 0;
            }
        }
        Ok(true)
    }

    /// Adopt an edited transcript, preserving the active turn tail (items appended since the last write).
    /// Malformed edits are rejected without synchronizing the hash to corrupt bytes.
    pub fn load_if_edited(&mut self) -> Result<Option<EditReport>> {
        let raw = match std::fs::read(&self.path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let sha = fs_util::sha256_hex(&raw);
        if sha == self.sha {
            return Ok(None);
        }
        let before = self.saved_len;
        let tail = self.items.get(self.saved_len..).unwrap_or(&[]).to_vec();
        match Self::parse_items(&raw) {
            Ok(items) => {
                let report = EditReport {
                    before,
                    after: items.len(),
                    tail: tail.len(),
                    bytes_before: self.saved_bytes,
                    bytes_after: raw.len(),
                    error: None,
                };
                self.saved_len = items.len();
                self.saved_bytes = raw.len();
                self.items = items;
                self.items.extend(tail);
                self.sha = sha;
                self.edited_pending = true;
                Ok(Some(report))
            }
            Err(e) => {
                // Immediately restore valid JSON so an interruption cannot leave corrupt bytes behind. The hash is
                // deliberately not advanced to the corrupt bytes.
                let report = EditReport {
                    before,
                    after: before,
                    tail: tail.len(),
                    bytes_before: self.saved_bytes,
                    bytes_after: raw.len(),
                    error: Some(e.to_string()),
                };
                let valid = serde_json::to_vec_pretty(&Self::serialize(&self.items))
                    .unwrap_or_else(|_| b"{\"items\":[]}".to_vec());
                let _ = fs_util::atomic_write_bytes(&self.path, &valid, None);
                if let Ok(saved) =
                    fs_util::atomic_write_json(&self.path, &Self::serialize(&self.items))
                {
                    self.sha = fs_util::sha256_hex(&saved);
                    self.saved_len = self.items.len().saturating_sub(tail.len());
                    self.saved_bytes = saved.len();
                }
                Ok(Some(report))
            }
        }
    }

    pub fn last_good_items(&self) -> Option<Vec<Value>> {
        let raw = std::fs::read(self.state_dir.join("transcript.last_good.json")).ok()?;
        Self::parse_items(&raw).ok()
    }

    pub fn rollback_preserving_tail(&mut self, current_tail_start: usize) -> Option<usize> {
        let good = self.last_good_items()?;
        let tail = self
            .items
            .get(current_tail_start.min(self.items.len())..)
            .unwrap_or(&[])
            .to_vec();
        let tail_len = tail.len();
        self.items = good;
        self.items.extend(tail);
        self.edited_pending = false;
        let _ = self.save(true);
        Some(tail_len)
    }
}

pub fn strip_nul_and_control(input: &str) -> String {
    input.chars().filter(|c| *c != '\0').collect()
}
