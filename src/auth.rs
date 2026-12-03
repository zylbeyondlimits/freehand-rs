use crate::fs_util::{self, FileLock};
use anyhow::{Context, Result, bail};
use base64::Engine;
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const AUTH_BASE: &str = "https://auth.openai.com";
pub const DYNAMIC_CLIENT_ID: &str = "dynamic_agent_client";
pub const RESOURCE: &str = "https://api.openai.com/v1";
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
pub const SCOPE: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const CALLBACK_PATH: &str = "/auth/callback";
pub const DEFAULT_PORT: u16 = 1455;
pub const REFRESH_MARGIN_S: u64 = 300;
pub const AGENT_NAME: &str = "Freehand";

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

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

impl Store {
    pub fn path(&self) -> PathBuf {
        self.root.join("auth.json")
    }
    pub fn lock(&self) -> Result<FileLock> {
        fs_util::ensure_private_dir(&self.root)?;
        FileLock::lock(&self.root.join("auth.lock"))
    }
    pub fn read(&self) -> Result<Value> {
        match fs::read_to_string(self.path()) {
            Ok(text) => {
                let mut value: Value = serde_json::from_str(&text)
                    .unwrap_or_else(|_| json!({"active":null,"accounts":{},"api_keys":{}}));
                if !value.is_object() {
                    value = json!({"active":null,"accounts":{},"api_keys":{}});
                }
                if value.get("accounts").is_none() {
                    value["accounts"] = json!({});
                }
                if value.get("api_keys").is_none() {
                    value["api_keys"] = json!({});
                }
                Ok(value)
            }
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
    fn write_private(&self, path: PathBuf, text: &str) -> Result<()> {
        fs_util::ensure_private_dir(&self.root)?;
        fs_util::atomic_write_bytes(&path, text.as_bytes(), Some(0o600))
    }
    pub fn host_id(&self) -> Result<String> {
        let path = self.root.join("host_id");
        if let Ok(v) = fs::read_to_string(&path) {
            if v.trim().starts_with("urn:uuid:") {
                return Ok(v.trim().to_string());
            }
        }
        let value = format!("urn:uuid:{}", uuid::Uuid::new_v4());
        self.write_private(path, &(value.clone() + "\n"))?;
        Ok(value)
    }
    pub fn active(&self) -> Option<Value> {
        let data = self.read().ok()?;
        let active = data.get("active").and_then(Value::as_str)?;
        data.get("accounts")?.get(active).cloned()
    }
    pub fn has_login(&self) -> bool {
        self.active().is_some_and(|a| {
            a.get("refresh_token").and_then(Value::as_str).is_some()
                && a.get("plan_usage").and_then(Value::as_bool) == Some(true)
        })
    }
    pub fn access_token(&self) -> Option<String> {
        self.access_token_result(false).ok()
    }

    /// Return a valid ChatGPT access token, refreshing it under auth.lock when near expiry. Refresh tokens rotate,
    /// so the lock spans the read/refresh/write sequence.
    pub fn access_token_result(&self, force_refresh: bool) -> Result<String> {
        let acct = self
            .active()
            .context("not signed in with ChatGPT; run `freehand login`")?;
        if acct.get("refresh_token").and_then(Value::as_str).is_none() {
            bail!("not signed in with ChatGPT; run `freehand login`");
        }
        if !force_refresh
            && acct
                .get("expires_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                - REFRESH_MARGIN_S as f64
                > now()
        {
            return acct
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::to_string)
                .context("active account has no access token");
        }
        let seen = acct
            .get("access_token")
            .and_then(Value::as_str)
            .map(str::to_string);
        let _lock = self.lock()?;
        let mut data = self.read()?;
        let active = data
            .get("active")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let Some(mut acct) = data.get("accounts").and_then(|a| a.get(&active)).cloned() else {
            bail!("not signed in with ChatGPT; run `freehand login`");
        };
        if !force_refresh
            && acct
                .get("expires_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                - REFRESH_MARGIN_S as f64
                > now()
        {
            return acct
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::to_string)
                .context("active account has no access token");
        }
        if force_refresh
            && acct
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::to_string)
                != seen
        {
            return acct
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::to_string)
                .context("active account has no access token");
        }
        let body = [
            ("grant_type", "refresh_token"),
            (
                "client_id",
                acct.get("client_id").and_then(Value::as_str).unwrap_or(""),
            ),
            (
                "refresh_token",
                acct.get("refresh_token")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            ),
            ("resource", RESOURCE),
        ];
        let response = std::thread::scope(|_| {
            // Refresh is infrequent and Store is synchronous at the credential boundary; use a short-lived runtime
            // here rather than forcing every provider call to depend on a particular executor context.
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(post_form(
                    &format!("{}/api/accounts/oauth/token", auth_base()),
                    &body,
                ))
        })?;
        apply_token_response(&mut acct, &response)?;
        data["accounts"][&active] = acct.clone();
        self.write(&data)?;
        acct.get("access_token")
            .and_then(Value::as_str)
            .map(str::to_string)
            .context("token refresh response did not contain an access token")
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
    if let Ok(v) = std::env::var(env_name) {
        if !v.trim().is_empty() {
            return Some(v);
        }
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
    use rand::RngCore;
    use sha2::Digest;
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn random_urlsafe(n: usize) -> String {
    use rand::RngCore;
    let mut bytes = vec![0u8; n];
    rand::rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn jwt_claims(token: &str) -> Result<Value> {
    let Some(payload) = token.split('.').nth(1) else {
        bail!("malformed ID token")
    };
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload))
        .context("malformed ID token payload")?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn check_id_token(id_token: &str, client_id: &str, nonce: &str) -> Result<Value> {
    // The token comes directly from the token endpoint over TLS, which OpenID Connect Core 3.1.3.7 accepts in
    // place of checking the signature. Validate issuer, audience, expiry, nonce and subject.
    let claims = jwt_claims(id_token)?;
    if claims.get("iss").and_then(Value::as_str) != Some(auth_base().as_str()) {
        bail!("ID token issuer does not match");
    }
    let aud = claims.get("aud").cloned().unwrap_or(Value::Null);
    let ok = aud.as_str() == Some(client_id)
        || aud
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(client_id)));
    if !ok {
        bail!("ID token audience does not match the issued client ID");
    }
    if claims.get("exp").and_then(Value::as_f64).unwrap_or(0.0) < now() - 60.0 {
        bail!("ID token has expired");
    }
    if claims.get("nonce").and_then(Value::as_str) != Some(nonce) {
        bail!("ID token nonce does not match this sign-in");
    }
    if claims
        .get("sub")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        bail!("ID token has no subject");
    }
    Ok(claims)
}

