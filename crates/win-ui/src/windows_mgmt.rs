//! Window enumeration and robust focus handling (including `SW_RESTORE` for minimized windows).

use anyhow::{Context, bail};
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolRegistry, destructive_ann, json_ok, read_only_ann};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::dpi::ensure_dpi_awareness;

#[derive(Debug, Clone, Serialize)]
pub struct WindowInfo {
    pub hwnd: isize,
    pub hwnd_hex: String,
    pub title: String,
    pub class_name: String,
    pub pid: u32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub is_minimized: bool,
    pub is_foreground: bool,
}

#[cfg(windows)]
pub fn enumerate_visible_windows() -> Vec<WindowInfo> {
    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect, GetWindowTextLengthW,
        GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    };
    use windows::core::BOOL;

    struct State {
        fg: isize,
        out: Vec<WindowInfo>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points to valid stack-allocated `State` for the duration of EnumWindows.
        unsafe {
            if !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let len = GetWindowTextLengthW(hwnd);
            if len <= 0 {
                return BOOL(1);
            }
            let mut title_buf = vec![0u16; (len as usize) + 1];
            let copied = GetWindowTextW(hwnd, &mut title_buf);
            if copied <= 0 {
                return BOOL(1);
            }
            let title = String::from_utf16_lossy(&title_buf[..copied as usize]);
            if title.trim().is_empty() {
                return BOOL(1);
            }

            let mut cls_buf = [0u16; 256];
            let cls_len = GetClassNameW(hwnd, &mut cls_buf);
            let class_name = String::from_utf16_lossy(&cls_buf[..cls_len.max(0) as usize]);

            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let mut rect = RECT::default();
            let _ = GetWindowRect(hwnd, &mut rect);
            let is_minimized = IsIconic(hwnd).as_bool();

            let state = &mut *(lparam.0 as *mut State);
            state.out.push(WindowInfo {
                hwnd: hwnd.0 as isize,
                hwnd_hex: format!("0x{:x}", hwnd.0 as usize),
                title,
                class_name,
                pid,
                x: rect.left,
                y: rect.top,
                width: (rect.right - rect.left).max(0),
                height: (rect.bottom - rect.top).max(0),
                is_minimized,
                is_foreground: hwnd.0 as isize == state.fg,
            });
            BOOL(1)
        }
    }

    ensure_dpi_awareness();
    let fg = unsafe { GetForegroundWindow().0 as isize };
    let mut state = State {
        fg,
        out: Vec::new(),
    };
    // SAFETY: EnumWindows synchronously invokes enum_proc with pointer to `state`.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&raw mut state) as isize));
    }
    state.out
}

#[cfg(not(windows))]
pub fn enumerate_visible_windows() -> Vec<WindowInfo> {
    Vec::new()
}

pub fn parse_hwnd(raw: &str) -> Option<isize> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        isize::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<isize>().ok()
    }
}

pub fn resolve_target_window(
    hwnd: Option<&str>,
    title_contains: Option<&str>,
) -> Option<WindowInfo> {
    let windows = enumerate_visible_windows();
    if let Some(h_raw) = hwnd
        && let Some(val) = parse_hwnd(h_raw)
    {
        return windows.into_iter().find(|w| w.hwnd == val);
    }
    if let Some(needle) = title_contains {
        let low = needle.to_lowercase();
        return windows
            .into_iter()
            .find(|w| w.title.to_lowercase().contains(&low));
    }
    windows.into_iter().find(|w| w.is_foreground)
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListWindowsParams {
    pub title_contains: Option<String>,
    pub max_lines: Option<usize>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct FocusWindowParams {
    /// Window handle (decimal or `0x...` hex).
    pub hwnd: Option<String>,
    /// Case-insensitive substring match against window title.
    pub title_contains: Option<String>,
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::WinUi,
        "list_windows",
        "List visible top-level windows with DPI-aware coordinates, PID, class, minimized, and foreground flags.",
        read_only_ann(),
        |_ctx, p: ListWindowsParams| {
            let mut wins = enumerate_visible_windows();
            if let Some(ref needle) = p.title_contains {
                let low = needle.to_lowercase();
                wins.retain(|w| w.title.to_lowercase().contains(&low));
            }
            let limit = p.max_lines.unwrap_or(50).clamp(1, 500);
            wins.truncate(limit);
            json_ok(&json!({ "count": wins.len(), "windows": wins }))
        },
    );

    registry.register_sync(
        ToolGroup::WinUi,
        "focus_window",
        "Restore (SW_RESTORE if minimized) and focus a window by hwnd or title substring.",
        destructive_ann(),
        |_ctx, p: FocusWindowParams| {
            if p.hwnd.is_none() && p.title_contains.is_none() {
                bail!("Provide either 'hwnd' or 'title_contains'.");
            }
            let target = resolve_target_window(p.hwnd.as_deref(), p.title_contains.as_deref())
                .context("Target window not found")?;

            #[cfg(windows)]
            {
                use std::ffi::c_void;
                use windows::Win32::Foundation::HWND;
                use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
                use windows::Win32::UI::WindowsAndMessaging::{
                    BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId, IsIconic,
                    SW_RESTORE, SetForegroundWindow, ShowWindow,
                };

                let hwnd = HWND(target.hwnd as *mut c_void);
                // SAFETY: Valid HWND from EnumWindows; restores if iconic and attempts foreground focus.
                unsafe {
                    let was_minimized = IsIconic(hwnd).as_bool();
                    if was_minimized {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        std::thread::sleep(std::time::Duration::from_millis(80));
                    }
                    let _ = BringWindowToTop(hwnd);
                    let _ = SetForegroundWindow(hwnd);
                    let mut now_fg = GetForegroundWindow();
                    if now_fg != hwnd {
                        let fg_thread = GetWindowThreadProcessId(now_fg, None);
                        let cur_thread = GetCurrentThreadId();
                        if fg_thread != 0 && fg_thread != cur_thread {
                            let attached = AttachThreadInput(cur_thread, fg_thread, true).as_bool();
                            let _ = BringWindowToTop(hwnd);
                            let _ = SetForegroundWindow(hwnd);
                            if attached {
                                let _ = AttachThreadInput(cur_thread, fg_thread, false);
                            }
                        }
                        now_fg = GetForegroundWindow();
                    }
                    let focused = now_fg == hwnd;
                    json_ok(&json!({
                        "hwnd": target.hwnd,
                        "hwnd_hex": target.hwnd_hex,
                        "title": target.title,
                        "restored_from_minimized": was_minimized,
                        "focused": focused,
                        "partial_focus": !focused,
                    }))
                }
            }
            #[cfg(not(windows))]
            {
                json_ok(&json!({ "hwnd": target.hwnd, "title": target.title, "focused": false }))
            }
        },
    );
}
