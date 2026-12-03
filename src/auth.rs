use crate::fs_util::{self, FileLock};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;

pub const AUTH_BASE: &str = "https://auth.openai.com";
pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const REFRESH_MARGIN_S: u64 = 300;

pub struct Store {
    pub root: PathBuf,
}
impl Default for Store {
    fn default() -> Self {
        Self {
            root: fs_util::freehand_home(),
        }
    }
}

impl Store {
    pub fn path(&self) -> PathBuf {
        self.root.join("auth.json")
    }
    pub fn lock(&self) -> Result<FileLock> {
        FileLock::lock(&self.root.join("auth.lock"))
    }
    pub fn read(&self) -> Result<Value> {
        match fs::read_to_string(self.path()) {
            Ok(text) => Ok(serde_json::from_str(&text)
                .unwrap_or_else(|_| json!({"active":null,"accounts":{},"api_keys":{}}))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(json!({"active":null,"accounts":{},"api_keys":{}}))
            }
            Err(e) => Err(e).context("read auth.json"),
        }
    }
    pub fn write(&self, data: &Value) -> Result<()> {
        fs_util::ensure_private_dir(&self.root)?;
        fs_util::atomic_write_bytes(
            &self.path(),
            serde_json::to_string_pretty(data)?.as_bytes(),
            Some(0o600),
        )?;
        Ok(())
    }
    pub fn has_login(&self) -> bool {
        self.read()
            .ok()
            .and_then(|d| d.get("active").and_then(Value::as_str).map(str::to_string))
            .is_some_and(|active| {
                self.read()
                    .ok()
                    .and_then(|d| {
                        d.get("accounts")
                            .and_then(|a| a.get(&active))
                            .and_then(|r| r.get("access_token"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .is_some()
            })
    }
    pub fn access_token(&self) -> Option<String> {
        let d = self.read().ok()?;
        let active = d.get("active").and_then(Value::as_str)?;
        d.get("accounts")?
            .get(active)?
            .get("access_token")?
            .as_str()
            .map(str::to_string)
    }
    pub fn save_api_key(&self, env: &str, key: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut d = self.read()?;
        if !d.is_object() {
            d = json!({"active":null,"accounts":{},"api_keys":{}});
        }
        d.as_object_mut()
            .unwrap()
            .entry("api_keys")
            .or_insert_with(|| json!({}));
        d["api_keys"][env] = json!(key);
        self.write(&d)
    }
    pub fn remove_api_key(&self, env: &str) -> Result<()> {
        let _lock = self.lock()?;
        let mut d = self.read()?;
        if let Some(keys) = d.get_mut("api_keys").and_then(Value::as_object_mut) {
            keys.remove(env);
        }
        self.write(&d)
    }
}

pub fn api_key(env_name: &str) -> Option<String> {
    if let Ok(v) = std::env::var(env_name)
        && !v.trim().is_empty()
    {
        return Some(v);
    }
    Store::default()
        .read()
        .ok()?
        .get("api_keys")?
        .get(env_name)?
        .as_str()
        .map(str::to_string)
}

pub fn auth_base() -> String {
    std::env::var("FREEHAND_AUTH_BASE").unwrap_or_else(|_| AUTH_BASE.into())
}

pub fn pkce_pair() -> (String, String) {
    use base64::Engine;
    use sha2::Digest;
    let mut bytes = [0u8; 32];
    use rand::RngCore;
    rand::rng().fill_bytes(&mut bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}