async fn post_form(url: &str, fields: &[(&str, &str)]) -> Result<Value> {
    let client = reqwest::Client::new();
    let response = client.post(url).form(fields).send().await?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let code = crate::providers::error_code(&text).unwrap_or_else(|| "no error code".into());
        bail!("token endpoint failed (HTTP {}, {code})", status.as_u16());
    }
    Ok(serde_json::from_str(&text).context("token endpoint returned invalid JSON")?)
}

fn apply_token_response(acct: &mut Value, token: &Value) -> Result<()> {
    for field in ["access_token", "refresh_token", "expires_in"] {
        if token.get(field).is_none() {
            bail!("token response is missing {field}");
        }
    }
    let scopes: Vec<String> = token
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("")
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let plan_usage = scopes.iter().any(|x| x == PLAN_SCOPE);
    let obj = acct
        .as_object_mut()
        .context("account record must be an object")?;
    obj.insert(
        "access_token".into(),
        token.get("access_token").cloned().unwrap(),
    );
    obj.insert(
        "refresh_token".into(),
        token.get("refresh_token").cloned().unwrap(),
    );
    obj.insert(
        "token_type".into(),
        token
            .get("token_type")
            .cloned()
            .unwrap_or_else(|| json!("Bearer")),
    );
    obj.insert(
        "expires_at".into(),
        json!(
            now()
                + token
                    .get("expires_in")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
        ),
    );
    if !scopes.is_empty() {
        obj.insert("scopes".into(), json!(scopes));
    }
    obj.insert("plan_usage".into(), json!(plan_usage));
    obj.insert("saved_at".into(), json!(chrono::Utc::now().to_rfc3339()));
    if let Some(id) = token.get("id_token") {
        obj.insert("id_token".into(), id.clone());
    }
    Ok(())
}

