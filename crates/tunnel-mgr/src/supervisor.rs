//! Async supervisor for `cloudflared.exe` with `JobObjectGuard` ownership,
//! `CREATE_NO_WINDOW`, structured status transitions, bounded log ring buffer,
//! broadcast events, and exponential backoff restarts.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chrono::Utc;
use mcp_core::config::{AppConfig, AppPaths, atomic_write};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use win_sys::JobObjectGuard;

use crate::cloudflared::{CREATE_NO_WINDOW, find_cloudflared};
use crate::config_gen::{cf_dir as default_cf_dir, clean_hostname, extract_quick_tunnel_url};

/// Maximum number of recent `cloudflared` log lines kept in memory for the GUI.
pub const DEFAULT_LOG_RING_CAP: usize = 500;

const BACKOFF_SCHEDULE_SECS: &[u64] = &[3, 9, 27, 60];
const HEALTHY_UPTIME_RESET_SECS: u64 = 60;

/// Structured lifecycle state of the Cloudflare Tunnel process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TunnelStatus {
    Stopped,
    Starting,
    Running {
        url: String,
    },
    Reconnecting {
        attempt: u32,
        delay_secs: u64,
        last_error: String,
    },
    Error {
        message: String,
    },
}

/// One timestamped log line emitted by the tunnel supervisor or `cloudflared`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelLogEntry {
    pub ts: String,
    pub source: String,
    pub line: String,
}

/// Real-time event broadcast to subscribers (e.g. Tauri GUI / headless logger).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum TunnelEvent {
    Status(TunnelStatus),
    Log(TunnelLogEntry),
}

/// Parameters controlling how `cloudflared` is launched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TunnelLaunchConfig {
    /// `"quick"` or `"custom"`.
    pub mode: String,
    pub port: u16,
    pub hostname: String,
    /// `"http2"`, `"quic"`, or `"auto"`.
    pub protocol: String,
    pub region: String,
    pub auto_restart: bool,
    pub cf_dir: Option<PathBuf>,
}

impl TunnelLaunchConfig {
    pub fn from_app_config(cfg: &AppConfig) -> Self {
        Self {
            mode: cfg.mode.clone(),
            port: cfg.port,
            hostname: cfg.hostname.clone(),
            protocol: cfg.cf_protocol.clone(),
            region: cfg.cf_region.clone(),
            auto_restart: cfg.auto_restart,
            cf_dir: None,
        }
    }
}

/// Fixed-capacity FIFO ring buffer storing recent tunnel log lines.
#[derive(Debug)]
pub struct LogRingBuffer {
    cap: usize,
    entries: VecDeque<TunnelLogEntry>,
}

