//! Native Windows UI crate (`win-ui`):
//! - Per-Monitor V2 DPI Awareness & virtual-desktop `SendInput` mouse/keyboard
//! - `xcap` screen capture, budgeted inline/link vision transport, pixel-diff `compare_captures`
//! - Native in-process WinRT `Windows.Media.Ocr` with language tag & profile fallback
//! - Window listing & focus with `SW_RESTORE`
//! - Dedicated STA-threaded UI Automation (`uiautomation 0.26`) with `max_depth`, `max_nodes`, and offscreen filtering

pub mod capture;
pub mod dpi;
pub mod input;
pub mod ocr;
pub mod uia;
pub mod windows_mgmt;

use std::sync::Arc;

use mcp_core::registry::ToolRegistry;

pub use dpi::{
    VirtualDesktopMetrics, ensure_dpi_awareness, pixel_to_abs_virtual, virtual_desktop_metrics,
};
pub use input::parse_key_chord;
pub use ocr::available_ocr_languages;

pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Shared runtime state owned by `win-ui` tools (dedicated STA UIA worker thread).
pub struct WinUiState {
    pub uia: uia::UiaWorker,
}

impl WinUiState {
    pub fn new() -> Arc<Self> {
        ensure_dpi_awareness();
        Arc::new(Self {
            uia: uia::UiaWorker::spawn(),
        })
    }
}

/// Register all 14 consolidated `win-ui` tools into the shared `mcp-core` registry.
pub fn register_all(registry: &mut ToolRegistry, state: Arc<WinUiState>) {
    windows_mgmt::register(registry);
    input::register(registry);
    capture::register(registry);
    ocr::register(registry);
    uia::register(registry, state.uia.clone());
}
