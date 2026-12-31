//! OpenAI "Sign in with ChatGPT" (SIWC) OAuth 2.0 + PKCE dynamic client registration,
//! loopback callback listener, JWT metadata extraction, and automatic token refresh.

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use swoop_storage::SecretVault;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use uuid::Uuid;

pub const OPENAI_AUTH_URL: &str = "https://auth.openai.com/api/accounts/authorize";
pub const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
pub const OPENAI_RESOURCE_URL: &str = "https://api.openai.com/v1";
pub const CHATGPT_OAUTH_SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
pub const DYNAMIC_AGENT_CLIENT_ID: &str = "dynamic_agent_client";
pub const AGENT_NAME_HINT: &str = "Swoop";
pub const DEFAULT_CALLBACK_PORT: u16 = 1455;
const HOST_ID_VAULT_KEY: &str = "SWOOP_CHATGPT_HOST_ID";

/// OAuth token bundle & dynamically registered client metadata stored encrypted in OS SecretVault.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChatGptOAuthCredentials {
    pub client_id: String,
    pub host_id: String,
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at_unix: i64,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub plan_type: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
}

/// Public summary of stored OAuth credentials (never exposes tokens).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatGptOAuthStatus {
    pub logged_in: bool,
    pub email: Option<String>,
    pub plan_type: Option<String>,
    pub expires_at_unix: i64,
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Load stored ChatGPT OAuth credentials from `SecretVault`.
pub fn load_chatgpt_oauth(
    vault: &dyn SecretVault,
    key_name: &str,
) -> Option<ChatGptOAuthCredentials> {
    let raw = vault.get_secret(key_name).ok().flatten()?;
    if raw.trim().is_empty() {
        return None;
    }
    serde_json::from_str::<ChatGptOAuthCredentials>(&raw).ok()
}

/// Persist ChatGPT OAuth credentials into `SecretVault` (encrypted via Windows DPAPI / OS keychain).
pub fn save_chatgpt_oauth(
    vault: &dyn SecretVault,
    key_name: &str,
    creds: &ChatGptOAuthCredentials,
) -> Result<()> {
    let json = serde_json::to_string(creds).context("serialize ChatGPT OAuth credentials")?;
    vault.set_secret(key_name, &json)
}

/// Remove stored ChatGPT OAuth credentials from `SecretVault`.
pub fn clear_chatgpt_oauth(vault: &dyn SecretVault, key_name: &str) -> Result<()> {
    vault.delete_secret(key_name)
}

/// Inspect non-sensitive status of stored ChatGPT OAuth credentials.
pub fn chatgpt_oauth_status(vault: &dyn SecretVault, key_name: &str) -> ChatGptOAuthStatus {
    match load_chatgpt_oauth(vault, key_name) {
        Some(c) if !c.access_token.trim().is_empty() => ChatGptOAuthStatus {
            logged_in: true,
            email: c.email,
            plan_type: c.plan_type,
            expires_at_unix: c.expires_at_unix,
        },
        _ => ChatGptOAuthStatus {
            logged_in: false,
            email: None,
            plan_type: None,
            expires_at_unix: 0,
        },
    }
}

/// Return a persistent `ext_agent_host_id` for this Swoop installation.
pub fn ensure_host_id(vault: &dyn SecretVault) -> String {
    if let Ok(Some(existing)) = vault.get_secret(HOST_ID_VAULT_KEY)
        && !existing.trim().is_empty()
    {
        return existing;
    }
    let host_id = format!("urn:uuid:{}", Uuid::new_v4());
    let _ = vault.set_secret(HOST_ID_VAULT_KEY, &host_id);
    host_id
}

/// Thread-safe OAuth token manager that refreshes expiring tokens and persists them to `SecretVault`.
pub struct OAuthTokenManager {
    key_name: String,
    token_url: String,
    vault: Option<Arc<dyn SecretVault>>,
    creds: Mutex<ChatGptOAuthCredentials>,
}

impl OAuthTokenManager {
    pub fn new(
        key_name: impl Into<String>,
        vault: Option<Arc<dyn SecretVault>>,
        creds: ChatGptOAuthCredentials,
    ) -> Self {
        Self::with_token_url(key_name, OPENAI_TOKEN_URL, vault, creds)
    }