impl LogRingBuffer {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            cap,
            entries: VecDeque::with_capacity(cap.min(DEFAULT_LOG_RING_CAP)),
        }
    }

    pub fn push(&mut self, entry: TunnelLogEntry) {
        if self.entries.len() >= self.cap {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    pub fn snapshot(&self) -> Vec<TunnelLogEntry> {
        self.entries.iter().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

struct SharedState {
    paths: AppPaths,
    job_object: Arc<JobObjectGuard>,
    status: RwLock<TunnelStatus>,
    logs: Mutex<LogRingBuffer>,
    events: broadcast::Sender<TunnelEvent>,
    active_pid: Mutex<Option<u32>>,
}

impl SharedState {
    fn set_status(&self, next: TunnelStatus) {
        if let Ok(mut guard) = self.status.write() {
            *guard = next.clone();
        }
        let _ = self.events.send(TunnelEvent::Status(next));
    }

    fn push_log(&self, source: &str, line: impl Into<String>) {
        let entry = TunnelLogEntry {
            ts: Utc::now().format("%H:%M:%S").to_string(),
            source: source.to_string(),
            line: line.into(),
        };
        if let Ok(mut buf) = self.logs.lock() {
            buf.push(entry.clone());
        }
        let _ = self.events.send(TunnelEvent::Log(entry));
    }

    fn set_pid(&self, pid: Option<u32>) {
        if let Ok(mut guard) = self.active_pid.lock() {
            *guard = pid;
        }
    }

    fn write_public_url(&self, url: &str) {
        let clean = url.trim().trim_end_matches('/');
        if !clean.is_empty() {
            let _ = atomic_write(&self.paths.public_url_txt, format!("{clean}\n").as_bytes());
        }
    }

    fn clear_public_url(&self) {
        let _ = std::fs::remove_file(&self.paths.public_url_txt);
    }
}

struct RuntimeHandle {
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

/// Supervises a single `cloudflared.exe` tunnel process tied to a `JobObjectGuard`.
pub struct TunnelSupervisor {
    shared: Arc<SharedState>,
    runtime: tokio::sync::Mutex<Option<RuntimeHandle>>,
}

impl TunnelSupervisor {
    /// Create a supervisor with the default 500-line log ring buffer.
    pub fn new(paths: AppPaths, job_object: Arc<JobObjectGuard>) -> Self {
        Self::with_log_capacity(paths, job_object, DEFAULT_LOG_RING_CAP)
    }

    pub fn with_log_capacity(
        paths: AppPaths,
        job_object: Arc<JobObjectGuard>,
        log_cap: usize,
    ) -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            shared: Arc::new(SharedState {
                paths,
                job_object,
                status: RwLock::new(TunnelStatus::Stopped),
                logs: Mutex::new(LogRingBuffer::new(log_cap)),
                events: tx,
                active_pid: Mutex::new(None),
            }),
            runtime: tokio::sync::Mutex::new(None),
        }
    }

    pub fn status(&self) -> TunnelStatus {
        self.shared
            .status
            .read()
            .map(|g| g.clone())
            .unwrap_or(TunnelStatus::Stopped)
    }

    pub fn recent_logs(&self) -> Vec<TunnelLogEntry> {
        self.shared
            .logs
            .lock()
            .map(|g| g.snapshot())
            .unwrap_or_default()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TunnelEvent> {
        self.shared.events.subscribe()
    }

    pub fn active_pid(&self) -> Option<u32> {
        self.shared.active_pid.lock().ok().and_then(|g| *g)
    }

    pub fn is_running(&self) -> bool {
        !matches!(
            self.status(),
            TunnelStatus::Stopped | TunnelStatus::Error { .. }
        )
    }

    /// Start (or restart) the Cloudflare Tunnel according to `cfg`.
    pub async fn start(&self, cfg: TunnelLaunchConfig) -> Result<()> {
        self.stop().await;

        let cf_exe = match find_cloudflared(&self.shared.paths) {
            Some(exe) => exe,
            None => {
                let msg =
                    "cloudflared.exe not found. Install it from the Setup Wizard.".to_string();
                self.shared.push_log("supervisor", &msg);
                self.shared.set_status(TunnelStatus::Error {
                    message: msg.clone(),
                });
                bail!("{msg}");
            }
        };

        let mode = if cfg.mode.eq_ignore_ascii_case("custom") {
            "custom"
        } else {
            "quick"
        };

        let (args, expected_custom_url) = build_cloudflared_args(&self.shared.paths, &cfg, mode)
            .inspect_err(|err| {
                let msg = err.to_string();
                self.shared.push_log("supervisor", &msg);
                self.shared.set_status(TunnelStatus::Error { message: msg });
            })?;

        let cancel = CancellationToken::new();
        let shared = Arc::clone(&self.shared);
        let cancel_task = cancel.clone();
        let auto_restart = cfg.auto_restart;
        let is_custom = mode == "custom";
        let initial_region = cfg.region.clone();
        let initial_args = args;

        shared.set_status(TunnelStatus::Starting);
        shared.push_log(
            "supervisor",
            format!("Starting cloudflared ({mode} mode): {}", cf_exe.display()),
        );

        let task = tokio::spawn(async move {
            run_supervisor_loop(
                shared,
                cf_exe,
                initial_args,
                is_custom,
                expected_custom_url,
                initial_region,
                auto_restart,
                cancel_task,
            )
            .await;
        });

        let mut rt = self.runtime.lock().await;
        *rt = Some(RuntimeHandle { cancel, task });
        Ok(())
    }

    /// Stop the running tunnel process and clear `public_url.txt`.
    pub async fn stop(&self) {
        let handle = {
            let mut rt = self.runtime.lock().await;
            rt.take()
        };

        if let Some(h) = handle {
            h.cancel.cancel();
            let mut task = h.task;
            if tokio::time::timeout(Duration::from_secs(5), &mut task)
                .await
                .is_err()
            {
                if let Some(pid) = self.active_pid() {
                    let _ = win_sys::win_helpers::kill_process_tree(pid, true).await;
                }
                task.abort();
            }
        }

        self.shared.set_pid(None);
        self.shared.clear_public_url();
        self.shared.set_status(TunnelStatus::Stopped);
    }
}

impl Drop for TunnelSupervisor {
    fn drop(&mut self) {
        if let Ok(mut rt) = self.runtime.try_lock()
            && let Some(h) = rt.take()
        {
            h.cancel.cancel();
        }
        self.shared.clear_public_url();
    }
}

/// Write an isolated minimal config file for Quick Tunnel mode so `cloudflared`
/// ignores any existing `%USERPROFILE%\.cloudflared\config.yml` (which otherwise
/// routes `*.trycloudflare.com` requests into `http_status:404`) and honors `region`.
pub fn write_quick_tunnel_config(paths: &AppPaths, region: &str) -> Result<PathBuf> {
    let mut lines = vec!["no-autoupdate: true".to_string()];
    let clean_region = region.trim();
    if !clean_region.is_empty() {
        lines.push(format!("region: {clean_region}"));
    }
    lines.push(String::new());
    let cfg_path = paths.root.join("quick_tunnel.yml");
    atomic_write(&cfg_path, lines.join("\r\n").as_bytes())?;
    Ok(cfg_path)
}

fn build_cloudflared_args(
    paths: &AppPaths,
    cfg: &TunnelLaunchConfig,
    mode: &str,
) -> Result<(Vec<String>, Option<String>)> {
    if cfg.port == 0 {
        bail!("Local port must be between 1 and 65535.");
    }
    let proto = match cfg.protocol.trim().to_ascii_lowercase().as_str() {
        "quic" => "quic",
        "auto" => "auto",
        _ => "http2",
    };

    if mode == "custom" {
        let clean_host = clean_hostname(&cfg.hostname)?;
        let cf_dir = cfg.cf_dir.clone().unwrap_or_else(default_cf_dir);
        let config_yml = cf_dir.join("config.yml");
        if !config_yml.is_file() {
            bail!(
                "Missing {}. Run the Custom Domain setup wizard first.",
                config_yml.display()
            );
        }
        let args = vec![
            "tunnel".to_string(),
            "--no-autoupdate".to_string(),
            "--config".to_string(),
            config_yml.to_string_lossy().into_owned(),
            "--protocol".to_string(),
            proto.to_string(),
            "run".to_string(),
        ];
        Ok((args, Some(format!("https://{clean_host}"))))
    } else {
        let quick_cfg = write_quick_tunnel_config(paths, &cfg.region)?;
        let args = vec![
            "tunnel".to_string(),
            "--no-autoupdate".to_string(),
            "--config".to_string(),
            quick_cfg.to_string_lossy().into_owned(),
            "--protocol".to_string(),
            proto.to_string(),
            "--url".to_string(),
            format!("http://127.0.0.1:{}", cfg.port),
        ];
        Ok((args, None))
    }
}

/// Per-line state machine used by the supervisor (unit-testable without spawning `cloudflared`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TunnelLineState {
    pub pending_url: Option<String>,
    pub edge_connected: bool,
    pub running_announced: bool,
    pub fallback_to_us_triggered: bool,
    pub last_error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineAction {
    None,
    UrlDiscovered(String),
    EdgeReady { url: String },
    FallbackToUs,
}

fn is_benign_cf_error(lower: &str) -> bool {
    if lower.contains("failed to initialize dns local resolver")
        || lower.contains("failed to refresh dns local resolver")
        || lower.contains("cannot determine default origin")
    {
        return true;
    }
    lower.contains(" inf ")
        && (lower.contains("precheck")
            || lower.contains("udp connectivity")
            || lower.contains("quic connection failed")
            || lower.contains("connectivity pre-checks")
            || lower.contains("allow outbound")
            || lower.contains("port 7844"))
}

/// Process one `cloudflared` output line and return any lifecycle action to perform.
pub fn process_cf_line(
    state: &mut TunnelLineState,
    line: &str,
    is_custom: bool,
    expected_custom_url: Option<&str>,
    auto_region_active: bool,
) -> LineAction {
    let lower = line.to_ascii_lowercase();
    if (lower.contains("err ") || lower.contains("error") || lower.contains("failed"))
        && !is_benign_cf_error(&lower)
    {
        state.last_error = line.chars().take(240).collect();
    }

    if !state.edge_connected
        && !is_custom
        && auto_region_active
        && !state.fallback_to_us_triggered
        && !lower.contains(" inf ")
        && (lower.contains("127.0.0.1:7844")
            || lower.contains("allow outbound")
            || lower.contains("port 7844"))
    {
        state.fallback_to_us_triggered = true;
        return LineAction::FallbackToUs;
    }

    let mut discovered_now = None;
    if !is_custom
        && state.pending_url.is_none()
        && let Some(url) = extract_quick_tunnel_url(line)
    {
        state.pending_url = Some(url.clone());
        discovered_now = Some(url);
    }

    if lower.contains("registered tunnel connection") {
        state.edge_connected = true;
    }

    if !state.running_announced && state.edge_connected {
        let ready_url = if is_custom {
            expected_custom_url.map(ToString::to_string)
        } else {
            state.pending_url.clone()
        };
        if let Some(url) = ready_url {
            state.running_announced = true;
            return LineAction::EdgeReady { url };
        }
    }

    if let Some(url) = discovered_now {
        return LineAction::UrlDiscovered(url);
    }
    LineAction::None
}

#[allow(clippy::too_many_arguments)]
async fn run_supervisor_loop(
    shared: Arc<SharedState>,
    cf_exe: PathBuf,
    mut args: Vec<String>,
    is_custom: bool,
    expected_custom_url: Option<String>,
    mut current_region: String,
    auto_restart: bool,
    cancel: CancellationToken,
) {
    let mut attempt: u32 = 0;

    loop {
        if cancel.is_cancelled() {
            break;
        }

        let started_at = Instant::now();
        let mut cmd = Command::new(&cf_exe);
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                let msg = format!("Failed to spawn cloudflared: {err}");
                shared.push_log("supervisor", &msg);
                shared.clear_public_url();
                if !auto_restart {
                    shared.set_status(TunnelStatus::Error { message: msg });
                    return;
                }
                attempt = attempt.saturating_add(1);
                let delay = backoff_delay_secs(attempt);
                shared.set_status(TunnelStatus::Reconnecting {
                    attempt,
                    delay_secs: delay,
                    last_error: msg,
                });
                if wait_cancellable(delay, &cancel).await {
                    break;
                }
                continue;
            }
        };

        if let Some(pid) = child.id() {
            shared.set_pid(Some(pid));
            if let Err(err) = shared.job_object.assign_pid(pid) {
                warn!(pid, error = %err, "Failed to assign cloudflared to JobObjectGuard");
                shared.push_log(
                    "supervisor",
                    format!("Warning: could not attach cloudflared PID {pid} to Job Object: {err}"),
                );
            } else {
                info!(pid, "cloudflared attached to JobObjectGuard");
            }
        }

        let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let stdout_task = child
            .stdout
            .take()
            .map(|s| spawn_line_reader(s, line_tx.clone()));
        let stderr_task = child
            .stderr
            .take()
            .map(|s| spawn_line_reader(s, line_tx.clone()));
        drop(line_tx);

        let mut line_state = TunnelLineState::default();
        let mut restart_immediately_for_us = false;

        let exit_status = loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    shared.push_log("supervisor", "Stopping cloudflared...");
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    if let Some(t) = stdout_task { let _ = t.await; }
                    if let Some(t) = stderr_task { let _ = t.await; }
                    shared.set_pid(None);
                    shared.clear_public_url();
                    shared.set_status(TunnelStatus::Stopped);
                    return;
                }
                maybe_line = line_rx.recv() => {
                    if let Some(line) = maybe_line {
                        let action = handle_cf_line(
                            &shared,
                            &line,
                            is_custom,
                            expected_custom_url.as_deref(),
                            current_region.trim().is_empty(),
                            &mut line_state,
                        );
                        if matches!(action, LineAction::FallbackToUs) {
                            restart_immediately_for_us = true;
                            shared.push_log(
                                "supervisor",
                                "Auto region blocked on port 7844; switching Quick Tunnel to region=us...",
                            );
                            let _ = child.kill().await;
                            break child.wait().await;
                        }
                    } else {
                        break child.wait().await;
                    }
                }
            }
        };

        if let Some(t) = stdout_task {
            let _ = t.await;
        }
        if let Some(t) = stderr_task {
            let _ = t.await;
        }

        shared.set_pid(None);
        shared.clear_public_url();

        if cancel.is_cancelled() {
            break;
        }

        if restart_immediately_for_us {
            current_region = "us".to_string();
            match write_quick_tunnel_config(&shared.paths, &current_region) {
                Ok(quick_cfg) => {
                    let path_str = quick_cfg.to_string_lossy().into_owned();
                    if let Some(pos) = args.iter().position(|a| a == "--config")
                        && let Some(slot) = args.get_mut(pos + 1)
                    {
                        *slot = path_str;
                    }
                    shared.set_status(TunnelStatus::Starting);
                    continue;
                }
                Err(err) => {
                    shared.push_log(
                        "supervisor",
                        format!("Failed to write quick_tunnel.yml for region=us fallback: {err}"),
                    );
                }
            }
        }

        let exit_desc = match exit_status {
            Ok(s) => format!("cloudflared exited with status {s}"),
            Err(e) => format!("cloudflared wait error: {e}"),
        };
        let reason = if line_state.last_error.is_empty() {
            exit_desc.clone()
        } else {
            format!("{exit_desc} ({})", line_state.last_error)
        };
        shared.push_log("supervisor", &reason);

        if !auto_restart {
            shared.set_status(TunnelStatus::Error { message: reason });
            return;
        }

        if started_at.elapsed() >= Duration::from_secs(HEALTHY_UPTIME_RESET_SECS) {
            attempt = 0;
        }
        attempt = attempt.saturating_add(1);
        let delay = backoff_delay_secs(attempt);
        shared.push_log(
            "supervisor",
            format!("Reconnecting in {delay}s (attempt {attempt})..."),
        );
        shared.set_status(TunnelStatus::Reconnecting {
            attempt,
            delay_secs: delay,
            last_error: reason,
        });

        if wait_cancellable(delay, &cancel).await {
            break;
        }
        shared.set_status(TunnelStatus::Starting);
    }

    shared.set_pid(None);
    shared.clear_public_url();
    shared.set_status(TunnelStatus::Stopped);
}

