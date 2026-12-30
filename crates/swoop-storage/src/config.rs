//! Persistent TOML configuration and standard local data directory resolution.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Return the default local Swoop data directory (`%USERPROFILE%\.swoop` on Windows, `~/.swoop` elsewhere).
pub fn default_data_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return PathBuf::from(profile).join(".swoop");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".swoop");
    }
    PathBuf::from(".swoop")
}

/// Default official website homepage URL.
pub const OFFICIAL_WEBSITE_URL: &str = "https://swoop.autos";

/// Default update manifest endpoint hosted on the official Swoop website.
pub const DEFAULT_UPDATE_CHECK_URL: &str = "https://swoop.autos/latest.json";

/// Top-level local configuration stored in `config.toml` (never holds plaintext API keys).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwoopConfig {
    /// Name of the active provider profile in `providers`.
    pub active_provider: String,
    /// Configured model provider endpoints (secrets live in OS vault or env vars).
    pub providers: Vec<ProviderEntry>,
    /// UI language preference: `"auto"`, `"zh-CN"`, `"en-US"`, `"zh-TW"`, `"ja-JP"`.
    #[serde(default = "default_language")]
    pub language: String,
    /// UI theme preference: `"system"`, `"light"`, `"dark"`.
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Legacy dry-run preview field retained for TOML backwards compatibility.
    #[serde(default)]
    pub default_dry_run: bool,
    /// Default teach / guide mode (draw persistent step highlights and wait for user click).
    #[serde(default)]
    pub default_teach_mode: bool,
    /// Global push-to-talk key, such as `F8` or `F9`.
    #[serde(default = "default_voice_hotkey")]
    pub voice_hotkey: String,
    /// Global double-press emergency stop key, such as `ESC` or `PAUSE`.
    #[serde(default = "default_cancel_hotkey")]
    pub cancel_hotkey: String,
    /// Whether the first-run interactive setup tutorial has been completed or skipped.
    #[serde(default)]
    pub onboarding_completed: bool,
    /// JPEG compression quality (50..=95) for screenshots sent to vision models.
    #[serde(default = "default_jpeg_quality")]
    pub jpeg_quality: u8,
    /// Optional UIA control-center coordinate snapping (off by default to avoid shifting visual clicks).
    #[serde(default)]
    pub enable_uia_snap: bool,
    /// Optional built-in local tools (`filesystem`, `table`, `browser`, `desktop`, `uia`) exposed to the planner.
    /// Off by default so pure GUI tasks stay focused on a lean visual toolset.
    #[serde(default)]
    pub enable_local_tools: bool,
    /// User-editable safety policy persisted in `config.toml`.
    #[serde(default)]
    pub policy: StoredPolicyConfig,
    /// Speech recognition configuration (defaults to OS built-in speech recognition with no API key required).
    #[serde(default)]
    pub voice: VoiceConfig,
    /// User-configured external MCP servers (Stdio or HTTP) mounted alongside built-in local tools.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerEntry>,
    /// Official update manifest JSON endpoint (defaults to `https://swoop.autos/latest.json`).
    #[serde(default = "default_update_check_url")]
    pub update_check_url: String,
    /// Whether Swoop Desktop silently checks for new releases on startup.
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
}

fn default_update_check_url() -> String {
    DEFAULT_UPDATE_CHECK_URL.into()
}

fn default_auto_check_updates() -> bool {
    true
}

fn default_language() -> String {
    "auto".into()
}

fn default_theme() -> String {
    "system".into()
}

fn default_jpeg_quality() -> u8 {
    82
}

fn default_voice_hotkey() -> String {
    "F8".into()
}
fn default_cancel_hotkey() -> String {
    "ESC".into()
}

/// Editable safety policy settings stored alongside `SwoopConfig`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredPolicyConfig {
    #[serde(default = "default_denied_processes")]
    pub denied_processes: Vec<String>,
    #[serde(default = "default_confirm_title_keywords")]
    pub confirm_title_keywords: Vec<String>,
    #[serde(default = "default_confirm_tool_patterns")]
    pub confirm_tool_patterns: Vec<String>,
    #[serde(default = "default_max_steps")]
    pub max_steps_per_task: u32,
    #[serde(default = "default_max_cost")]
    pub max_session_cost_usd: Option<f64>,
}

fn default_denied_processes() -> Vec<String> {
    vec![
        "1password.exe".into(),
        "bitwarden.exe".into(),
        "keepass.exe".into(),
    ]
}

fn default_confirm_title_keywords() -> Vec<String> {
    vec![
        "checkout".into(),
        "payment".into(),
        "付款".into(),
        "转账".into(),
        "删除".into(),
    ]
}