    pub fn with_token_url(
        key_name: impl Into<String>,
        token_url: impl Into<String>,
        vault: Option<Arc<dyn SecretVault>>,
        creds: ChatGptOAuthCredentials,
    ) -> Self {
        Self {
            key_name: key_name.into(),
            token_url: token_url.into(),
            vault,
            creds: Mutex::new(creds),
        }
    }

    /// Return a valid Bearer access token, refreshing proactively when within 120s of expiry.
    pub async fn get_valid_token(&self, client: &Client) -> Result<String> {
        let mut guard = self.creds.lock().await;
        if !guard.access_token.is_empty()
            && (guard.expires_at_unix == 0 || now_unix() + 120 < guard.expires_at_unix)
        {
            return Ok(guard.access_token.clone());
        }
        self.refresh_locked(client, &mut guard).await
    }

    /// Force an immediate refresh (e.g. after a `401 Unauthorized` response).
    pub async fn force_refresh(&self, client: &Client) -> Result<String> {
        let mut guard = self.creds.lock().await;
        self.refresh_locked(client, &mut guard).await
    }

    async fn refresh_locked(
        &self,
        client: &Client,
        creds: &mut ChatGptOAuthCredentials,
    ) -> Result<String> {
        if creds.refresh_token.trim().is_empty() {
            bail!("ChatGPT OAuth session expired and has no refresh token; please sign in again.");
        }
        let refreshed = refresh_token_with_endpoint(client, &self.token_url, creds).await?;
        *creds = refreshed;
        if let Some(vault) = &self.vault {
            let _ = save_chatgpt_oauth(vault.as_ref(), &self.key_name, creds);
        }
        Ok(creds.access_token.clone())
    }
}

/// Ensure stored credentials in `vault` are fresh before probing or one-shot CLI usage.
pub async fn ensure_fresh_oauth_token(
    vault: &dyn SecretVault,
    key_name: &str,
) -> Result<ChatGptOAuthCredentials> {
    let mut creds = load_chatgpt_oauth(vault, key_name)
        .context("ChatGPT OAuth credentials not found; please sign in first")?;
    if !creds.access_token.is_empty()
        && (creds.expires_at_unix == 0 || now_unix() + 120 < creds.expires_at_unix)
    {
        return Ok(creds);
    }
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("build HTTP client for OAuth refresh")?;
    creds = refresh_token_with_endpoint(&client, OPENAI_TOKEN_URL, &creds).await?;
    save_chatgpt_oauth(vault, key_name, &creds)?;
    Ok(creds)
}

/// Run the interactive browser OAuth 2.0 PKCE login flow for "Sign in with ChatGPT"
/// and persist the resulting credentials encrypted into `vault`.
pub async fn login_chatgpt_oauth<F>(
    vault: Arc<dyn SecretVault>,
    key_name: &str,
    open_browser: F,
    timeout: Duration,
) -> Result<ChatGptOAuthCredentials>
where
    F: FnOnce(&str) -> Result<()>,
{
    login_chatgpt_oauth_with_url(vault, key_name, |_| {}, open_browser, timeout).await
}

/// Interactive OAuth PKCE flow that also notifies `on_auth_url` as soon as the authorization URL
/// is ready so callers can display or copy it even if launching the default browser fails.
pub async fn login_chatgpt_oauth_with_url<H, F>(
    vault: Arc<dyn SecretVault>,
    key_name: &str,
    on_auth_url: H,
    open_browser: F,
    timeout: Duration,
) -> Result<ChatGptOAuthCredentials>
where
    H: FnOnce(&str),
    F: FnOnce(&str) -> Result<()>,
{
    login_chatgpt_oauth_with_endpoints_and_hook(
        vault,
        key_name,
        OPENAI_AUTH_URL,
        OPENAI_TOKEN_URL,
        on_auth_url,
        open_browser,
        timeout,
    )
    .await
}

