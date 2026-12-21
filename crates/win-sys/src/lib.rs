//! Native Windows system integration crate (`win-sys`):
//! - Shared RAII `JobObjectGuard` (`KILL_ON_JOB_CLOSE`) for `run_command`, ConPTY, and `browser-cdp`
//! - Bounded 2 MiB ring buffers with CP866/CP1251/UTF-8 console auto-decoding
//! - Persistent detached jobs verified against `(pid, creation_time)` via `GetProcessTimes`
//! - Native Win32 process/module/thread/handle/TCP/RestartManager diagnostics, `goblin` PE, minidump
//! - Windows admin tools (Event Log, Services, Scheduled Tasks, Registry, ETW) with graceful `ERROR_ACCESS_DENIED`

pub mod detached;
pub mod diagnostics;
pub mod job_object;
pub mod jobs;
pub mod process;
pub mod ring_buffer;
pub mod terminal;
pub mod win_helpers;
pub mod windows_admin;

use std::sync::Arc;

use anyhow::Result;
use mcp_core::registry::ToolRegistry;

pub use job_object::JobObjectGuard;
pub use ring_buffer::{BoundedRingBuffer, DEFAULT_RING_CAP, decode_console_bytes};
pub use win_helpers::{
    ProcessLiveness, get_process_creation_time, is_elevated, is_same_process_alive,
};

pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Shared runtime state owned by all `win-sys` tools.
pub struct WinSysState {
    pub job_object: Arc<JobObjectGuard>,
    pub jobs: Arc<jobs::JobManager>,
    pub terminals: Arc<terminal::TerminalManager>,
    pub monitors: Arc<diagnostics::MonitorManager>,
}

impl WinSysState {
    pub fn new() -> Result<Arc<Self>> {
        let job_object = Arc::new(JobObjectGuard::new()?);
        let jobs = Arc::new(jobs::JobManager::new(Arc::clone(&job_object)));
        let terminals = Arc::new(terminal::TerminalManager::new(Arc::clone(&job_object)));
        let monitors = Arc::new(diagnostics::MonitorManager::new());
        Ok(Arc::new(Self {
            job_object,
            jobs,
            terminals,
            monitors,
        }))
    }
}

/// Register all 33 consolidated `win-sys` tools into the shared `mcp-core` registry.
pub fn register_all(registry: &mut ToolRegistry, state: Arc<WinSysState>) {
    jobs::register(registry, Arc::clone(&state.jobs));
    detached::register(registry);
    terminal::register(registry, Arc::clone(&state.terminals));
    process::register(registry);
    diagnostics::register(registry, Arc::clone(&state.monitors));
    windows_admin::register(registry);
}
