//! Cross-platform OS credential vault adapters for macOS Keychain and Linux protected storage.

#![cfg(not(target_os = "windows"))]

use crate::SecretVault;
#[cfg(target_os = "macos")]
use anyhow::Context;
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

/// macOS Keychain-backed [`SecretVault`] using the native `security` CLI.
#[cfg(target_os = "macos")]
pub struct MacOsKeychainVault {
    service: String,
}

#[cfg(target_os = "macos")]
impl MacOsKeychainVault {
    pub fn new(service: impl Into<String>) -> Self {
        Self {
            service: service.into(),
        }
    }
}

#[cfg(target_os = "macos")]
impl SecretVault for MacOsKeychainVault {
    fn set_secret(&self, key: &str, value: &str) -> Result<()> {
        let status = std::process::Command::new("security")
            .args([
                "add-generic-password",
                "-U",
                "-a",
                key,
                "-s",
                &self.service,
                "-w",
                value,
            ])
            .status()
            .context("invoke macOS security add-generic-password")?;
        if !status.success() {
            bail!("failed to store secret '{key}' in macOS Keychain");
        }
        Ok(())
    }

    fn get_secret(&self, key: &str) -> Result<Option<String>> {
        let out = std::process::Command::new("security")
            .args([
                "find-generic-password",
                "-a",
                key,
                "-s",
                &self.service,
                "-w",
            ])
            .output()
            .context("invoke macOS security find-generic-password")?;
        if !out.status.success() {
            return Ok(None);
        }
        let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok((!val.is_empty()).then_some(val))
    }

    fn delete_secret(&self, key: &str) -> Result<()> {
        let _ = std::process::Command::new("security")
            .args(["delete-generic-password", "-a", key, "-s", &self.service])
            .status();
        Ok(())
    }
}

/// Owner-only (`0600`) file-backed secret vault used on Linux when system keyring is headless.
pub struct UnixFileSecretVault {
    dir: PathBuf,
}

impl UnixFileSecretVault {
    pub fn new(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
        }
    }

    fn key_path(&self, key: &str) -> Result<PathBuf> {
        let safe: String = key
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if safe.is_empty() {
            bail!("invalid secret key name");
        }
        Ok(self.dir.join(format!("{safe}.secret")))
    }
}

impl SecretVault for UnixFileSecretVault {
    fn set_secret(&self, key: &str, value: &str) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(&self.dir)?;
        let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700));
        let path = self.key_path(key)?;
        std::fs::write(&path, value.as_bytes())?;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        Ok(())
    }

    fn get_secret(&self, key: &str) -> Result<Option<String>> {
        let path = self.key_path(key)?;
        if !path.exists() {
            return Ok(None);
        }
        let val = std::fs::read_to_string(&path)?.trim().to_string();
        Ok((!val.is_empty()).then_some(val))
    }

    fn delete_secret(&self, key: &str) -> Result<()> {
        let path = self.key_path(key)?;
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        Ok(())
    }
}