/// Parameterized OAuth PKCE flow allowing local mock HTTP servers in tests.
pub async fn login_chatgpt_oauth_with_endpoints<F>(
    vault: Arc<dyn SecretVault>,
    key_name: &str,
    auth_endpoint: &str,
    token_endpoint: &str,
    open_browser: F,
    timeout: Duration,
) -> Result<ChatGptOAuthCredentials>
where
    F: FnOnce(&str) -> Result<()>,
{
    login_chatgpt_oauth_with_endpoints_and_hook(
        vault,
        key_name,
        auth_endpoint,
        token_endpoint,
        |_| {},
        open_browser,
        timeout,
    )
    .await
}

async fn login_chatgpt_oauth_with_endpoints_and_hook<H, F>(
    vault: Arc<dyn SecretVault>,
    key_name: &str,
    auth_endpoint: &str,
    token_endpoint: &str,
    on_auth_url: H,
    open_browser: F,
    timeout: Duration,
) -> Result<ChatGptOAuthCredentials>
where
    H: FnOnce(&str),
    F: FnOnce(&str) -> Result<()>,
{
    let listener = match TcpListener::bind(("127.0.0.1", DEFAULT_CALLBACK_PORT)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind(("127.0.0.1", 0))
            .await
            .context("bind local OAuth loopback callback listener")?,
    };
    let port = listener.local_addr()?.port();
    let redirect_uri = format!("http://127.0.0.1:{port}/auth/callback");

    let (verifier, challenge) = generate_pkce_pair();
    let state = Uuid::new_v4().simple().to_string();
    let nonce = Uuid::new_v4().simple().to_string();
    let host_id = ensure_host_id(vault.as_ref());
    let existing_client_id = load_chatgpt_oauth(vault.as_ref(), key_name)
        .map(|c| c.client_id)
        .filter(|id| !id.is_empty() && id != DYNAMIC_AGENT_CLIENT_ID);

    let auth_url = build_authorize_url(
        auth_endpoint,
        &redirect_uri,
        &challenge,
        &state,
        &nonce,
        &host_id,
        existing_client_id.as_deref(),
    );

    on_auth_url(&auth_url);
    if let Err(err) = open_browser(&auth_url) {
        tracing::warn!(error = %err, "failed to launch default browser; user can copy login URL");
    }

    let cb = tokio::time::timeout(timeout, await_oauth_callback(listener, &state))
        .await
        .context("timed out waiting for ChatGPT OAuth browser callback")??;

    let req_client_id = cb
        .client_id
        .or(existing_client_id)
        .unwrap_or_else(|| DYNAMIC_AGENT_CLIENT_ID.to_string());

    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("build HTTP client for OAuth token exchange")?;

    let mut creds = exchange_authorization_code(
        &client,
        token_endpoint,
        &cb.code,
        &redirect_uri,
        &req_client_id,
        &verifier,
        &host_id,
    )
    .await?;

    if creds.client_id.is_empty() {
        creds.client_id = req_client_id;
    }

    save_chatgpt_oauth(vault.as_ref(), key_name, &creds)?;
    Ok(creds)
}

