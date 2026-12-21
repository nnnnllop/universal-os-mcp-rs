//! Persistent detached jobs launched OUTSIDE the server's Job Object so they survive restarts.
//! Tracks `(pid, creation_time)` via `GetProcessTimes` in SQLite to prevent PID-recycling bugs.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::process::{Command, Stdio};

use anyhow::{Context, bail};
use chrono::Utc;
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolContext, ToolRegistry, destructive_ann, json_ok, read_only_ann};
use mcp_core::state::DetachedJobRecord;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::ring_buffer::decode_console_bytes;
use crate::win_helpers::{
    ProcessLiveness, get_process_creation_time, is_same_process_alive, kill_process_tree,
};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DetachedStartParams {
    pub command: String,
    pub cwd: Option<String>,
    /// `cmd` (default) or `powershell`.
    pub shell: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DetachedListParams {}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DetachedIdParams {
    pub id: String,
    /// Optional max bytes to read from stdout/stderr log tails (default 8192).
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DetachedForgetParams {
    pub id: String,
}

fn read_log_tail(path: Option<&str>, max_bytes: usize) -> (String, &'static str) {
    let Some(p) = path else {
        return (String::new(), "utf-8");
    };
    let Ok(mut f) = File::open(p) else {
        return (String::new(), "utf-8");
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let win = len.min(max_bytes as u64);
    let _ = f.seek(SeekFrom::Start(len - win));
    let mut buf = Vec::with_capacity(win as usize);
    let _ = f.read_to_end(&mut buf);
    decode_console_bytes(&buf)
}

fn live_status_str(rec: &DetachedJobRecord) -> (&'static str, bool) {
    match is_same_process_alive(rec.pid, rec.creation_time) {
        ProcessLiveness::Alive { .. } => ("running", false),
        ProcessLiveness::PidRecycled { .. } => ("exited_pid_recycled", false),
        ProcessLiveness::Exited => ("exited", false),
        ProcessLiveness::AccessDenied => ("unknown_access_denied", true),
    }
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::SystemJobs,
        "detached_job_start",
        "Start a persistent detached process OUTSIDE the server Job Object so it survives restarts. Stores (pid, creation_time) in SQLite.",
        destructive_ann(),
        |ctx: ToolContext, p: DetachedStartParams| {
            fs::create_dir_all(&ctx.paths.jobs_dir)?;
            let id = format!("det_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let stdout_path = ctx.paths.jobs_dir.join(format!("{id}.stdout.log"));
            let stderr_path = ctx.paths.jobs_dir.join(format!("{id}.stderr.log"));
            let stdout_file = File::create(&stdout_path)?;
            let stderr_file = File::create(&stderr_path)?;

            let shell = p.shell.as_deref().unwrap_or("cmd").to_lowercase();
            let mut cmd = match shell.as_str() {
                "powershell" | "pwsh" | "ps" => {
                    let mut c = Command::new("powershell.exe");
                    c.args(["-NoProfile", "-NonInteractive", "-Command", &p.command]);
                    c
                }
                _ => {
                    let mut c = Command::new("cmd.exe");
                    c.args(["/D", "/C", &p.command]);
                    c
                }
            };
            if let Some(ref cwd) = p.cwd {
                cmd.current_dir(cwd);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::from(stdout_file))
                .stderr(Stdio::from(stderr_file));

            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                // CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_NO_WINDOW
                // Explicitly NOT assigned to JobObjectGuard so it survives server restarts.
                const DETACHED_FLAGS: u32 = 0x0000_0200 | 0x0000_0008 | 0x0800_0000;
                cmd.creation_flags(DETACHED_FLAGS);
            }

            let child = cmd.spawn().context("failed to spawn detached job")?;
            let pid = child.id();
            let creation_time = get_process_creation_time(pid).ok();

            let rec = DetachedJobRecord {
                id: id.clone(),
                pid,
                creation_time,
                command: p.command,
                cwd: p.cwd,
                stdout_path: Some(stdout_path.display().to_string()),
                stderr_path: Some(stderr_path.display().to_string()),
                started_at: Utc::now().to_rfc3339(),
                status: "running".to_string(),
                exit_code: None,
            };
            ctx.db.upsert_detached_job(&rec)?;

            json_ok(&json!({
                "id": rec.id,
                "pid": rec.pid,
                "creation_time": rec.creation_time,
                "stdout_path": rec.stdout_path,
                "stderr_path": rec.stderr_path,
                "started_at": rec.started_at,
                "status": "running",
            }))
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "detached_job_list",
        "List persistent detached jobs from SQLite with live PID-recycling-safe status checks.",
        read_only_ann(),
        |ctx: ToolContext, _p: DetachedListParams| {
            let rows = ctx.db.list_detached_jobs()?;
            let items: Vec<_> = rows
                .into_iter()
                .map(|r| {
                    let (status, access_denied) = live_status_str(&r);
                    json!({
                        "id": r.id,
                        "pid": r.pid,
                        "creation_time": r.creation_time,
                        "status": status,
                        "access_denied": access_denied,
                        "command": r.command.chars().take(120).collect::<String>(),
                        "started_at": r.started_at,
                    })
                })
                .collect();
            json_ok(&json!({ "count": items.len(), "jobs": items }))
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "detached_job_inspect",
        "Inspect a detached job's live status (verified against creation_time) and read log tails.",
        read_only_ann(),
        |ctx: ToolContext, p: DetachedIdParams| {
            let rows = ctx.db.list_detached_jobs()?;
            let rec = rows
                .into_iter()
                .find(|r| r.id == p.id)
                .with_context(|| format!("Unknown detached job id: {}", p.id))?;
            let (status, access_denied) = live_status_str(&rec);
            let max_b = p.max_bytes.unwrap_or(8_192).clamp(256, 262_144);
            let (stdout, out_enc) = read_log_tail(rec.stdout_path.as_deref(), max_b);
            let (stderr, err_enc) = read_log_tail(rec.stderr_path.as_deref(), max_b);
            json_ok(&json!({
                "id": rec.id,
                "pid": rec.pid,
                "creation_time": rec.creation_time,
                "status": status,
                "access_denied": access_denied,
                "requires_admin": access_denied,
                "command": rec.command,
                "started_at": rec.started_at,
                "stdout": stdout,
                "stdout_encoding": out_enc,
                "stderr": stderr,
                "stderr_encoding": err_enc,
            }))
        },
    );

    registry.register_async(
        ToolGroup::SystemJobs,
        "detached_job_terminate",
        "Terminate a detached job ONLY if (pid, creation_time) matches (prevents killing a recycled PID).",
        destructive_ann(),
        |ctx: ToolContext, p: DetachedIdParams| async move {
            let rows = ctx.db.list_detached_jobs()?;
            let mut rec = rows
                .into_iter()
                .find(|r| r.id == p.id)
                .with_context(|| format!("Unknown detached job id: {}", p.id))?;

            match is_same_process_alive(rec.pid, rec.creation_time) {
                ProcessLiveness::Exited => {
                    rec.status = "exited".to_string();
                    let _ = ctx.db.upsert_detached_job(&rec);
                    return json_ok(&json!({
                        "id": rec.id,
                        "pid": rec.pid,
                        "terminated": false,
                        "reason": "already exited",
                    }));
                }
                ProcessLiveness::PidRecycled { actual_creation_time } => {
                    rec.status = "exited_pid_recycled".to_string();
                    let _ = ctx.db.upsert_detached_job(&rec);
                    bail!(
                        "Refusing to terminate PID {}: OS recycled PID (expected creation_time={:?}, actual={actual_creation_time}).",
                        rec.pid,
                        rec.creation_time
                    );
                }
                ProcessLiveness::AccessDenied => {
                    bail!(
                        "ERROR_ACCESS_DENIED (requires Administrator privileges): cannot verify creation_time for PID {}.",
                        rec.pid
                    );
                }
                ProcessLiveness::Alive { .. } => {}
            }

            let detail = kill_process_tree(rec.pid, true).await?;
            rec.status = "terminated".to_string();
            let _ = ctx.db.upsert_detached_job(&rec);
            json_ok(&json!({
                "id": rec.id,
                "pid": rec.pid,
                "terminated": true,
                "detail": detail,
            }))
        },
    );

    registry.register_sync(
        ToolGroup::SystemJobs,
        "detached_job_forget",
        "Remove a detached job record from SQLite (does not kill the process).",
        destructive_ann(),
        |ctx: ToolContext, p: DetachedForgetParams| {
            let removed = ctx.db.delete_detached_job(&p.id)?;
            json_ok(&json!({ "id": p.id, "removed": removed }))
        },
    );
}
