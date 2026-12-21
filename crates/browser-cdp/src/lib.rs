//! Direct CDP browser automation crate (`browser-cdp`, feature-gated behind `browser`):
//! - Locale-safe system Edge/Chrome launcher bound to `win_sys::JobObjectGuard` (`KILL_ON_JOB_CLOSE`)
//! - Automatic temporary `--user-data-dir` cleanup on close/idle/Drop
//! - Accessibility Tree snapshotter (`@e1..@eN`, configurable node cap) with stale-ref diagnostics
//! - 5-check actionability auto-wait layer (attached, visible, enabled, unobstructed, stable)
//! - 12 consolidated `browser_*` tools with optional JPEG screenshot compression

#[cfg(feature = "browser")]
pub mod actionability;
#[cfg(feature = "browser")]
pub mod ax_tree;
#[cfg(feature = "browser")]
pub mod launcher;
#[cfg(feature = "browser")]
pub mod session;
#[cfg(feature = "browser")]
pub mod tools;

use std::sync::Arc;

use mcp_core::registry::ToolRegistry;
use win_sys::JobObjectGuard;

pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(feature = "browser")]
pub struct BrowserState {
    pub manager: Arc<session::BrowserManager>,
}

#[cfg(feature = "browser")]
impl BrowserState {
    pub fn new(job_object: Arc<JobObjectGuard>) -> Arc<Self> {
        Arc::new(Self {
            manager: session::BrowserManager::new(job_object),
        })
    }
}

#[cfg(feature = "browser")]
pub fn register_all(registry: &mut ToolRegistry, state: Arc<BrowserState>) {
    tools::register(registry, Arc::clone(&state.manager));
}

#[cfg(not(feature = "browser"))]
pub struct BrowserState;

#[cfg(not(feature = "browser"))]
impl BrowserState {
    pub fn new(_job_object: Arc<JobObjectGuard>) -> Arc<Self> {
        Arc::new(Self)
    }
}

#[cfg(not(feature = "browser"))]
pub fn register_all(_registry: &mut ToolRegistry, _state: Arc<BrowserState>) {}
