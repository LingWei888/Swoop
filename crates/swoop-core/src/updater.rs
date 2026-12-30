//! Version update checker backed by the official Swoop release manifest
//! (`https://swoop.autos/latest.json`).
//!
//! Performs lightweight HTTPS manifest fetches with strict URL validation,
//! SemVer comparison, platform/edition artifact selection, and localized release notes.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::time::Duration;
use swoop_storage::{DEFAULT_UPDATE_CHECK_URL, OFFICIAL_WEBSITE_URL};

/// Single downloadable release artifact listed inside `latest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseArtifact {
    pub filename: String,
    pub url: String,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
}

/// Remote JSON manifest served at `https://swoop.autos/latest.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub pub_date: String,
    #[serde(default)]
    pub release_page: String,
    #[serde(default)]
    pub changelog_url: String,
    #[serde(default)]
    pub notes: BTreeMap<String, String>,
    #[serde(default)]
    pub min_supported_version: Option<String>,
    #[serde(default)]
    pub mandatory: bool,
    #[serde(default)]
    pub artifacts: BTreeMap<String, ReleaseArtifact>,
}

/// Structured result of checking the current Swoop version against `latest.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub tag: String,
    pub has_update: bool,
    pub mandatory: bool,
    pub pub_date: String,
    pub release_page: String,
    pub changelog_url: String,
    pub release_notes: String,
    pub artifact_key: Option<String>,
    pub download_url: String,
    pub filename: Option<String>,
    pub sha256: Option<String>,
    pub size_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedSemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Option<String>,
}

fn parse_semver(raw: &str) -> Option<ParsedSemVer> {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let without_build = trimmed.split('+').next().unwrap_or(trimmed);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p.to_string())),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some(ParsedSemVer {
        major,
        minor,
        patch,
        pre,
    })
}

/// Compare two version strings (e.g. `"0.1.0"` vs `"v0.2.0"` or `"0.2.0-beta.1"`).
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    match (parse_semver(a), parse_semver(b)) {
        (Some(va), Some(vb)) => {
            let core_ord = (va.major, va.minor, va.patch).cmp(&(vb.major, vb.minor, vb.patch));
            if core_ord != Ordering::Equal {
                return core_ord;
            }
            match (&va.pre, &vb.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater, // stable > pre-release
                (Some(_), None) => Ordering::Less,    // pre-release < stable
                (Some(pa), Some(pb)) => pa.cmp(pb),
            }
        }
        _ => a
            .trim()
            .trim_start_matches(['v', 'V'])
            .cmp(b.trim().trim_start_matches(['v', 'V'])),
    }
}

/// Validate that a URL is safe to fetch (`https://` or local loopback for testing).
pub fn validate_update_url(url: &str) -> Result<String> {
    let trimmed = url.trim();
    let effective = if trimmed.is_empty() {
        DEFAULT_UPDATE_CHECK_URL
    } else {
        trimmed
    };
    let lower = effective.to_ascii_lowercase();
    let allowed = lower.starts_with("https://")
        || lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost");
    if !allowed {
        bail!("update manifest URL must use https:// (got '{effective}')");
    }
    Ok(effective.to_string())
}