fn parse_query(query: &str) -> std::collections::HashMap<String, String> {
    url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect()
}

fn callback_html(text: &str) -> String {
    format!(
        "<!doctype html><meta charset=utf-8><title>Freehand</title><body style='font-family:system-ui;padding:3em'><p>{text}</p></body>"
    )
}

/// Run the ChatGPT browser sign-in with OAuth2 + PKCE and a loopback callback. The callback listener starts before
/// the browser is opened and validates `state` before any other callback field.
pub async fn login(
    new_account: bool,
    port: u16,
    open_browser: bool,
    timeout: Duration,
) -> Result<(Value, bool)> {
    let store = Store::default();
    let host_id = store.host_id()?;
    let existing = if new_account { None } else { store.active() };
    let reauth = existing
        .as_ref()
        .and_then(|e| e.get("client_id"))
        .and_then(Value::as_str)
        .is_some();
    let client_id = if reauth {
        existing
            .as_ref()
            .and_then(|e| e.get("client_id"))
            .and_then(Value::as_str)
            .unwrap()
            .to_string()
    } else {
        DYNAMIC_CLIENT_ID.to_string()
    };
    let (verifier, challenge) = pkce_pair();
    let state = random_urlsafe(32);
    let nonce = random_urlsafe(32);
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(_) if port != 0 => TcpListener::bind(("127.0.0.1", 0))?,
        Err(e) => return Err(e.into()),
    };
    listener.set_nonblocking(true)?;
    let bound_port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{bound_port}{CALLBACK_PATH}");
    let mut params = vec![
        ("client_id", client_id.clone()),
        ("response_type", "code".into()),
        ("redirect_uri", redirect_uri.clone()),
        ("scope", SCOPE.into()),
        ("resource", RESOURCE.into()),
        ("state", state.clone()),
        ("nonce", nonce.clone()),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256".into()),
        ("ext_agent_host_id", host_id),
    ];
    if reauth {
        if let Some(email) = existing
            .as_ref()
            .and_then(|e| e.get("email"))
            .and_then(Value::as_str)
        {
            params.push(("login_hint", email.to_string()));
        }
    } else {
        params.push(("agent_name_hint", AGENT_NAME.into()));
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params)
        .finish();
    let auth_url = format!("{}/api/accounts/authorize?{query}", auth_base());
    println!("Continue with ChatGPT in your browser. If it does not open, visit:\n{auth_url}");
    if open_browser {
        #[cfg(target_os = "macos")]
        let _ = std::process::Command::new("open").arg(&auth_url).spawn();
        #[cfg(target_os = "linux")]
        let _ = std::process::Command::new("xdg-open")
            .arg(&auth_url)
            .spawn();
    }
    let deadline = std::time::Instant::now() + timeout;
    let result = loop {
        if std::time::Instant::now() > deadline {
            bail!("timed out waiting for the browser sign-in");
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let mut buf = [0u8; 16384];
                let n = stream.read(&mut buf)?;
                let text = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = text
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("");
                let url = url::Url::parse(&format!("http://127.0.0.1{path}"))
                    .unwrap_or_else(|_| url::Url::parse("http://127.0.0.1/").unwrap());
                if url.path() != CALLBACK_PATH {
                    let body = callback_html("Not found.");
                    write!(
                        stream,
                        "HTTP/1.1 404 Not Found\r\ncontent-type: text/html\r\ncontent-length: {}\r\n\r\n{}",
                        body.len(),
                        body
                    )?;
                    continue;
                }
                let q = parse_query(url.query().unwrap_or(""));
                let (status, page) = if q.get("state") != Some(&state) {
                    (
                        400,
                        "This sign-in link does not match the pending Freehand sign-in.",
                    )
                } else if q.contains_key("error") {
                    (400, "ChatGPT was not connected. You can close this window.")
                } else if !q.contains_key("code") {
                    (400, "The callback did not contain an authorization code.")
                } else {
                    (
                        200,
                        "Signed in. You can close this window and return to the terminal.",
                    )
                };
                let body = callback_html(page);
                write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\ncontent-type: text/html; charset=utf-8\r\ncontent-length: {}\r\n\r\n{}",
                    body.len(),
                    body
                )?;
                if q.get("state") == Some(&state) {
                    break q;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(e) => return Err(e.into()),
        }
    };
    if let Some(error) = result.get("error") {
        bail!("ChatGPT sign-in was not completed ({error})");
    }
    let code = result
        .get("code")
        .context("callback did not contain an authorization code")?;
    let issued0 = result.get("client_id").cloned().unwrap_or_default();
    let issued = if reauth {
        if !issued0.is_empty() && issued0 != client_id {
            bail!("the callback returned a different client ID than this registration; not saved");
        }
        client_id.clone()
    } else {
        if issued0.is_empty() || issued0 == DYNAMIC_CLIENT_ID {
            bail!("registration incomplete: the callback did not contain an issued client ID");
        }
        issued0
    };
    let token = post_form(
        &format!("{}/api/accounts/oauth/token", auth_base()),
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &issued),
            ("code", code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect_uri),
            ("resource", RESOURCE),
        ],
    )
    .await?;
    let id_token = token
        .get("id_token")
        .and_then(Value::as_str)
        .context("token response did not contain an ID token")?;
    let claims = check_id_token(id_token, &issued, &nonce)?;
    if reauth
        && existing
            .as_ref()
            .and_then(|e| e.get("subject"))
            .and_then(Value::as_str)
            .is_some_and(|s| Some(s) != claims.get("sub").and_then(Value::as_str))
    {
        bail!("signed in as a different account; use `freehand login --new-account` to add it");
    }
    let _lock = store.lock()?;
    let mut data = store.read()?;
    let subject = claims
        .get("sub")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    let mut acct = data
        .get("accounts")
        .and_then(|a| a.get(&subject))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let first = acct.get("client_id").is_none();
    acct["subject"] = json!(subject);
    if let Some(v) = claims.get("email") {
        acct["email"] = v.clone();
    }
    if let Some(v) = claims.get("iss") {
        acct["issuer"] = v.clone();
    }
    acct["client_id"] = json!(issued);
    acct["ext_agent_host_id"] = json!(store.host_id()?);
    apply_token_response(&mut acct, &token)?;
    data["accounts"][claims.get("sub").and_then(Value::as_str).unwrap()] = acct.clone();
    data["active"] = claims.get("sub").cloned().unwrap();
    store.write(&data)?;
    Ok((acct, first))
}

