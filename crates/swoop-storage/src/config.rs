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
    /// Default execution safety mode (`false` = live mouse/keyboard control, `true` = dry-run preview only).
    #[serde(default)]
    pub default_dry_run: bool,
    /// Default teach / annotate-only mode.
    #[serde(default)]
    pub default_teach_mode: bool,
    /// JPEG compression quality (50..=95) for screenshots sent to vision models.
    #[serde(default = "default_jpeg_quality")]
    pub jpeg_quality: u8,
    /// User-editable safety policy persisted in `config.toml`.
    #[serde(default)]
    pub policy: StoredPolicyConfig,
    /// Speech recognition configuration (defaults to OS built-in speech recognition with no API key required).
    #[serde(default)]
    pub voice: VoiceConfig,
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

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            engine: default_voice_engine(),
            mode: default_voice_mode(),
            language: default_language(),
            microphone: String::new(),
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
    /// Protocol family: `"auto"`, `"form"` (`/audio/transcriptions`), `"deepseek_asr"` (`/v1/tools/asr`), `"chat_audio"` (`/chat/completions` with `input_audio`).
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEntry {
    pub name: String,
    /// Protocol family: `"openai_chat"`, `"openai_responses"`, `"anthropic"`, `"deepseek"`, `"ollama"`.
    pub protocol: String,
    pub base_url: String,
    pub model_id: String,
    /// Vault key or environment variable name used to look up the API key.
    pub key_name: String,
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
                },
                ProviderEntry {
                    name: "anthropic".into(),
                    protocol: "anthropic".into(),
                    base_url: "https://api.anthropic.com".into(),
                    model_id: "claude-sonnet-4-20250514".into(),
                    key_name: "ANTHROPIC_API_KEY".into(),
                },
                ProviderEntry {
                    name: "deepseek".into(),
                    protocol: "openai_chat".into(),
                    base_url: "https://api.deepseek.com/v1".into(),
                    model_id: "deepseek-chat".into(),
                    key_name: "DEEPSEEK_API_KEY".into(),
                },
            ],
            language: default_language(),
            theme: default_theme(),
            default_dry_run: false,
            default_teach_mode: false,
            jpeg_quality: 82,
            policy: StoredPolicyConfig::default(),
            voice: VoiceConfig::default(),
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
        assert_eq!(cfg.policy.max_steps_per_task, 30);
        assert_eq!(cfg.voice.engine, "system");
        assert!(cfg.voice.providers.is_empty());
        assert!(cfg.voice.active_provider.is_empty());
    }
}
