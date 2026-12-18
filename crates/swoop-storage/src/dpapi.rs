//! Windows DPAPI encrypted secret vault (binds secrets to current Windows user + machine).

#![cfg(target_os = "windows")]
#![allow(unsafe_code)]

use crate::SecretVault;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::PCWSTR;

/// Encrypt bytes with Windows DPAPI so only the current Windows account on this machine can decrypt them.
pub fn dpapi_seal(plaintext: &[u8]) -> Result<Vec<u8>> {
    dpapi_transform(plaintext, |input, output| {
        // SAFETY: Valid pointers to CRYPT_INTEGER_BLOB structs for duration of Win32 call.
        unsafe {
            CryptProtectData(
                input,
                PCWSTR::null(),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                output,
            )
        }
    })
    .context("DPAPI encrypt failed")
}

/// Decrypt bytes previously sealed with [`dpapi_seal`].
pub fn dpapi_unseal(ciphertext: &[u8]) -> Result<Vec<u8>> {
    dpapi_transform(ciphertext, |input, output| {
        // SAFETY: Valid pointers to CRYPT_INTEGER_BLOB structs for duration of Win32 call.
        unsafe {
            CryptUnprotectData(
                input,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                output,
            )
        }
    })
    .context("DPAPI decrypt failed")
}

fn dpapi_transform(
    data: &[u8],
    op: impl FnOnce(*const CRYPT_INTEGER_BLOB, *mut CRYPT_INTEGER_BLOB) -> windows::core::Result<()>,
) -> Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).context("secret too large for DPAPI")?,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    op(&input, &mut output)?;
    if output.pbData.is_null() {
        bail!("DPAPI returned null buffer");
    }
    // SAFETY: DPAPI allocated `output.pbData` with `output.cbData` bytes via LocalAlloc; we copy,
    // zero the unmanaged buffer, and free it with LocalFree.
    unsafe {
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        std::ptr::write_bytes(output.pbData, 0, output.cbData as usize);
        let _ = LocalFree(Some(HLOCAL(output.pbData.cast())));
        Ok(bytes)
    }
}

/// File-backed Windows DPAPI vault storing one encrypted `.dat` file per secret key.
pub struct DpapiSecretVault {
    dir: PathBuf,
}

impl DpapiSecretVault {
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
        Ok(self.dir.join(format!("{safe}.dat")))
    }
}

impl SecretVault for DpapiSecretVault {
    fn set_secret(&self, key: &str, value: &str) -> Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create vault dir {}", self.dir.display()))?;
        let sealed = dpapi_seal(value.as_bytes())?;
        let path = self.key_path(key)?;
        std::fs::write(&path, sealed)
            .with_context(|| format!("write sealed secret {}", path.display()))?;
        Ok(())
    }

    fn get_secret(&self, key: &str) -> Result<Option<String>> {
        let path = self.key_path(key)?;
        if !path.exists() {
            return Ok(None);
        }
        let sealed = std::fs::read(&path)
            .with_context(|| format!("read sealed secret {}", path.display()))?;
        let plain = dpapi_unseal(&sealed)?;
        let value = String::from_utf8(plain).context("decrypted secret is not valid UTF-8")?;
        Ok(Some(value))
    }

    fn delete_secret(&self, key: &str) -> Result<()> {
        let path = self.key_path(key)?;
        if path.exists() {
            std::fs::remove_file(&path)
                .with_context(|| format!("delete sealed secret {}", path.display()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrips_and_hides_plaintext() {
        let secret = "sk-test-swoop-secret-value-12345";
        let sealed = dpapi_seal(secret.as_bytes()).unwrap();
        assert!(!sealed.windows(8).any(|w| w == b"sk-test-"));
        let unsealed = dpapi_unseal(&sealed).unwrap();
        assert_eq!(unsealed, secret.as_bytes());
    }
}