fn default_confirm_tool_patterns() -> Vec<String> {
    vec![
        "rm -rf".into(),
        "remove-item".into(),
        "del /f".into(),
        "format ".into(),
        "shutdown".into(),
        "drop table".into(),
        "git push --force".into(),
    ]
}

fn default_max_steps() -> u32 {
    30
}

fn default_max_cost() -> Option<f64> {
    Some(2.0)
}

impl Default for StoredPolicyConfig {
    fn default() -> Self {
        Self {
            denied_processes: default_denied_processes(),
            confirm_title_keywords: default_confirm_title_keywords(),
            confirm_tool_patterns: default_confirm_tool_patterns(),
            max_steps_per_task: default_max_steps(),
            max_session_cost_usd: default_max_cost(),
        }
    }
}

/// Speech recognition settings: defaults to OS built-in speech recognition (`engine = "system"`),
/// while allowing users to optionally connect any external or local voice/ASR model (`engine = "model"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceConfig {
    /// Active speech engine: `"system"` (default built-in OS ASR), `"model"` (custom voice model), or `"disabled"`.
    #[serde(default = "default_voice_engine")]
    pub engine: String,
    /// Capture trigger mode: `"push_to_talk"` or `"continuous_vad"`.
    #[serde(default = "default_voice_mode")]
    pub mode: String,
    /// Preferred speech recognition language hint: `"auto"`, `"zh"`, `"en"`, `"ja"`.
    #[serde(default = "default_language")]
    pub language: String,
    /// Selected microphone device name (empty string means system default microphone).
    #[serde(default)]
    pub microphone: String,
    /// Send task-time screen snapshots to the selected OpenAI Realtime service.
    #[serde(default)]
    pub live_collaboration: bool,
    /// Conversation model, separate from the push-to-talk transcription model.
    #[serde(default = "default_live_model")]
    pub live_model: String,
    /// Active voice model profile name when `engine == "model"` (empty by default).
    #[serde(default)]
    pub active_provider: String,
    /// Optional external or local voice/ASR model providers (empty by default).
    #[serde(default)]
    pub providers: Vec<VoiceProviderEntry>,
}

fn default_voice_engine() -> String {
    "system".into()
}

fn default_voice_mode() -> String {
    "push_to_talk".into()
}

fn default_live_model() -> String {
    "gpt-realtime".into()
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            engine: default_voice_engine(),
            mode: default_voice_mode(),
            language: default_language(),
            microphone: String::new(),
            live_collaboration: false,
            live_model: default_live_model(),
            active_provider: String::new(),
            providers: Vec::new(),
        }
    }
}

impl VoiceConfig {
    /// Find the active (or specifically named) optional voice provider entry.
    pub fn find_provider(&self, name: Option<&str>) -> Option<&VoiceProviderEntry> {
        let target = name.unwrap_or(self.active_provider.as_str());
        if target.is_empty() {
            return None;
        }
        self.providers
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(target))
    }
}

/// Optional external/local speech-to-text model provider (API key sealed in OS vault).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceProviderEntry {
    pub name: String,
    /// Protocol family: batch ASR (`"auto"`, `"form"`, `"deepseek_asr"`, `"chat_audio"`) or realtime WebSocket ASR (`"openai_realtime"`, `"aliyun_realtime"`).
    #[serde(default = "default_voice_protocol")]
    pub protocol: String,
    pub base_url: String,
    pub model_id: String,
    /// Vault key or environment variable name (empty / unused for local unauthenticated servers).
    #[serde(default)]
    pub key_name: String,
    /// Cached endpoint URL discovered by Voice Auto-Probe.
    #[serde(default)]
    pub detected_endpoint: Option<String>,
    /// Cached wire protocol discovered by Voice Auto-Probe.
    #[serde(default)]
    pub detected_protocol: Option<String>,
}

fn default_voice_protocol() -> String {
    "auto".into()
}

impl VoiceProviderEntry {
    pub fn effective_protocol(&self) -> &str {
        if self.protocol.eq_ignore_ascii_case("auto") {
            self.detected_protocol.as_deref().unwrap_or(&self.protocol)
        } else {
            &self.protocol
        }
    }
}

fn default_mcp_transport() -> String {
    "stdio".into()
}

fn default_mcp_enabled() -> bool {
    true
}

fn default_mcp_timeout_secs() -> u64 {
    20
}