fn spawn_line_reader<R>(reader: R, tx: tokio::sync::mpsc::UnboundedSender<String>) -> JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() && tx.send(line).is_err() {
                break;
            }
        }
    })
}

fn handle_cf_line(
    shared: &SharedState,
    line: &str,
    is_custom: bool,
    expected_custom_url: Option<&str>,
    auto_region_active: bool,
    state: &mut TunnelLineState,
) -> LineAction {
    shared.push_log("cloudflared", line);

    let action = process_cf_line(
        state,
        line,
        is_custom,
        expected_custom_url,
        auto_region_active,
    );
    match &action {
        LineAction::UrlDiscovered(url) => {
            shared.write_public_url(url);
            shared.push_log(
                "supervisor",
                format!(
                    "Quick Tunnel URL assigned ({url}), waiting for Cloudflare edge connection..."
                ),
            );
        }
        LineAction::EdgeReady { url } => {
            shared.write_public_url(url);
            shared.set_status(TunnelStatus::Running { url: url.clone() });
        }
        LineAction::None | LineAction::FallbackToUs => {}
    }
    action
}

fn backoff_delay_secs(attempt: u32) -> u64 {
    let idx = attempt
        .saturating_sub(1)
        .min((BACKOFF_SCHEDULE_SECS.len() - 1) as u32) as usize;
    BACKOFF_SCHEDULE_SECS[idx]
}

async fn wait_cancellable(secs: u64, cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(Duration::from_secs(secs)) => false,
    }
}
