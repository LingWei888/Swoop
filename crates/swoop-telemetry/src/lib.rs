//! Structured logging (console & headless desktop file), daily JSONL audit trails,
//! crash reporting, and secret redaction for Swoop.

pub mod audit_log;

pub use audit_log::{
    JsonlAuditWriter, install_crash_hook, read_recent_audit_events, read_session_audit_events,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;

/// Structured audit event persisted for compliance and debugging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub id: Uuid,
    pub timestamp: DateTime<Utc>,
    pub session_id: Uuid,
    pub category: AuditCategory,
    pub summary: String,
    pub target_app: Option<String>,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditCategory {
    SessionStarted,
    SessionEnded,
    ActionExecuted,
    UiEffectObserved,
    ActionEffectUnknown,
    PolicyBlocked,
    ConfirmationRequested,
    ConfirmationDecision,
    UserTakeover,
    Error,
}

impl AuditEvent {
    pub fn new(session_id: Uuid, category: AuditCategory, summary: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4(),
            timestamp: Utc::now(),
            session_id,
            category,
            summary: redact_secrets(&summary.into()),
            target_app: None,
            cost_usd: None,
        }
    }
}

/// Initialize global tracing subscriber writing to stderr/console (for CLI).
pub fn init_tracing(default_filter: &str) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .try_init();
}

/// Thread-safe appending file writer (optionally tee'd to stderr when `--console` is passed).
#[derive(Clone)]
struct DesktopLogWriter {
    path: PathBuf,
    lock: Arc<Mutex<()>>,
    tee_stderr: bool,
}

impl Write for DesktopLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = String::from_utf8_lossy(buf);
        let safe = redact_secrets(&text);
        if self.tee_stderr {
            let _ = io::stderr().write_all(safe.as_bytes());
        }
        let _guard = self.lock.lock().ok();
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(safe.as_bytes());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.tee_stderr {
            let _ = io::stderr().flush();
        }
        Ok(())
    }
}

/// Initialize tracing for the GUI desktop app (writes redacted logs to `log_path` even when
/// running under `windows_subsystem = "windows"` without an attached console).
pub fn init_desktop_tracing(log_path: impl AsRef<Path>, default_filter: &str, tee_console: bool) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let writer = DesktopLogWriter {
        path: log_path.as_ref().to_path_buf(),
        lock: Arc::new(Mutex::new(())),
        tee_stderr: tee_console,
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_target(true)
        .with_writer(move || writer.clone())
        .try_init();
}

/// Redact common API key patterns before writing logs or audit entries.
pub fn redact_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for token in input.split_inclusive(char::is_whitespace) {
        let trimmed = token.trim_end();
        let trailing = &token[trimmed.len()..];
        if looks_like_secret(trimmed) {
            out.push_str("[REDACTED]");
            out.push_str(trailing);
        } else {
            out.push_str(token);
        }
    }
    out
}

fn looks_like_secret(token: &str) -> bool {
    let cleaned = token.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | '(' | ')'));
    (cleaned.starts_with("sk-") && cleaned.len() >= 20)
        || (cleaned.starts_with("ghp_") && cleaned.len() >= 20)
        || (cleaned.starts_with("AIza") && cleaned.len() >= 25)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_api_keys_in_audit_summary() {
        let text = "Failed auth with key sk-1234567890abcdefghijklmnop on endpoint";
        let redacted = redact_secrets(text);
        assert!(!redacted.contains("sk-1234567890"));
        assert!(redacted.contains("[REDACTED]"));
    }
}