/// Build the OpenAI Sign in with ChatGPT authorization URL.
pub fn build_authorize_url(
    auth_endpoint: &str,
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
    nonce: &str,
    host_id: &str,
    existing_client_id: Option<&str>,
) -> String {
    let is_dynamic = existing_client_id
        .map(|id| id.trim().is_empty() || id == DYNAMIC_AGENT_CLIENT_ID)
        .unwrap_or(true);
    let client_id = if is_dynamic {
        DYNAMIC_AGENT_CLIENT_ID
    } else {
        existing_client_id.unwrap_or(DYNAMIC_AGENT_CLIENT_ID)
    };

    let mut params = vec![
        ("client_id", client_id.to_string()),
        ("response_type", "code".to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("scope", CHATGPT_OAUTH_SCOPES.to_string()),
        ("resource", OPENAI_RESOURCE_URL.to_string()),
        ("code_challenge", code_challenge.to_string()),
        ("code_challenge_method", "S256".to_string()),
        ("state", state.to_string()),
        ("nonce", nonce.to_string()),
        ("ext_agent_host_id", host_id.to_string()),
    ];
    if is_dynamic {
        params.push(("agent_name_hint", AGENT_NAME_HINT.to_string()));
    }

    let query = encode_form_params(&params);
    let sep = if auth_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    format!("{auth_endpoint}{sep}{query}")
}

struct CallbackData {
    code: String,
    client_id: Option<String>,
}

async fn await_oauth_callback(listener: TcpListener, expected_state: &str) -> Result<CallbackData> {
    loop {
        let (mut socket, _) = listener.accept().await?;
        let mut buf = vec![0u8; 8192];
        let n = socket.read(&mut buf).await.unwrap_or(0);
        if n == 0 {
            continue;
        }
        let req = String::from_utf8_lossy(&buf[..n]);
        let first_line = req.lines().next().unwrap_or_default();
        let target = first_line.split_whitespace().nth(1).unwrap_or("/");

        if !target.starts_with("/auth/callback") {
            let _ = write_http_html(
                &mut socket,
                "404 Not Found",
                "<!doctype html><html><body>Waiting for OAuth callback...</body></html>",
            )
            .await;
            continue;
        }

        let query = target.split_once('?').map(|(_, q)| q).unwrap_or("");
        let params = parse_query_params(query);

        if let Some(err) = params.get("error") {
            let desc = params
                .get("error_description")
                .cloned()
                .unwrap_or_else(|| err.clone());
            let _ =
                write_http_html(&mut socket, "400 Bad Request", &callback_html(false, &desc)).await;
            bail!("ChatGPT authorization declined: {desc}");
        }

        let state = params.get("state").map(String::as_str).unwrap_or("");
        if state != expected_state {
            let _ = write_http_html(
                &mut socket,
                "400 Bad Request",
                &callback_html(false, "Invalid OAuth state parameter."),
            )
            .await;
            bail!("OAuth state mismatch; ignoring callback");
        }

        let Some(code) = params.get("code").filter(|c| !c.is_empty()).cloned() else {
            let _ = write_http_html(
                &mut socket,
                "400 Bad Request",
                &callback_html(false, "Missing authorization code."),
            )
            .await;
            bail!("OAuth callback missing authorization code");
        };

        let _ = write_http_html(
            &mut socket,
            "200 OK",
            &callback_html(
                true,
                "Authorization complete. You can close this tab and return to Swoop.",
            ),
        )
        .await;

        return Ok(CallbackData {
            code,
            client_id: params.get("client_id").filter(|s| !s.is_empty()).cloned(),
        });
    }
}

async fn write_http_html(
    socket: &mut tokio::net::TcpStream,
    status: &str,
    html: &str,
) -> Result<()> {
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    );
    socket.write_all(resp.as_bytes()).await?;
    let _ = socket.shutdown().await;
    Ok(())
}

