//! Per-Monitor V2 DPI Awareness and multi-monitor virtual desktop coordinate math.

use std::sync::Once;

static DPI_INIT: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopMetrics {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Enable Per-Monitor V2 DPI awareness once per process so screen coordinates and
/// `SendInput` match physical pixels even on 125% / 150% / mixed-DPI monitors.
pub fn ensure_dpi_awareness() {
    DPI_INIT.call_once(|| {
        #[cfg(windows)]
        {
            use windows::Win32::UI::HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
            };
            // SAFETY: Process-wide DPI context switch with a static sentinel constant.
            unsafe {
                let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            }
        }
    });
}

/// Query the bounding box of the entire Windows virtual desktop (may have negative X/Y).
pub fn virtual_desktop_metrics() -> VirtualDesktopMetrics {
    ensure_dpi_awareness();
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN,
        };
        // SAFETY: Read-only Win32 system metric queries.
        unsafe {
            let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            VirtualDesktopMetrics {
                x,
                y,
                width,
                height,
            }
        }
    }
    #[cfg(not(windows))]
    {
        VirtualDesktopMetrics {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }
    }
}

/// Convert virtual-desktop pixel `(px, py)` into normalized `[0..65535]` coordinates
/// for `SendInput` with `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
pub fn pixel_to_abs_virtual(px: i32, py: i32, m: VirtualDesktopMetrics) -> (i32, i32) {
    let span_x = (i64::from(m.width.max(1)) - 1).max(1);
    let span_y = (i64::from(m.height.max(1)) - 1).max(1);
    let ax = (((i64::from(px) - i64::from(m.x)) * 65_535 + span_x / 2) / span_x).clamp(0, 65_535);
    let ay = (((i64::from(py) - i64::from(m.y)) * 65_535 + span_y / 2) / span_y).clamp(0, 65_535);
    (ax as i32, ay as i32)
}