pub async fn logout() -> Result<bool> {
    let store = Store::default();
    let _lock = store.lock()?;
    let mut data = store.read()?;
    let active = data
        .get("active")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let mut revoked = true;
    if let Some(acct) = data.get_mut("accounts").and_then(|a| a.get_mut(&active)) {
        if let (Some(refresh), Some(client)) = (
            acct.get("refresh_token")
                .and_then(Value::as_str)
                .map(str::to_string),
            acct.get("client_id")
                .and_then(Value::as_str)
                .map(str::to_string),
        ) {
            if let Ok(discovery) = reqwest::Client::new()
                .get(format!("{}/.well-known/openid-configuration", auth_base()))
                .send()
                .await
                .and_then(|r| r.error_for_status())
            {
                if let Ok(meta) = discovery.json::<Value>().await {
                    if let Some(endpoint) = meta.get("revocation_endpoint").and_then(Value::as_str)
                    {
                        revoked = post_form(
                            endpoint,
                            &[
                                ("token", &refresh),
                                ("token_type_hint", "refresh_token"),
                                ("client_id", &client),
                            ],
                        )
                        .await
                        .is_ok();
                    }
                }
            }
        }
        if let Some(obj) = acct.as_object_mut() {
            for key in ["access_token", "refresh_token", "id_token", "expires_at"] {
                obj.remove(key);
            }
        }
    }
    store.write(&data)?;
    Ok(revoked)
}
