//! Managed shell commands & background jobs attached to `JobObjectGuard` (`KILL_ON_JOB_CLOSE`)
//! with bounded 2 MiB ring buffers and CP866/CP1251/UTF-8 auto-decoding.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chrono::Utc;
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolContext, ToolRegistry, destructive_ann, json_ok, read_only_ann};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::job_object::JobObjectGuard;
use crate::ring_buffer::{BoundedRingBuffer, DEFAULT_RING_CAP, decode_console_bytes};
use crate::win_helpers::kill_process_tree;

struct JobInner {
    stdout: BoundedRingBuffer,
    stderr: BoundedRingBuffer,
    status: String, // "running" | "finished" | "terminated"
    exit_code: Option<i32>,
    finished_at: Option<String>,
}

struct JobEntry {
    id: String,
    command: String,
    shell: String,
    cwd: Option<String>,
    pid: u32,
    started_at: String,
    started_instant: Instant,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    inner: Mutex<JobInner>,
    done: Notify,
}

pub struct JobManager {
    job_object: Arc<JobObjectGuard>,
    jobs: Mutex<HashMap<String, Arc<JobEntry>>>,
}

impl JobManager {
    pub fn new(job_object: Arc<JobObjectGuard>) -> Self {
        Self {
            job_object,
            jobs: Mutex::new(HashMap::new()),
        }
    }

    pub fn active_count(&self) -> usize {
        let Ok(map) = self.jobs.lock() else {
            return 0;
        };
        map.values()
            .filter(|j| {
                j.inner
                    .lock()
                    .map(|g| g.status == "running")
                    .unwrap_or(false)
            })
            .count()
    }

    fn get(&self, id: &str) -> Result<Arc<JobEntry>> {
        let map = self
            .jobs
            .lock()
            .map_err(|_| anyhow::anyhow!("jobs mutex poisoned"))?;
        map.get(id)
            .cloned()
            .with_context(|| format!("Unknown job_id: {id}"))
    }