/// Configuration for a user-managed external MCP (Model Context Protocol) server.
///
/// Secrets are never stored in plaintext inside `config.toml`; HTTP bearer tokens are referenced
/// via `token_key_name` (looked up from the OS encrypted secret vault or environment variables),
/// and `env` values may use `${SECRET_NAME}` placeholders resolved from the vault/environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerEntry {
    /// Unique server name used as the tool namespace (`<name>__<tool>`).
    pub name: String,
    /// Transport protocol: `"stdio"` (local child process) or `"http"` (JSON-RPC over HTTP/S).
    #[serde(default = "default_mcp_transport")]
    pub transport: String,
    /// Whether this MCP server is enabled and mounted automatically into tasks.
    #[serde(default = "default_mcp_enabled")]
    pub enabled: bool,
    /// Executable program for `"stdio"` servers (e.g. `"npx"`, `"uvx"`, `"node"`, `"python"`).
    #[serde(default)]
    pub command: String,
    /// Command-line arguments for `"stdio"` servers.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables for `"stdio"` servers (`${KEY}` placeholders resolve via vault/env).
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Endpoint URL for `"http"` MCP servers (e.g. `"http://127.0.0.1:8080/mcp"`).
    #[serde(default)]
    pub url: String,
    /// Optional vault/env key name holding a Bearer token for `"http"` MCP servers.
    #[serde(default)]
    pub token_key_name: String,
    /// Per-call timeout in seconds (clamped to `3..=120`, default `20`).
    #[serde(default = "default_mcp_timeout_secs")]
    pub timeout_secs: u64,
}

