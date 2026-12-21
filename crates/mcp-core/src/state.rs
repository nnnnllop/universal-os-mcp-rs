//! Bundled SQLite state store for tool audit logs and persistent detached jobs.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::Utc;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

const MAX_AUDIT_ROWS: i64 = 2_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: i64,
    pub ts: String,
    pub tool_name: String,
    pub group_name: String,
    pub duration_ms: i64,
    pub ok: bool,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachedJobRecord {
    pub id: String,
    pub pid: u32,
    pub creation_time: Option<i64>,
    pub command: String,
    pub cwd: Option<String>,
    pub stdout_path: Option<String>,
    pub stderr_path: Option<String>,
    pub started_at: String,
    pub status: String,
    pub exit_code: Option<i32>,
}

/// Thread-safe handle around the bundled SQLite database (`state.sqlite3`).
#[derive(Clone)]
pub struct StateDb {
    conn: Arc<Mutex<Connection>>,
}

impl StateDb {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create db dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open SQLite db {}", path.display()))?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory SQLite db")?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS tool_audit_log (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 ts TEXT NOT NULL,
                 tool_name TEXT NOT NULL,
                 group_name TEXT NOT NULL,
                 duration_ms INTEGER NOT NULL,
                 ok INTEGER NOT NULL,
                 summary TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_audit_ts ON tool_audit_log(id DESC);
             CREATE TABLE IF NOT EXISTS detached_jobs (
                 id TEXT PRIMARY KEY,
                 pid INTEGER NOT NULL,
                 creation_time INTEGER,
                 command TEXT NOT NULL,
                 cwd TEXT,
                 stdout_path TEXT,
                 stderr_path TEXT,
                 started_at TEXT NOT NULL,
                 status TEXT NOT NULL,
                 exit_code INTEGER
             );",
        )
        .context("failed to initialize SQLite schema")?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Record a concise tool invocation entry and prune oldest rows beyond `MAX_AUDIT_ROWS`.
    pub fn record_audit(
        &self,
        tool_name: &str,
        group_name: &str,
        duration_ms: u64,
        ok: bool,
        summary: &str,
    ) -> Result<()> {
        let truncated: String = summary.chars().take(240).collect();
        let ts = Utc::now().to_rfc3339();
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        conn.execute(
            "INSERT INTO tool_audit_log (ts, tool_name, group_name, duration_ms, ok, summary)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                ts,
                tool_name,
                group_name,
                duration_ms as i64,
                i32::from(ok),
                truncated
            ],
        )?;
        conn.execute(
            "DELETE FROM tool_audit_log
             WHERE id <= (SELECT id FROM tool_audit_log ORDER BY id DESC LIMIT 1 OFFSET ?1)",
            params![MAX_AUDIT_ROWS],
        )?;
        Ok(())
    }

    pub fn recent_audit(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, ts, tool_name, group_name, duration_ms, ok, summary
             FROM tool_audit_log
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                Ok(AuditEntry {
                    id: row.get(0)?,
                    ts: row.get(1)?,
                    tool_name: row.get(2)?,
                    group_name: row.get(3)?,
                    duration_ms: row.get(4)?,
                    ok: row.get::<_, i32>(5)? != 0,
                    summary: row.get(6)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn audit_count(&self) -> Result<i64> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM tool_audit_log", [], |r| r.get(0))?;
        Ok(count)
    }

    pub fn upsert_detached_job(&self, job: &DetachedJobRecord) -> Result<()> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        conn.execute(
            "INSERT INTO detached_jobs
                (id, pid, creation_time, command, cwd, stdout_path, stderr_path, started_at, status, exit_code)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                exit_code = excluded.exit_code",
            params![
                job.id,
                job.pid,
                job.creation_time,
                job.command,
                job.cwd,
                job.stdout_path,
                job.stderr_path,
                job.started_at,
                job.status,
                job.exit_code,
            ],
        )?;
        Ok(())
    }

    pub fn list_detached_jobs(&self) -> Result<Vec<DetachedJobRecord>> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let mut stmt = conn.prepare(
            "SELECT id, pid, creation_time, command, cwd, stdout_path, stderr_path, started_at, status, exit_code
             FROM detached_jobs ORDER BY started_at DESC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(DetachedJobRecord {
                    id: row.get(0)?,
                    pid: row.get(1)?,
                    creation_time: row.get(2)?,
                    command: row.get(3)?,
                    cwd: row.get(4)?,
                    stdout_path: row.get(5)?,
                    stderr_path: row.get(6)?,
                    started_at: row.get(7)?,
                    status: row.get(8)?,
                    exit_code: row.get(9)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn delete_detached_job(&self, id: &str) -> Result<bool> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("SQLite mutex poisoned"))?;
        let affected = conn.execute("DELETE FROM detached_jobs WHERE id = ?1", params![id])?;
        Ok(affected > 0)
    }
}
