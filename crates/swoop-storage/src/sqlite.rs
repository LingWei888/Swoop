//! SQLite (WAL mode) local persistence for drafts, command history, sessions, and preferences.

use crate::{DraftStore, InputDraft};
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;
use uuid::Uuid;

/// Summary record of a completed or interrupted agent task session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: Uuid,
    pub instruction: String,
    pub final_state: String,
    pub summary: String,
    pub steps_taken: u32,
    pub total_cost_usd: f64,
    pub dry_run: bool,
    pub created_at: DateTime<Utc>,
}

/// Thread-safe SQLite store backed by WAL mode for crash-safe desktop state.
pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    /// Open (or create) a SQLite database at `path` and initialize schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create sqlite dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("open sqlite database {}", path.display()))?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    /// Open an ephemeral in-memory SQLite database (ideal for tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("open in-memory sqlite")?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;

            CREATE TABLE IF NOT EXISTS input_drafts (
                slot TEXT PRIMARY KEY,
                text TEXT NOT NULL,
                cursor_pos INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS command_history (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                text TEXT NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS sessions (
                id TEXT PRIMARY KEY,
                instruction TEXT NOT NULL,
                final_state TEXT NOT NULL,
                summary TEXT NOT NULL,
                steps_taken INTEGER NOT NULL,
                total_cost_usd REAL NOT NULL,
                dry_run INTEGER NOT NULL,
                created_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS preferences (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            ",
        )
        .context("initialize sqlite schema")?;
        Ok(())
    }

    /// Record a submitted command for `Up`/`Down` history recall in the input box.
    pub fn push_command_history(&self, text: &str) -> Result<()> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        conn.execute(
            "INSERT INTO command_history (text, created_at) VALUES (?1, ?2)",
            params![trimmed, Utc::now().to_rfc3339()],
        )
        .context("insert command history")?;
        Ok(())
    }

    /// Return up to `limit` most recently submitted commands (newest first).
    pub fn recent_commands(&self, limit: usize) -> Result<Vec<String>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        let mut stmt =
            conn.prepare("SELECT text FROM command_history ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt
            .query_map(params![limit as i64], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Persist a completed or stopped session summary.
    pub fn save_session(&self, record: &SessionRecord) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        conn.execute(
            "INSERT OR REPLACE INTO sessions
             (id, instruction, final_state, summary, steps_taken, total_cost_usd, dry_run, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                record.id.to_string(),
                record.instruction,
                record.final_state,
                record.summary,
                record.steps_taken as i64,
                record.total_cost_usd,
                if record.dry_run { 1i64 } else { 0i64 },
                record.created_at.to_rfc3339(),
            ],
        )
        .context("save session record")?;
        Ok(())
    }

    /// Query recent session summaries (newest first).
    pub fn recent_sessions(&self, limit: usize) -> Result<Vec<SessionRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, instruction, final_state, summary, steps_taken, total_cost_usd, dry_run, created_at
             FROM sessions ORDER BY created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            let id_str: String = row.get(0)?;
            let created_str: String = row.get(7)?;
            Ok((
                id_str,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, f64>(5)?,
                row.get::<_, i64>(6)?,
                created_str,
            ))
        })?;

        let mut out = Vec::new();
        for row in rows {
            let (id_str, instruction, final_state, summary, steps, cost, dry_run, created_str) =
                row?;
            let id = Uuid::parse_str(&id_str).unwrap_or_else(|_| Uuid::new_v4());
            let created_at = DateTime::parse_from_rfc3339(&created_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            out.push(SessionRecord {
                id,
                instruction,
                final_state,
                summary,
                steps_taken: steps.max(0) as u32,
                total_cost_usd: cost,
                dry_run: dry_run != 0,
                created_at,
            });
        }
        Ok(out)
    }

    /// Store an explicit user preference or UI geometry state (e.g., floating ball position).
    pub fn set_preference(&self, key: &str, value: &str) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        conn.execute(
            "INSERT OR REPLACE INTO preferences (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![key, value, Utc::now().to_rfc3339()],
        )
        .context("set preference")?;
        Ok(())
    }

    /// Read a stored preference value.
    pub fn get_preference(&self, key: &str) -> Result<Option<String>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        let val = conn
            .query_row(
                "SELECT value FROM preferences WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("get preference")?;
        Ok(val)
    }
}

impl DraftStore for SqliteStore {
    fn save_draft(&self, draft: InputDraft) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        conn.execute(
            "INSERT OR REPLACE INTO input_drafts (slot, text, cursor_pos, updated_at)
             VALUES ('primary', ?1, ?2, ?3)",
            params![
                draft.text,
                draft.cursor_pos as i64,
                draft.updated_at.to_rfc3339()
            ],
        )
        .context("save sqlite draft")?;
        Ok(())
    }

    fn load_draft(&self) -> Result<Option<InputDraft>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        let row = conn
            .query_row(
                "SELECT text, cursor_pos, updated_at FROM input_drafts WHERE slot = 'primary'",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .context("load sqlite draft")?;

        let Some((text, cursor_pos, updated_str)) = row else {
            return Ok(None);
        };
        let updated_at = DateTime::parse_from_rfc3339(&updated_str)
            .map(|dt| dt.with_timezone(&Utc))
            .unwrap_or_else(|_| Utc::now());
        Ok(Some(InputDraft {
            cursor_pos: (cursor_pos.max(0) as usize).min(text.len()),
            text,
            updated_at,
        }))
    }

    fn clear_draft(&self) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        conn.execute("DELETE FROM input_drafts WHERE slot = 'primary'", [])
            .context("clear sqlite draft")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_persists_drafts_history_sessions_and_preferences() {
        let store = SqliteStore::open_in_memory().unwrap();

        // Draft persistence
        store
            .save_draft(InputDraft::new("整理桌面下载文件夹", 12))
            .unwrap();
        let loaded = store.load_draft().unwrap().expect("draft should load");
        assert_eq!(loaded.text, "整理桌面下载文件夹");
        assert_eq!(loaded.cursor_pos, 12);
        store.clear_draft().unwrap();
        assert!(store.load_draft().unwrap().is_none());

        // History recall
        store.push_command_history("first command").unwrap();
        store.push_command_history("second command").unwrap();
        assert_eq!(
            store.recent_commands(5).unwrap(),
            vec!["second command", "first command"]
        );

        // Session record
        let session = SessionRecord {
            id: Uuid::new_v4(),
            instruction: "Open Notepad".into(),
            final_state: "idle".into(),
            summary: "Done".into(),
            steps_taken: 3,
            total_cost_usd: 0.012,
            dry_run: true,
            created_at: Utc::now(),
        };
        store.save_session(&session).unwrap();
        let sessions = store.recent_sessions(10).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].instruction, "Open Notepad");

        // Preferences (e.g. floating ball coordinates)
        store
            .set_preference("floating_ball_pos", "1820,42")
            .unwrap();
        assert_eq!(
            store
                .get_preference("floating_ball_pos")
                .unwrap()
                .as_deref(),
            Some("1820,42")
        );
    }
}
