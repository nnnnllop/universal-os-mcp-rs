//! Native Windows ConPTY terminal sessions via `portable-pty`, bound to `JobObjectGuard`
//! (`KILL_ON_JOB_CLOSE`) with 2 MiB ring buffers and CP866/CP1251/UTF-8 auto-decoding.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::Utc;
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolRegistry, destructive_ann, json_ok, read_only_ann};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use crate::job_object::JobObjectGuard;
use crate::ring_buffer::{BoundedRingBuffer, DEFAULT_RING_CAP, decode_console_bytes};

struct TermInner {
    output: BoundedRingBuffer,
    cursor: u64,
}

struct TerminalSession {
    id: String,
    shell: String,
    pid: Option<u32>,
    created_at: String,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    inner: Arc<Mutex<TermInner>>,
}

pub struct TerminalManager {
    job_object: Arc<JobObjectGuard>,
    sessions: Mutex<HashMap<String, Arc<TerminalSession>>>,
}

impl TerminalManager {
    pub fn new(job_object: Arc<JobObjectGuard>) -> Self {
        Self {
            job_object,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, id: &str) -> Result<Arc<TerminalSession>> {
        let guard = self
            .sessions
            .lock()
            .map_err(|_| anyhow::anyhow!("terminal lock poisoned"))?;
        guard
            .get(id)
            .cloned()
            .with_context(|| format!("Unknown terminal_id: {id}"))
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TerminalCreateParams {
    /// `cmd` (default) or `powershell`.
    pub shell: Option<String>,
    pub cwd: Option<String>,
    pub cols: Option<u16>,
    pub rows: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TerminalWriteParams {
    pub terminal_id: String,
    /// Text/control input to send to the PTY (e.g. `echo hi\r\n`).
    pub data: Option<String>,
    /// Optional resize width (columns).
    pub resize_cols: Option<u16>,
    /// Optional resize height (rows).
    pub resize_rows: Option<u16>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TerminalReadParams {
    pub terminal_id: String,
    /// If true (default), return only unread output since the last read; if false, return tail.
    #[serde(default = "default_true")]
    pub unread_only: bool,
    pub max_bytes: Option<usize>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct TerminalListParams {}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TerminalCloseParams {
    pub terminal_id: String,
}

pub fn register(registry: &mut ToolRegistry, mgr: Arc<TerminalManager>) {
    let m = Arc::clone(&mgr);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "terminal_create",
        "Create a native Windows ConPTY terminal session bound to the server Job Object (`KILL_ON_JOB_CLOSE`).",
        destructive_ann(),
        move |_ctx, p: TerminalCreateParams| {
            let shell_kind = p.shell.as_deref().unwrap_or("cmd").to_lowercase();
            let exe = match shell_kind.as_str() {
                "powershell" | "pwsh" | "ps" => "powershell.exe",
                _ => "cmd.exe",
            };
            let cols = p.cols.unwrap_or(120).clamp(20, 400);
            let rows = p.rows.unwrap_or(32).clamp(5, 200);

            let pty_system = native_pty_system();
            let pair = pty_system
                .openpty(PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .context("openpty failed")?;

            let mut cmd = CommandBuilder::new(exe);
            if shell_kind == "powershell" || shell_kind == "pwsh" || shell_kind == "ps" {
                cmd.arg("-NoLogo");
            }
            if let Some(ref cwd) = p.cwd {
                cmd.cwd(cwd);
            }

            let child = pair
                .slave
                .spawn_command(cmd)
                .with_context(|| format!("failed to spawn ConPTY shell {exe}"))?;
            drop(pair.slave);

            let pid = child.process_id();
            if let Some(c_pid) = pid
                && let Err(err) = m.job_object.assign_pid(c_pid)
            {
                tracing::warn!("Could not assign ConPTY PID {c_pid} to Job Object: {err}");
            }

            let mut reader = pair.master.try_clone_reader().context("try_clone_reader failed")?;
            let writer: Arc<Mutex<Box<dyn Write + Send>>> =
                Arc::new(Mutex::new(pair.master.take_writer().context("take_writer failed")?));
            let inner = Arc::new(Mutex::new(TermInner {
                output: BoundedRingBuffer::new(DEFAULT_RING_CAP),
                cursor: 0,
            }));
            let inner_bg = Arc::clone(&inner);
            let writer_bg = Arc::clone(&writer);
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let chunk = &buf[..n];
                    // Reply to ConPTY cursor-position query (DSR `\x1b[6n`) triggered by
                    // portable-pty's PSEUDOCONSOLE_INHERIT_CURSOR flag so the shell unblocks.
                    if chunk.windows(4).any(|w| w == b"\x1b[6n")
                        && let Ok(mut w) = writer_bg.lock()
                    {
                        let _ = w.write_all(b"\x1b[1;1R");
                        let _ = w.flush();
                    }
                    if let Ok(mut g) = inner_bg.lock() {
                        g.output.push(chunk);
                    }
                }
            });

            let id = format!("pty_{}", &Uuid::new_v4().simple().to_string()[..10]);
            let session = Arc::new(TerminalSession {
                id: id.clone(),
                shell: exe.to_string(),
                pid,
                created_at: Utc::now().to_rfc3339(),
                master: Mutex::new(pair.master),
                writer,
                child: Mutex::new(child),
                inner,
            });
            m.sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("terminal lock poisoned"))?
                .insert(id.clone(), session);

            json_ok(&json!({
                "terminal_id": id,
                "shell": exe,
                "pid": pid,
                "cols": cols,
                "rows": rows,
            }))
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "terminal_write",
        "Write input text/control sequences to a ConPTY terminal session and optionally resize it.",
        destructive_ann(),
        move |_ctx, p: TerminalWriteParams| {
            let sess = m.get(&p.terminal_id)?;
            if let (Some(cols), Some(rows)) = (p.resize_cols, p.resize_rows) {
                let master = sess
                    .master
                    .lock()
                    .map_err(|_| anyhow::anyhow!("master lock poisoned"))?;
                master.resize(PtySize {
                    rows: rows.clamp(5, 200),
                    cols: cols.clamp(20, 400),
                    pixel_width: 0,
                    pixel_height: 0,
                })?;
            }
            let mut written = 0usize;
            if let Some(ref data) = p.data {
                let mut writer = sess
                    .writer
                    .lock()
                    .map_err(|_| anyhow::anyhow!("writer lock poisoned"))?;
                writer.write_all(data.as_bytes())?;
                writer.flush()?;
                written = data.len();
            }
            json_ok(&json!({ "terminal_id": sess.id, "written_bytes": written }))
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "terminal_read",
        "Read auto-decoded (CP866/CP1251/UTF-8) output from a ConPTY terminal's 2 MiB ring buffer.",
        read_only_ann(),
        move |_ctx, p: TerminalReadParams| {
            let sess = m.get(&p.terminal_id)?;
            let max_bytes = p.max_bytes.unwrap_or(16_384).clamp(256, DEFAULT_RING_CAP);
            let (bytes, truncated, total) = {
                let mut g = sess
                    .inner
                    .lock()
                    .map_err(|_| anyhow::anyhow!("terminal inner lock poisoned"))?;
                let bytes = if p.unread_only {
                    let mut cur = g.cursor;
                    let b = g.output.drain_unread(&mut cur, max_bytes);
                    g.cursor = cur;
                    b
                } else {
                    g.output.read_tail(max_bytes)
                };
                (bytes, g.output.truncated(), g.output.total_written())
            };
            let (text, encoding) = decode_console_bytes(&bytes);
            json_ok(&json!({
                "terminal_id": sess.id,
                "encoding": encoding,
                "bytes_read": bytes.len(),
                "total_written": total,
                "truncated": truncated,
                "output": text,
            }))
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "terminal_list",
        "List active ConPTY terminal sessions.",
        read_only_ann(),
        move |_ctx, _p: TerminalListParams| {
            let map = m
                .sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("terminal lock poisoned"))?;
            let list: Vec<_> = map
                .values()
                .map(|s| {
                    let total = s
                        .inner
                        .lock()
                        .map(|g| g.output.total_written())
                        .unwrap_or(0);
                    json!({
                        "terminal_id": s.id,
                        "shell": s.shell,
                        "pid": s.pid,
                        "created_at": s.created_at,
                        "total_output_bytes": total,
                    })
                })
                .collect();
            json_ok(&json!({ "count": list.len(), "terminals": list }))
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_sync(
        ToolGroup::SystemJobs,
        "terminal_close",
        "Close and terminate a ConPTY terminal session.",
        destructive_ann(),
        move |_ctx, p: TerminalCloseParams| {
            let sess = m
                .sessions
                .lock()
                .map_err(|_| anyhow::anyhow!("terminal lock poisoned"))?
                .remove(&p.terminal_id)
                .with_context(|| format!("Unknown terminal_id: {}", p.terminal_id))?;
            if let Ok(mut child) = sess.child.lock() {
                let _ = child.kill();
                let _ = child.wait();
            }
            json_ok(&json!({ "terminal_id": p.terminal_id, "closed": true }))
        },
    );
}