/// Pick localized release notes matching `lang_code` (e.g. `"zh-CN"`, `"en-US"`, `"zh-TW"`, `"ja-JP"`).
pub fn select_localized_notes(notes: &BTreeMap<String, String>, lang_code: &str) -> String {
    if let Some(exact) = notes.get(lang_code)
        && !exact.trim().is_empty()
    {
        return exact.trim().to_string();
    }
    let lower_target = lang_code.to_ascii_lowercase();
    for (k, v) in notes {
        if k.eq_ignore_ascii_case(lang_code) && !v.trim().is_empty() {
            return v.trim().to_string();
        }
    }
    let prefix = lower_target.split(['-', '_']).next().unwrap_or("");
    if !prefix.is_empty() {
        for (k, v) in notes {
            let kp = k.to_ascii_lowercase();
            if (kp == prefix || kp.starts_with(&format!("{prefix}-"))) && !v.trim().is_empty() {
                return v.trim().to_string();
            }
        }
    }
    for fallback in ["zh-CN", "en-US", "en", "zh"] {
        if let Some(v) = notes.get(fallback)
            && !v.trim().is_empty()
        {
            return v.trim().to_string();
        }
    }
    notes
        .values()
        .find(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
        .unwrap_or_default()
}

/// Select the best matching downloadable artifact for the current platform and build edition.
pub fn select_artifact(
    manifest: &UpdateManifest,
    prefer_live_webrtc: bool,
) -> Option<(&str, &ReleaseArtifact)> {
    let candidates: &[&str] = if cfg!(target_os = "windows") {
        if prefer_live_webrtc {
            &["windows-x64-live-webrtc", "windows-x64-portable"]
        } else {
            &["windows-x64-portable", "windows-x64-live-webrtc"]
        }
    } else if cfg!(target_os = "macos") {
        &["macos-arm64", "macos-universal", "macos-x64"]
    } else {
        &["linux-x64", "linux-arm64"]
    };

    for key in candidates {
        if let Some((k, artifact)) = manifest.artifacts.get_key_value(*key) {
            return Some((k.as_str(), artifact));
        }
    }
    manifest
        .artifacts
        .iter()
        .next()
        .map(|(k, v)| (k.as_str(), v))
}

/// Evaluate a parsed [`UpdateManifest`] against `current_version`.
pub fn evaluate_manifest(
    manifest: &UpdateManifest,
    current_version: &str,
    lang_code: &str,
    prefer_live_webrtc: bool,
) -> UpdateCheckResult {
    let latest_clean = manifest.version.trim().trim_start_matches(['v', 'V']);
    let current_clean = current_version.trim().trim_start_matches(['v', 'V']);
    let has_update = compare_versions(latest_clean, current_clean) == Ordering::Greater;
    let mandatory = manifest.mandatory
        || manifest
            .min_supported_version
            .as_deref()
            .is_some_and(|min_v| compare_versions(current_clean, min_v) == Ordering::Less);

    let release_page = if manifest.release_page.trim().is_empty() {
        format!("{OFFICIAL_WEBSITE_URL}/#download")
    } else {
        manifest.release_page.trim().to_string()
    };
    let changelog_url = if manifest.changelog_url.trim().is_empty() {
        format!("{OFFICIAL_WEBSITE_URL}/#changelog")
    } else {
        manifest.changelog_url.trim().to_string()
    };
    let tag = if manifest.tag.trim().is_empty() {
        format!("v{latest_clean}")
    } else {
        manifest.tag.trim().to_string()
    };

    let selected = select_artifact(manifest, prefer_live_webrtc);
    let (artifact_key, download_url, filename, sha256, size_bytes) = match selected {
        Some((k, a)) => (
            Some(k.to_string()),
            if a.url.trim().is_empty() {
                release_page.clone()
            } else {
                a.url.trim().to_string()
            },
            Some(a.filename.clone()),
            if a.sha256.trim().is_empty() {
                None
            } else {
                Some(a.sha256.clone())
            },
            if a.size_bytes > 0 {
                Some(a.size_bytes)
            } else {
                None
            },
        ),
        None => (None, release_page.clone(), None, None, None),
    };

    UpdateCheckResult {
        current_version: current_clean.to_string(),
        latest_version: latest_clean.to_string(),
        tag,
        has_update,
        mandatory,
        pub_date: manifest.pub_date.clone(),
        release_page,
        changelog_url,
        release_notes: select_localized_notes(&manifest.notes, lang_code),
        artifact_key,
        download_url,
        filename,
        sha256,
        size_bytes,
    }
}

/// Fetch the remote Swoop update manifest (`https://swoop.autos/latest.json`) and compare versions.
pub async fn check_for_updates(
    endpoint_url: &str,
    current_version: &str,
    lang_code: &str,
    prefer_live_webrtc: bool,
) -> Result<UpdateCheckResult> {
    let url = validate_update_url(endpoint_url)?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(format!("Swoop/{current_version}"))
        .build()
        .context("build HTTP client for update check")?;

    let resp = client
        .get(&url)
        .header(reqwest::header::ACCEPT, "application/json")
        .header(reqwest::header::CACHE_CONTROL, "no-cache")
        .send()
        .await
        .with_context(|| format!("request update manifest from {url}"))?;

    if !resp.status().is_success() {
        bail!("update server returned HTTP {}", resp.status());
    }

    let body = resp
        .text()
        .await
        .with_context(|| format!("read update manifest body from {url}"))?;
    let manifest: UpdateManifest = serde_json::from_str(body.trim_start_matches('\u{feff}'))
        .with_context(|| format!("parse update manifest JSON from {url}"))?;

    Ok(evaluate_manifest(
        &manifest,
        current_version,
        lang_code,
        prefer_live_webrtc,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_versions_and_prereleases_accurately() {
        assert_eq!(compare_versions("0.1.0", "0.1.0"), Ordering::Equal);
        assert_eq!(compare_versions("v0.1.1", "0.1.0"), Ordering::Greater);
        assert_eq!(compare_versions("0.2.0", "0.1.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0", "0.99.99"), Ordering::Greater);
        assert_eq!(compare_versions("0.2.0", "0.2.0-beta.1"), Ordering::Greater);
        assert_eq!(compare_versions("0.2.0-beta.1", "0.2.0"), Ordering::Less);
        assert_eq!(compare_versions("0.1.0", "0.1.1"), Ordering::Less);
    }

    #[test]
    fn validates_https_and_rejects_insecure_remote_urls() {
        assert_eq!(
            validate_update_url("").unwrap(),
            "https://swoop.autos/latest.json"
        );
        assert!(validate_update_url("https://swoop.autos/latest.json").is_ok());
        assert!(validate_update_url("http://127.0.0.1:8080/latest.json").is_ok());
        assert!(validate_update_url("http://evil.example/latest.json").is_err());
    }

    #[test]
    fn evaluates_manifest_with_localized_notes_and_edition_selection() {
        let json = r#"{
            "version": "0.2.0",
            "tag": "v0.2.0",
            "pub_date": "2026-12-31T00:00:00Z",
            "release_page": "https://swoop.autos/#download",
            "changelog_url": "https://swoop.autos/#changelog",
            "notes": {
                "zh-CN": "新增自动更新检测与多语言官网对接",
                "en-US": "Added automatic update checking and multilingual website integration"
            },
            "artifacts": {
                "windows-x64-portable": {
                    "filename": "Swoop-v0.2.0-Windows-x64-Portable.zip",
                    "url": "https://swoop.autos/releases/download/v0.2.0/Swoop-v0.2.0-Windows-x64-Portable.zip",
                    "sha256": "abc123",
                    "size_bytes": 10000000
                },
                "windows-x64-live-webrtc": {
                    "filename": "Swoop-v0.2.0-Windows-x64-Live-WebRTC-Portable.zip",
                    "url": "https://swoop.autos/releases/download/v0.2.0/Swoop-v0.2.0-Windows-x64-Live-WebRTC-Portable.zip",
                    "sha256": "def456",
                    "size_bytes": 14000000
                }
            }
        }"#;
        let manifest: UpdateManifest = serde_json::from_str(json).unwrap();
        let res = evaluate_manifest(&manifest, "0.1.0", "zh-CN", true);
        assert!(res.has_update);
        assert_eq!(res.latest_version, "0.2.0");
        assert_eq!(res.release_notes, "新增自动更新检测与多语言官网对接");
        assert_eq!(
            res.filename.as_deref(),
            Some("Swoop-v0.2.0-Windows-x64-Live-WebRTC-Portable.zip")
        );

        let same = evaluate_manifest(&manifest, "0.2.0", "en-US", false);
        assert!(!same.has_update);
        assert!(same.release_notes.contains("automatic update checking"));
    }
}