impl McpServerEntry {
    /// Parse standard `{"mcpServers": { "name": { ... } }}` (or bare `{ "name": { ... } }`) JSON
    /// used across desktop MCP ecosystems into validated [`McpServerEntry`] records.
    pub fn parse_mcp_servers_json(raw: &str) -> Result<Vec<Self>> {
        let root: serde_json::Value =
            serde_json::from_str(raw).context("parse MCP servers JSON")?;
        let map = root
            .get("mcpServers")
            .and_then(serde_json::Value::as_object)
            .or_else(|| root.as_object())
            .context("expected JSON object or {\"mcpServers\": {...}}")?;

        let mut out = Vec::with_capacity(map.len());
        for (name, spec) in map {
            let clean_name = name.trim().to_string();
            if clean_name.is_empty() {
                continue;
            }
            let Some(obj) = spec.as_object() else {
                continue;
            };
            let url = obj
                .get("url")
                .or_else(|| obj.get("endpoint"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let command = obj
                .get("command")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let transport = obj
                .get("transport")
                .or_else(|| obj.get("type"))
                .and_then(serde_json::Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| matches!(s.as_str(), "stdio" | "http"))
                .unwrap_or_else(|| {
                    if !url.is_empty() && command.is_empty() {
                        "http".into()
                    } else {
                        "stdio".into()
                    }
                });
            let enabled = obj
                .get("disabled")
                .and_then(serde_json::Value::as_bool)
                .map(|d| !d)
                .or_else(|| obj.get("enabled").and_then(serde_json::Value::as_bool))
                .unwrap_or(true);
            let args = obj
                .get("args")
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut env = std::collections::BTreeMap::new();
            if let Some(env_obj) = obj.get("env").and_then(serde_json::Value::as_object) {
                for (k, v) in env_obj {
                    if let Some(val) = v.as_str() {
                        env.insert(k.clone(), val.to_string());
                    }
                }
            }
            let token_key_name = obj
                .get("token_key_name")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            let timeout_secs = obj
                .get("timeout_secs")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(default_mcp_timeout_secs())
                .clamp(3, 120);

            if transport == "http" && url.is_empty() {
                anyhow::bail!("MCP server '{clean_name}' uses http transport but has no 'url'");
            }
            if transport == "stdio" && command.is_empty() {
                anyhow::bail!(
                    "MCP server '{clean_name}' uses stdio transport but has no 'command'"
                );
            }
            out.push(Self {
                name: clean_name,
                transport,
                enabled,
                command,
                args,
                env,
                url,
                token_key_name,
                timeout_secs,
            });
        }
        anyhow::ensure!(!out.is_empty(), "no valid MCP server entries found in JSON");
        Ok(out)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEntry {
    pub name: String,
    /// Protocol family: `"openai_chat"`, `"openai_responses"`, `"anthropic"`, `"deepseek"`, `"ollama"`.
    pub protocol: String,
    pub base_url: String,
    pub model_id: String,
    /// Vault key or environment variable name used to look up the API key.
    pub key_name: String,
    /// Calibrated coordinate protocol (`"pixel"` or `"norm_1000"`). Auto-populated by probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinate_space: Option<String>,
}

impl Default for SwoopConfig {
    fn default() -> Self {
        Self {
            active_provider: "openai".into(),
            providers: vec![
                ProviderEntry {
                    name: "openai".into(),
                    protocol: "openai_chat".into(),
                    base_url: "https://api.openai.com/v1".into(),
                    model_id: "gpt-4.1".into(),
                    key_name: "OPENAI_API_KEY".into(),
                    coordinate_space: None,
                },
                ProviderEntry {
                    name: "anthropic".into(),
                    protocol: "anthropic".into(),
                    base_url: "https://api.anthropic.com".into(),
                    model_id: "claude-sonnet-4-20250514".into(),
                    key_name: "ANTHROPIC_API_KEY".into(),
                    coordinate_space: None,
                },
                ProviderEntry {
                    name: "deepseek".into(),
                    protocol: "openai_chat".into(),
                    base_url: "https://api.deepseek.com/v1".into(),
                    model_id: "deepseek-chat".into(),
                    key_name: "DEEPSEEK_API_KEY".into(),
                    coordinate_space: None,
                },
            ],
            language: default_language(),
            theme: default_theme(),
            default_dry_run: false,
            default_teach_mode: false,
            voice_hotkey: default_voice_hotkey(),
            cancel_hotkey: default_cancel_hotkey(),
            onboarding_completed: false,
            jpeg_quality: 82,
            enable_uia_snap: false,
            enable_local_tools: false,
            policy: StoredPolicyConfig::default(),
            voice: VoiceConfig::default(),
            mcp_servers: Vec::new(),
            update_check_url: default_update_check_url(),
            auto_check_updates: default_auto_check_updates(),
        }
    }
}

impl SwoopConfig {
    /// Load configuration from `path`, returning `Default` if the file does not exist yet.
    pub fn load_or_default(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("read config file {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("parse config file {}", path.display()))?;
        Ok(cfg)
    }

    /// Save configuration to `path`.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create config dir {}", parent.display()))?;
        }
        let raw = toml::to_string_pretty(self).context("serialize config to TOML")?;
        std::fs::write(path, raw)
            .with_context(|| format!("write config file {}", path.display()))?;
        Ok(())
    }

    /// Find the active (or specifically named) provider entry.
    pub fn find_provider(&self, name: Option<&str>) -> Option<&ProviderEntry> {
        let target = name.unwrap_or(self.active_provider.as_str());
        self.providers
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backwards_compatible_with_legacy_config_without_language_or_theme() {
        let legacy = r#"
active_provider = "openai"
default_dry_run = true
jpeg_quality = 82

[[providers]]
name = "openai"
protocol = "openai_chat"
base_url = "https://api.openai.com/v1"
model_id = "gpt-4.1"
key_name = "OPENAI_API_KEY"
"#;
        let cfg: SwoopConfig = toml::from_str(legacy).unwrap();
        assert_eq!(cfg.language, "auto");
        assert_eq!(cfg.theme, "system");
        assert!(!cfg.default_teach_mode);
        assert!(!cfg.onboarding_completed);
        assert_eq!(cfg.policy.max_steps_per_task, 30);
        assert_eq!(cfg.voice.engine, "system");
        assert!(cfg.voice.providers.is_empty());
        assert!(cfg.voice.active_provider.is_empty());
        assert!(!cfg.enable_uia_snap);
        assert!(!cfg.enable_local_tools);
        assert!(cfg.mcp_servers.is_empty());
        assert_eq!(cfg.update_check_url, DEFAULT_UPDATE_CHECK_URL);
        assert!(cfg.auto_check_updates);
        assert_eq!(cfg.providers[0].coordinate_space, None);
    }

    #[test]
    fn parses_standard_mcp_servers_json_for_stdio_and_http() {
        let json = r#"{
            "mcpServers": {
                "filesystem_extra": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-filesystem", "D:/Work"],
                    "env": { "NODE_ENV": "production" }
                },
                "remote_notes": {
                    "url": "http://127.0.0.1:8787/mcp",
                    "token_key_name": "NOTES_MCP_TOKEN",
                    "disabled": true
                }
            }
        }"#;
        let parsed = McpServerEntry::parse_mcp_servers_json(json).unwrap();
        assert_eq!(parsed.len(), 2);
        let fs = parsed
            .iter()
            .find(|m| m.name == "filesystem_extra")
            .unwrap();
        assert_eq!(fs.transport, "stdio");
        assert!(fs.enabled);
        assert_eq!(fs.command, "npx");
        assert_eq!(fs.args.len(), 3);
        assert_eq!(
            fs.env.get("NODE_ENV").map(String::as_str),
            Some("production")
        );

        let remote = parsed.iter().find(|m| m.name == "remote_notes").unwrap();
        assert_eq!(remote.transport, "http");
        assert!(!remote.enabled);
        assert_eq!(remote.url, "http://127.0.0.1:8787/mcp");
        assert_eq!(remote.token_key_name, "NOTES_MCP_TOKEN");
    }
}