    fn prune_finished(&self) {
        if let Ok(mut map) = self.jobs.lock()
            && map.len() > 200
        {
            let stale: Vec<String> = map
                .iter()
                .filter(|(_, j)| {
                    j.inner
                        .lock()
                        .map(|g| g.status != "running")
                        .unwrap_or(false)
                        && j.started_instant.elapsed() > Duration::from_secs(7200)
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in stale {
                map.remove(&k);
            }
        }
    }
}

fn format_output_tail(inner: &JobInner, stream: &str, max_bytes: usize) -> serde_json::Value {
    match stream {
        "stdout" => {
            let bytes = inner.stdout.read_tail(max_bytes);
            let (text, enc) = decode_console_bytes(&bytes);
            json!({
                "stdout": text,
                "stdout_encoding": enc,
                "stdout_truncated": inner.stdout.truncated(),
                "stdout_total_bytes": inner.stdout.total_written(),
            })
        }
        "stderr" => {
            let bytes = inner.stderr.read_tail(max_bytes);
            let (text, enc) = decode_console_bytes(&bytes);
            json!({
                "stderr": text,
                "stderr_encoding": enc,
                "stderr_truncated": inner.stderr.truncated(),
                "stderr_total_bytes": inner.stderr.total_written(),
            })
        }
        _ => {
            let out_b = inner.stdout.read_tail(max_bytes);
            let err_b = inner.stderr.read_tail(max_bytes / 2 + 1024);
            let (stdout, out_enc) = decode_console_bytes(&out_b);
            let (stderr, err_enc) = decode_console_bytes(&err_b);
            json!({
                "stdout": stdout,
                "stdout_encoding": out_enc,
                "stdout_truncated": inner.stdout.truncated(),
                "stderr": stderr,
                "stderr_encoding": err_enc,
                "stderr_truncated": inner.stderr.truncated(),
            })
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunCommandParams {
    pub command: String,
    /// Optional working directory.
    pub cwd: Option<String>,
    /// `cmd` (default) or `powershell`.
    pub shell: Option<String>,
    /// Seconds to wait synchronously before handing off to background (capped by `client_safe_wait_secs`).
    pub wait_seconds: Option<u64>,
    /// Keep stdin open for `job_input`.
    #[serde(default)]
    pub interactive: bool,
    /// Optional initial stdin text written immediately after launch.
    pub stdin_data: Option<String>,
    /// Show a visible console window instead of `CREATE_NO_WINDOW`.
    #[serde(default)]
    pub show_window: bool,
    /// Max characters/bytes returned in immediate output (default 16384).
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JobIdParams {
    pub job_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JobOutputParams {
    pub job_id: String,
    /// `both` (default), `stdout`, or `stderr`.
    pub stream: Option<String>,
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct JobInputParams {
    pub job_id: String,
    /// Text to write to stdin (include `\n` if needed).
    pub data: Option<String>,
    /// Close stdin after writing (EOF).
    #[serde(default)]
    pub close_stdin: bool,
    /// Interrupt/terminate the job process tree.
    #[serde(default)]
    pub interrupt: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct JobListParams {}

pub fn register(registry: &mut ToolRegistry, mgr: Arc<JobManager>) {
    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::SystemJobs,
        "run_command",
        "Run a shell command inside a Job Object (`KILL_ON_JOB_CLOSE`) with 2 MiB ring buffers, CP866/CP1251/UTF-8 decoding, and client-safe background handoff.",
        destructive_ann(),
        move |ctx: ToolContext, p: RunCommandParams| {
            let mgr = Arc::clone(&m);
            async move {
                mgr.prune_finished();
                let limits = ctx.config_snapshot().limits;
                if mgr.active_count() >= limits.max_running_jobs {
                    bail!("Max running jobs limit reached ({})", limits.max_running_jobs);
                }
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
                #[cfg(windows)]
                if p.show_window {
                    cmd.creation_flags(0x0000_0010); // CREATE_NEW_CONSOLE
                } else {
                    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
                }
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                if p.interactive || p.stdin_data.is_some() {
                    cmd.stdin(Stdio::piped());
                } else {
                    cmd.stdin(Stdio::null());
                }

                let mut child = cmd.spawn().context("failed to spawn command")?;
                let pid = child.id().unwrap_or(0);
                if pid > 0
                    && let Err(err) = mgr.job_object.assign_pid(pid)
                {
                    tracing::warn!("Could not assign PID {pid} to Job Object: {err}");
                }

                let mut stdin_opt = child.stdin.take();
                if let (Some(data), Some(stdin)) = (p.stdin_data.as_deref(), stdin_opt.as_mut()) {
                    let _ = stdin.write_all(data.as_bytes()).await;
                    let _ = stdin.flush().await;
                    if !p.interactive {
                        stdin_opt = None;
                    }
                }

                let id = format!("job_{}", &Uuid::new_v4().simple().to_string()[..12]);
                let entry = Arc::new(JobEntry {
                    id: id.clone(),
                    command: p.command.clone(),
                    shell: shell.clone(),
                    cwd: p.cwd.clone(),
                    pid,
                    started_at: Utc::now().to_rfc3339(),
                    started_instant: Instant::now(),
                    stdin: tokio::sync::Mutex::new(stdin_opt),
                    inner: Mutex::new(JobInner {
                        stdout: BoundedRingBuffer::new(DEFAULT_RING_CAP),
                        stderr: BoundedRingBuffer::new(DEFAULT_RING_CAP),
                        status: "running".to_string(),
                        exit_code: None,
                        finished_at: None,
                    }),
                    done: Notify::new(),
                });
                mgr.jobs
                    .lock()
                    .map_err(|_| anyhow::anyhow!("jobs mutex poisoned"))?
                    .insert(id.clone(), Arc::clone(&entry));

                let out_reader = child.stdout.take();
                let err_reader = child.stderr.take();
                let e_out = Arc::clone(&entry);
                let stdout_task = tokio::spawn(async move {
                    if let Some(mut r) = out_reader {
                        let mut buf = [0u8; 8192];
                        while let Ok(n) = r.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if let Ok(mut g) = e_out.inner.lock() {
                                g.stdout.push(&buf[..n]);
                            }
                        }
                    }
                });
                let e_err = Arc::clone(&entry);
                let stderr_task = tokio::spawn(async move {
                    if let Some(mut r) = err_reader {
                        let mut buf = [0u8; 8192];
                        while let Ok(n) = r.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            if let Ok(mut g) = e_err.inner.lock() {
                                g.stderr.push(&buf[..n]);
                            }
                        }
                    }
                });

                let e_wait = Arc::clone(&entry);
                tokio::spawn(async move {
                    let exit = child.wait().await.ok().and_then(|s| s.code());
                    let _ = stdout_task.await;
                    let _ = stderr_task.await;
                    if let Ok(mut g) = e_wait.inner.lock() {
                        if g.status == "running" {
                            g.status = "finished".to_string();
                        }
                        g.exit_code = exit;
                        g.finished_at = Some(Utc::now().to_rfc3339());
                    }
                    e_wait.done.notify_waiters();
                });

                let wait_cap = limits.client_safe_wait_secs.max(1);
                let wait_secs = p.wait_seconds.unwrap_or(wait_cap).min(wait_cap);
                let finished = tokio::time::timeout(
                    Duration::from_secs(wait_secs),
                    entry.done.notified(),
                )
                .await
                .is_ok();
                let max_bytes = p.max_bytes.unwrap_or(16_384).clamp(256, DEFAULT_RING_CAP);

                let payload = {
                    let g = entry
                        .inner
                        .lock()
                        .map_err(|_| anyhow::anyhow!("job state poisoned"))?;
                    let mut out = format_output_tail(&g, "both", max_bytes);
                    out["job_id"] = json!(id);
                    out["pid"] = json!(pid);
                    out["status"] = json!(g.status);
                    out["exit_code"] = json!(g.exit_code);
                    out["elapsed_ms"] = json!(entry.started_instant.elapsed().as_millis() as u64);
                    out["handoff"] = json!(!finished && g.status == "running");
                    out
                };
                json_ok(&payload)
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "job_status",
        "Get detailed status of a session job (status, PID, exit code, timing, ring-buffer stats).",
        read_only_ann(),
        move |_ctx, p: JobIdParams| {
            let entry = m.get(&p.job_id)?;
            let g = entry
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("job state poisoned"))?;
            json_ok(&json!({
                "job_id": entry.id,
                "command": entry.command,
                "shell": entry.shell,
                "cwd": entry.cwd,
                "pid": entry.pid,
                "status": g.status,
                "exit_code": g.exit_code,
                "started_at": entry.started_at,
                "finished_at": g.finished_at,
                "elapsed_ms": entry.started_instant.elapsed().as_millis() as u64,
                "stdout_total_bytes": g.stdout.total_written(),
                "stdout_truncated": g.stdout.truncated(),
                "stderr_total_bytes": g.stderr.total_written(),
                "stderr_truncated": g.stderr.truncated(),
            }))
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "job_output",
        "Read auto-decoded stdout/stderr tail from a session job's 2 MiB ring buffer.",
        read_only_ann(),
        move |_ctx, p: JobOutputParams| {
            let entry = m.get(&p.job_id)?;
            let g = entry
                .inner
                .lock()
                .map_err(|_| anyhow::anyhow!("job state poisoned"))?;
            let max_bytes = p.max_bytes.unwrap_or(16_384).clamp(256, DEFAULT_RING_CAP);
            let stream = p.stream.as_deref().unwrap_or("both");
            let mut out = format_output_tail(&g, stream, max_bytes);
            out["job_id"] = json!(entry.id);
            out["status"] = json!(g.status);
            out["exit_code"] = json!(g.exit_code);
            json_ok(&out)
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::SystemJobs,
        "job_input",
        "Send stdin data (or interrupt/terminate) to an interactive session job.",
        destructive_ann(),
        move |_ctx, p: JobInputParams| {
            let mgr = Arc::clone(&m);
            async move {
                let entry = mgr.get(&p.job_id)?;
                if p.interrupt {
                    let msg = kill_process_tree(entry.pid, true).await?;
                    if let Ok(mut g) = entry.inner.lock() {
                        g.status = "terminated".to_string();
                        g.finished_at = Some(Utc::now().to_rfc3339());
                    }
                    entry.done.notify_waiters();
                    return json_ok(
                        &json!({ "job_id": entry.id, "interrupted": true, "detail": msg }),
                    );
                }
                let mut stdin_guard = entry.stdin.lock().await;
                let Some(stdin) = stdin_guard.as_mut() else {
                    bail!(
                        "Job {} does not have an open stdin pipe (launch with interactive=true).",
                        entry.id
                    );
                };
                if let Some(ref data) = p.data {
                    stdin.write_all(data.as_bytes()).await?;
                    stdin.flush().await?;
                }
                if p.close_stdin {
                    *stdin_guard = None;
                }
                json_ok(&json!({
                    "job_id": entry.id,
                    "written_bytes": p.data.as_deref().map_or(0, str::len),
                    "stdin_closed": p.close_stdin,
                }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::SystemJobs,
        "job_terminate",
        "Force-terminate a running session job and its child process tree.",
        destructive_ann(),
        move |_ctx, p: JobIdParams| {
            let mgr = Arc::clone(&m);
            async move {
                let entry = mgr.get(&p.job_id)?;
                let msg = kill_process_tree(entry.pid, true).await?;
                if let Ok(mut g) = entry.inner.lock() {
                    g.status = "terminated".to_string();
                    g.finished_at = Some(Utc::now().to_rfc3339());
                }
                entry.done.notify_waiters();
                json_ok(&json!({ "job_id": entry.id, "pid": entry.pid, "result": msg }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "job_list",
        "List jobs launched during the current server session.",
        read_only_ann(),
        move |_ctx, _p: JobListParams| {
            let map = m
                .jobs
                .lock()
                .map_err(|_| anyhow::anyhow!("jobs mutex poisoned"))?;
            let list: Vec<_> = map
                .values()
                .map(|j| {
                    let g = j.inner.lock().ok();
                    json!({
                        "job_id": j.id,
                        "pid": j.pid,
                        "status": g.as_ref().map(|x| x.status.as_str()).unwrap_or("unknown"),
                        "exit_code": g.as_ref().and_then(|x| x.exit_code),
                        "command": j.command.chars().take(120).collect::<String>(),
                        "started_at": j.started_at,
                    })
                })
                .collect();
            json_ok(&json!({ "count": list.len(), "jobs": list }))
        },
    );
}
