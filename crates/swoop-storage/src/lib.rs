//! Persistent storage for input drafts, session history, user preferences, config, and secret vaults.

pub mod config;
#[cfg(target_os = "windows")]
pub mod dpapi;
#[cfg(not(target_os = "windows"))]
pub mod keychain;
pub mod sqlite;

pub use config::{
    DEFAULT_UPDATE_CHECK_URL, McpServerEntry, OFFICIAL_WEBSITE_URL, ProviderEntry,
    StoredPolicyConfig, SwoopConfig, VoiceConfig, VoiceProviderEntry, default_data_dir,
};
#[cfg(target_os = "windows")]
pub use dpapi::DpapiSecretVault;
pub use sqlite::{SessionRecord, SqliteStore};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Persisted input-box draft so switching windows never loses unsent text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDraft {
    pub text: String,
    pub cursor_pos: usize,
    pub updated_at: DateTime<Utc>,
}

impl InputDraft {
    pub fn new(text: impl Into<String>, cursor_pos: usize) -> Self {
        let text = text.into();
        let cursor_pos = cursor_pos.min(text.len());
        Self {
            text,
            cursor_pos,
            updated_at: Utc::now(),
        }
    }
}

/// Trait for saving and restoring unsent input box drafts.
pub trait DraftStore: Send + Sync {
    fn save_draft(&self, draft: InputDraft) -> Result<()>;
    fn load_draft(&self) -> Result<Option<InputDraft>>;
    fn clear_draft(&self) -> Result<()>;
}

/// Thread-safe in-memory draft store (ideal for tests or ephemeral sessions).
#[derive(Default)]
pub struct InMemoryDraftStore {
    inner: RwLock<Option<InputDraft>>,
}

impl DraftStore for InMemoryDraftStore {
    fn save_draft(&self, draft: InputDraft) -> Result<()> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| anyhow::anyhow!("draft lock poisoned"))?;
        *guard = Some(draft);
        Ok(())
    }

    fn load_draft(&self) -> Result<Option<InputDraft>> {
        let guard = self
            .inner
            .read()
            .map_err(|_| anyhow::anyhow!("draft lock poisoned"))?;
        Ok(guard.clone())
    }

    fn clear_draft(&self) -> Result<()> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| anyhow::anyhow!("draft lock poisoned"))?;
        *guard = None;
        Ok(())
    }
}

/// File-backed JSON draft store for crash-safe persistence across restarts.
pub struct FileDraftStore {
    path: PathBuf,
}

impl FileDraftStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }
}

impl DraftStore for FileDraftStore {
    fn save_draft(&self, draft: InputDraft) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create draft dir {}", parent.display()))?;
        }
        let data = serde_json::to_vec_pretty(&draft)?;
        std::fs::write(&self.path, data)
            .with_context(|| format!("write draft file {}", self.path.display()))?;
        Ok(())
    }

    fn load_draft(&self) -> Result<Option<InputDraft>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let bytes = std::fs::read(&self.path)
            .with_context(|| format!("read draft file {}", self.path.display()))?;
        let draft: InputDraft = serde_json::from_slice(&bytes)?;
        Ok(Some(draft))
    }

    fn clear_draft(&self) -> Result<()> {
        if self.path.exists() {
            std::fs::remove_file(&self.path)
                .with_context(|| format!("remove draft file {}", self.path.display()))?;
        }
        Ok(())
    }
}

/// Abstract OS-backed encrypted secret storage (Windows DPAPI / macOS Keychain).
pub trait SecretVault: Send + Sync {
    fn set_secret(&self, key: &str, value: &str) -> Result<()>;
    fn get_secret(&self, key: &str) -> Result<Option<String>>;
    fn delete_secret(&self, key: &str) -> Result<()>;
}

/// Ephemeral in-memory secret vault for tests and non-Windows fallback.
#[derive(Default)]
pub struct InMemorySecretVault {
    inner: RwLock<HashMap<String, String>>,
}

impl SecretVault for InMemorySecretVault {
    fn set_secret(&self, key: &str, value: &str) -> Result<()> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| anyhow::anyhow!("vault lock poisoned"))?;
        guard.insert(key.to_string(), value.to_string());
        Ok(())
    }

    fn get_secret(&self, key: &str) -> Result<Option<String>> {
        let guard = self
            .inner
            .read()
            .map_err(|_| anyhow::anyhow!("vault lock poisoned"))?;
        Ok(guard.get(key).cloned())
    }

    fn delete_secret(&self, key: &str) -> Result<()> {
        let mut guard = self
            .inner
            .write()
            .map_err(|_| anyhow::anyhow!("vault lock poisoned"))?;
        guard.remove(key);
        Ok(())
    }
}

/// Create the default OS-appropriate secret vault rooted under `data_dir/vault`.
pub fn default_secret_vault(data_dir: impl AsRef<Path>) -> Arc<dyn SecretVault> {
    #[cfg(target_os = "windows")]
    {
        Arc::new(DpapiSecretVault::new(data_dir.as_ref().join("vault")))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = data_dir;
        Arc::new(keychain::MacOsKeychainVault::new("dev.swoop.agent"))
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        Arc::new(keychain::UnixFileSecretVault::new(
            data_dir.as_ref().join("vault"),
        ))
    }
}

/// Resolve a secret first from `vault`, then from process environment variables.
pub fn resolve_secret(vault: &dyn SecretVault, key_name: &str) -> Option<String> {
    if let Ok(Some(v)) = vault.get_secret(key_name)
        && !v.trim().is_empty()
    {
        return Some(v);
    }
    std::env::var(key_name)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_persists_across_focus_loss_and_clears_explicitly() {
        let store = InMemoryDraftStore::default();
        assert!(store.load_draft().unwrap().is_none());

        store
            .save_draft(InputDraft::new("帮我整理桌面上的截图", 6))
            .unwrap();
        let restored = store.load_draft().unwrap().expect("draft should exist");
        assert_eq!(restored.text, "帮我整理桌面上的截图");
        assert_eq!(restored.cursor_pos, 6);

        store.clear_draft().unwrap();
        assert!(store.load_draft().unwrap().is_none());
    }
}
