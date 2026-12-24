//! Structured daily-rotated JSONL audit trail writer and redacted crash panic hook.

use crate::{AuditEvent, redact_secrets};
use chrono::Utc;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Appends redacted [`AuditEvent`] records to daily JSONL files (`audit-YYYY-MM-DD.jsonl`).
pub struct JsonlAuditWriter {
    log_dir: PathBuf,
    lock: Mutex<()>,
}

impl JsonlAuditWriter {
    pub fn new(log_dir: impl AsRef<Path>) -> Self {
        Self {
            log_dir: log_dir.as_ref().to_path_buf(),
            lock: Mutex::new(()),
        }
    }

    pub fn write_event(&self, event: &AuditEvent) -> std::io::Result<()> {
        let _guard = self.lock.lock().ok();
        fs::create_dir_all(&self.log_dir)?;
        let filename = format!("audit-{}.jsonl", Utc::now().format("%Y-%m-%d"));
        let path = self.log_dir.join(filename);
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        let mut sanitized = event.clone();
        sanitized.summary = redact_secrets(&sanitized.summary);
        if let Ok(line) = serde_json::to_string(&sanitized) {
            writeln!(file, "{line}")?;
        }
        Ok(())
    }

    pub fn write_batch(&self, events: &[AuditEvent]) -> std::io::Result<()> {
        for ev in events {
            self.write_event(ev)?;
        }
        Ok(())
    }
}

/// Read up to `limit` most recent [`AuditEvent`] records across JSONL audit logs in `log_dir`.
pub fn read_recent_audit_events(log_dir: impl AsRef<Path>, limit: usize) -> Vec<AuditEvent> {
    let dir = log_dir.as_ref();
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("audit-") && n.ends_with(".jsonl"))
        })
        .collect();
    files.sort();
    files.reverse();

    let mut out = Vec::new();
    for path in files {
        if out.len() >= limit {
            break;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        for line in raw.lines().rev() {
            if out.len() >= limit {
                break;
            }
            if let Ok(ev) = serde_json::from_str::<AuditEvent>(line) {
                out.push(ev);
            }
        }
    }
    out
}

/// Read up to `limit` chronological [`AuditEvent`] records belonging to `session_id` across JSONL audit logs.
pub fn read_session_audit_events(
    log_dir: impl AsRef<Path>,
    session_id: &str,
    limit: usize,
) -> Vec<AuditEvent> {
    let Ok(target_uuid) = uuid::Uuid::parse_str(session_id.trim()) else {
        return Vec::new();
    };
    let dir = log_dir.as_ref();
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("audit-") && n.ends_with(".jsonl"))
        })
        .collect();
    files.sort();

    let mut out = Vec::new();
    for path in files {
        if out.len() >= limit {
            break;
        }
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        for line in raw.lines() {
            if out.len() >= limit {
                break;
            }
            if let Ok(ev) = serde_json::from_str::<AuditEvent>(line)
                && ev.session_id == target_uuid
            {
                out.push(ev);
            }
        }
    }
    out
}

/// Install a process-wide panic hook writing redacted JSONL crash entries to `crashes.jsonl`.
pub fn install_crash_hook(log_dir: impl AsRef<Path>) {
    let crash_dir = log_dir.as_ref().to_path_buf();
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".into());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("panic");
        let entry = serde_json::json!({
            "timestamp": Utc::now().to_rfc3339(),
            "version": env!("CARGO_PKG_VERSION"),
            "location": location,
            "message": redact_secrets(msg),
        });
        let _ = fs::create_dir_all(&crash_dir);
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(crash_dir.join("crashes.jsonl"))
        {
            let _ = writeln!(f, "{entry}");
        }
        prev(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AuditCategory;
    use uuid::Uuid;

    #[test]
    fn writes_and_reads_redacted_jsonl_audit_events() {
        let tmp = std::env::temp_dir().join(format!("swoop-audit-test-{}", Uuid::new_v4()));
        let writer = JsonlAuditWriter::new(&tmp);
        let ev = AuditEvent::new(
            Uuid::new_v4(),
            AuditCategory::ActionExecuted,
            "Used sk-1234567890abcdefghijklmnop on endpoint",
        );
        writer.write_event(&ev).unwrap();

        let loaded = read_recent_audit_events(&tmp, 10);
        assert_eq!(loaded.len(), 1);
        assert!(!loaded[0].summary.contains("sk-1234567890"));
        assert!(loaded[0].summary.contains("[REDACTED]"));

        let by_session = read_session_audit_events(&tmp, &ev.session_id.to_string(), 10);
        assert_eq!(by_session.len(), 1);
        assert_eq!(by_session[0].session_id, ev.session_id);

        let _ = fs::remove_dir_all(&tmp);
    }
}