fn callback_html(ok: bool, msg: &str) -> String {
    let title = if ok {
        "Swoop · 授权成功"
    } else {
        "Swoop · 授权失败"
    };
    let badge = if ok { "Authorized" } else { "Error" };
    let safe_msg = msg
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<!doctype html><html><head><meta charset='utf-8'><title>{title}</title>\
        <style>body{{margin:0;height:100vh;display:flex;align-items:center;justify-content:center;\
        background:#1A1A1A;color:#F4F4F5;font-family:'Segoe UI Variable','Microsoft YaHei UI',sans-serif;}}\
        .card{{background:#212121;border:1px solid rgba(255,255,255,0.09);border-radius:12px;\
        padding:28px 32px;max-width:420px;text-align:center;}}\
        .tag{{display:inline-block;padding:3px 10px;border-radius:99px;font-size:12px;\
        background:rgba(255,255,255,0.08);margin-bottom:12px;}}\
        h2{{margin:0 0 8px;font-size:17px;}}p{{margin:0;color:#A1A1AA;font-size:13px;line-height:1.5;}}</style>\
        </head><body><div class='card'><span class='tag'>{badge}</span><h2>{title}</h2><p>{safe_msg}</p></div></body></html>"
    )
}

async fn exchange_authorization_code(
    client: &Client,
    token_endpoint: &str,
    code: &str,
    redirect_uri: &str,
    client_id: &str,
    code_verifier: &str,
    host_id: &str,
) -> Result<ChatGptOAuthCredentials> {
    let form = encode_form_params(&[
        ("grant_type", "authorization_code".to_string()),
        ("code", code.to_string()),
        ("redirect_uri", redirect_uri.to_string()),
        ("client_id", client_id.to_string()),
        ("code_verifier", code_verifier.to_string()),
        ("resource", OPENAI_RESOURCE_URL.to_string()),
    ]);
    let resp = client
        .post(token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .with_context(|| format!("POST {token_endpoint}"))?;
    let status = resp.status();
    let raw = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let preview: String = raw.chars().take(240).collect();
        bail!("OAuth token exchange failed ({status}): {preview}");
    }
    let json: Value = serde_json::from_str(&raw).context("decode OAuth token response JSON")?;
    parse_token_response(&json, client_id, host_id, None)
}

async fn refresh_token_with_endpoint(
    client: &Client,
    token_endpoint: &str,
    prev: &ChatGptOAuthCredentials,
) -> Result<ChatGptOAuthCredentials> {
    let form = encode_form_params(&[
        ("grant_type", "refresh_token".to_string()),
        ("refresh_token", prev.refresh_token.clone()),
        ("client_id", prev.client_id.clone()),
        ("resource", OPENAI_RESOURCE_URL.to_string()),
    ]);
    let resp = client
        .post(token_endpoint)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .with_context(|| format!("POST {token_endpoint} (refresh)"))?;
    let status = resp.status();
    let raw = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        let preview: String = raw.chars().take(240).collect();
        bail!("OAuth token refresh failed ({status}): {preview}");
    }
    let json: Value = serde_json::from_str(&raw).context("decode OAuth refresh response JSON")?;
    parse_token_response(&json, &prev.client_id, &prev.host_id, Some(prev))
}

fn parse_token_response(
    json: &Value,
    fallback_client_id: &str,
    host_id: &str,
    prev: Option<&ChatGptOAuthCredentials>,
) -> Result<ChatGptOAuthCredentials> {
    let access_token = json
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .context("OAuth response missing access_token")?
        .to_string();
    let refresh_token = json
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| prev.map(|p| p.refresh_token.clone()))
        .unwrap_or_default();
    let client_id = json
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_client_id)
        .to_string();
    let expires_in = json
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let expires_at_unix = now_unix() + expires_in.max(60);

    let jwt_claims = json
        .get("id_token")
        .and_then(Value::as_str)
        .and_then(decode_jwt_claims)
        .or_else(|| decode_jwt_claims(&access_token));

    let email = jwt_claims
        .as_ref()
        .and_then(|c| c.get("email").and_then(Value::as_str).map(str::to_string))
        .or_else(|| prev.and_then(|p| p.email.clone()));
    let auth_ns = jwt_claims
        .as_ref()
        .and_then(|c| c.get("https://api.openai.com/auth"));
    let plan_type = auth_ns
        .and_then(|a| a.get("chatgpt_plan_type"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| prev.and_then(|p| p.plan_type.clone()));
    let account_id = auth_ns
        .and_then(|a| a.get("chatgpt_account_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| prev.and_then(|p| p.account_id.clone()));

    Ok(ChatGptOAuthCredentials {
        client_id,
        host_id: host_id.to_string(),
        access_token,
        refresh_token,
        expires_at_unix,
        email,
        plan_type,
        account_id,
    })
}

/// Decode the middle payload JSON of an unverified JWT purely for display metadata (`email`, `plan_type`).
pub fn decode_jwt_claims(jwt: &str) -> Option<Value> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    serde_json::from_slice(&decoded).ok()
}

/// Generate a `(code_verifier, code_challenge)` S256 PKCE pair from OS CSPRNG entropy.
pub fn generate_pkce_pair() -> (String, String) {
    let mut raw = [0u8; 32];
    raw[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    raw[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    let verifier = URL_SAFE_NO_PAD.encode(raw);
    let digest = sha256(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(digest);
    (verifier, challenge)
}

fn encode_form_params(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn parse_query_params(query: &str) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(hex_upper(b >> 4));
            out.push(hex_upper(b & 0x0F));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        _ => (b'A' + (nibble - 10)) as char,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(h), Some(l)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                    continue;
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Standard FIPS 180-4 SHA-256 used for PKCE S256 challenge generation.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0x00);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in w[..16].iter_mut().enumerate() {
            let o = i * 4;
            *word = u32::from_be_bytes([chunk[o], chunk[o + 1], chunk[o + 2], chunk[o + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use swoop_storage::InMemorySecretVault;

    #[test]
    fn sha256_matches_nist_vector() {
        let digest = sha256(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn authorize_url_switches_between_dynamic_and_issued_client_id() {
        let dyn_url = build_authorize_url(
            OPENAI_AUTH_URL,
            "http://127.0.0.1:1455/auth/callback",
            "chal123",
            "state1",
            "nonce1",
            "urn:uuid:host-1",
            None,
        );
        assert!(dyn_url.contains("client_id=dynamic_agent_client"));
        assert!(dyn_url.contains("agent_name_hint=Swoop"));
        assert!(dyn_url.contains("chatgpt.tokens.use.direct"));

        let issued_url = build_authorize_url(
            OPENAI_AUTH_URL,
            "http://127.0.0.1:1455/auth/callback",
            "chal123",
            "state1",
            "nonce1",
            "urn:uuid:host-1",
            Some("oaiapp_abc123"),
        );
        assert!(issued_url.contains("client_id=oaiapp_abc123"));
        assert!(!issued_url.contains("agent_name_hint="));
    }

    #[tokio::test]
    async fn oauth_loopback_exchange_and_refresh_persist_to_vault() {
        let vault: Arc<dyn SecretVault> = Arc::new(InMemorySecretVault::default());

        // Mock OpenAI token server
        let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_addr = token_listener.local_addr().unwrap();
        let token_url = format!("http://{token_addr}/oauth/token");

        tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = token_listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
                let claims = URL_SAFE_NO_PAD.encode(
                    r#"{"email":"dev@example.com","https://api.openai.com/auth":{"chatgpt_plan_type":"plus","chatgpt_account_id":"acct_1"}}"#,
                );
                let jwt = format!("{header}.{claims}.sig");
                let body = if idx == 0 {
                    assert!(req.contains("grant_type=authorization_code"));
                    format!(
                        r#"{{"access_token":"tok_initial","refresh_token":"ref_1","expires_in":3600,"client_id":"oaiapp_issued_1","id_token":"{jwt}"}}"#
                    )
                } else {
                    assert!(req.contains("grant_type=refresh_token"));
                    r#"{"access_token":"tok_refreshed","refresh_token":"ref_2","expires_in":3600}"#
                        .to_string()
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let creds = login_chatgpt_oauth_with_endpoints(
            vault.clone(),
            "SWOOP_CHATGPT_OAUTH",
            "http://127.0.0.1/authorize",
            &token_url,
            |url| {
                // Simulate browser redirect hitting the loopback callback URL
                let q = url.split_once('?').unwrap().1;
                let params = parse_query_params(q);
                let redirect = params.get("redirect_uri").unwrap().clone();
                let state = params.get("state").unwrap().clone();
                tokio::spawn(async move {
                    let cb_url = format!("{redirect}?code=authcode_xyz&state={state}");
                    let _ = Client::new().get(cb_url).send().await;
                });
                Ok(())
            },
            Duration::from_secs(5),
        )
        .await
        .unwrap();

        assert_eq!(creds.client_id, "oaiapp_issued_1");
        assert_eq!(creds.access_token, "tok_initial");
        assert_eq!(creds.email.as_deref(), Some("dev@example.com"));
        assert_eq!(creds.plan_type.as_deref(), Some("plus"));

        let stored = load_chatgpt_oauth(vault.as_ref(), "SWOOP_CHATGPT_OAUTH").unwrap();
        assert_eq!(stored.access_token, "tok_initial");

        // Force refresh and verify persistence in SecretVault
        let mgr = OAuthTokenManager::with_token_url(
            "SWOOP_CHATGPT_OAUTH",
            &token_url,
            Some(vault.clone()),
            stored,
        );
        let next_tok = mgr.force_refresh(&Client::new()).await.unwrap();
        assert_eq!(next_tok, "tok_refreshed");
        let updated = load_chatgpt_oauth(vault.as_ref(), "SWOOP_CHATGPT_OAUTH").unwrap();
        assert_eq!(updated.access_token, "tok_refreshed");
        assert_eq!(updated.refresh_token, "ref_2");
    }
}
