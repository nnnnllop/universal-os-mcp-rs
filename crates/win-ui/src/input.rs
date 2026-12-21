//! DPI-aware virtual-desktop `SendInput` mouse and Unicode/chord keyboard tools.

use anyhow::{Context, bail};
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolRegistry, destructive_ann, json_ok};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::dpi::{ensure_dpi_awareness, pixel_to_abs_virtual, virtual_desktop_metrics};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct MouseActionParams {
    /// `move`, `click`, `double_click`, `right_click`, `middle_click`, `down`, `up`, or `scroll`.
    pub action: String,
    pub x: Option<i32>,
    pub y: Option<i32>,
    /// Mouse wheel notches (positive = up / right, negative = down / left).
    pub delta_y: Option<i32>,
    pub delta_x: Option<i32>,
    /// Optional focus click before scrolling: `none` (default), `left`, or `middle`.
    pub focus_mode: Option<String>,
    /// Button for `down`/`up`: `left` (default), `right`, or `middle`.
    pub button: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KeyboardActionParams {
    /// Unicode text to type (layout-independent via `KEYEVENTF_UNICODE`).
    pub text: Option<String>,
    /// Key or chord to press, e.g. `enter`, `tab`, `page_down`, `ctrl+c`, `alt+f4`.
    pub key: Option<String>,
    /// Repeat count for `key` (default 1, max 50).
    pub times: Option<usize>,
    /// Optional delay between repeats in ms (default 35).
    pub delay_ms: Option<u64>,
}

/// Parse a key name or `+`-separated chord into modifier/main virtual-key codes.
pub fn parse_key_chord(spec: &str) -> Result<Vec<u16>, anyhow::Error> {
    let parts: Vec<&str> = spec
        .split('+')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        bail!("Key specification cannot be empty");
    }
    let mut codes = Vec::with_capacity(parts.len());
    for part in parts {
        let vk = match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => 0x11,
            "alt" | "menu" => 0x12,
            "shift" => 0x10,
            "win" | "meta" | "super" => 0x5B,
            "enter" | "return" => 0x0D,
            "esc" | "escape" => 0x1B,
            "tab" => 0x09,
            "space" => 0x20,
            "backspace" | "bs" => 0x08,
            "delete" | "del" => 0x2E,
            "insert" | "ins" => 0x2D,
            "home" => 0x24,
            "end" => 0x23,
            "page_up" | "pgup" | "pageup" => 0x21,
            "page_down" | "pgdn" | "pagedown" => 0x22,
            "left" => 0x25,
            "up" => 0x26,
            "right" => 0x27,
            "down" => 0x28,
            "f1" => 0x70,
            "f2" => 0x71,
            "f3" => 0x72,
            "f4" => 0x73,
            "f5" => 0x74,
            "f6" => 0x75,
            "f7" => 0x76,
            "f8" => 0x77,
            "f9" => 0x78,
            "f10" => 0x79,
            "f11" => 0x7A,
            "f12" => 0x7B,
            single if single.len() == 1 => {
                let ch = single.chars().next().unwrap().to_ascii_uppercase();
                if ch.is_ascii_alphanumeric() {
                    ch as u16
                } else {
                    bail!("Unsupported single-character key: '{part}'");
                }
            }
            other => bail!("Unknown key name: '{other}'"),
        };
        codes.push(vk);
    }
    Ok(codes)
}

#[cfg(windows)]
fn send_mouse_input(flags: u32, dx: i32, dy: i32, mouse_data: u32) -> anyhow::Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_MOUSE, MOUSE_EVENT_FLAGS, MOUSEINPUT, SendInput,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: mouse_data,
                dwFlags: MOUSE_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: Passes a valid stack-allocated INPUT slice matching `size_of::<INPUT>()`.
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent != 1 {
        bail!("SendInput(mouse) returned {sent} (expected 1)");
    }
    Ok(())
}

#[cfg(windows)]
fn send_move_abs(x: i32, y: i32) -> anyhow::Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK,
    };
    let metrics = virtual_desktop_metrics();
    let (ax, ay) = pixel_to_abs_virtual(x, y, metrics);
    send_mouse_input(
        (MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK).0,
        ax,
        ay,
        0,
    )
}

#[cfg(windows)]
fn button_flags(button: &str) -> anyhow::Result<(u32, u32)> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
        MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    };
    match button.to_ascii_lowercase().as_str() {
        "left" => Ok((MOUSEEVENTF_LEFTDOWN.0, MOUSEEVENTF_LEFTUP.0)),
        "right" => Ok((MOUSEEVENTF_RIGHTDOWN.0, MOUSEEVENTF_RIGHTUP.0)),
        "middle" => Ok((MOUSEEVENTF_MIDDLEDOWN.0, MOUSEEVENTF_MIDDLEUP.0)),
        other => bail!("Unsupported mouse button '{other}'"),
    }
}

#[cfg(windows)]
fn send_key_vk(vk: u16, key_up: bool) -> anyhow::Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        VIRTUAL_KEY,
    };
    let flags = if key_up {
        KEYEVENTF_KEYUP
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    // SAFETY: Passes a valid stack-allocated INPUT slice.
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    if sent != 1 {
        bail!("SendInput(key) returned {sent}");
    }
    Ok(())
}

#[cfg(windows)]
fn send_unicode_text(text: &str) -> anyhow::Result<usize> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput,
        VIRTUAL_KEY,
    };
    let mut inputs = Vec::new();
    for unit in text.encode_utf16() {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(0),
                    wScan: unit,
                    dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    if inputs.is_empty() {
        return Ok(0);
    }
    // SAFETY: Valid slice of keyboard INPUT events sent in one batch.
    let sent = unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
    Ok(sent as usize / 2)
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::WinUi,
        "mouse_action",
        "DPI-aware virtual-desktop mouse control (`move`, `click`, `double_click`, `right_click`, `middle_click`, `down`, `up`, `scroll`).",
        destructive_ann(),
        |_ctx, p: MouseActionParams| {
            ensure_dpi_awareness();
            #[cfg(windows)]
            {
                use windows::Win32::UI::Input::KeyboardAndMouse::{
                    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_WHEEL,
                };
                if let (Some(x), Some(y)) = (p.x, p.y) {
                    send_move_abs(x, y)?;
                }
                match p.action.to_ascii_lowercase().as_str() {
                    "move" => {}
                    "click" => {
                        let (dn, up) = button_flags(p.button.as_deref().unwrap_or("left"))?;
                        send_mouse_input(dn, 0, 0, 0)?;
                        send_mouse_input(up, 0, 0, 0)?;
                    }
                    "double_click" => {
                        let (dn, up) = button_flags(p.button.as_deref().unwrap_or("left"))?;
                        for _ in 0..2 {
                            send_mouse_input(dn, 0, 0, 0)?;
                            send_mouse_input(up, 0, 0, 0)?;
                            std::thread::sleep(std::time::Duration::from_millis(40));
                        }
                    }
                    "right_click" => {
                        let (dn, up) = button_flags("right")?;
                        send_mouse_input(dn, 0, 0, 0)?;
                        send_mouse_input(up, 0, 0, 0)?;
                    }
                    "middle_click" => {
                        let (dn, up) = button_flags("middle")?;
                        send_mouse_input(dn, 0, 0, 0)?;
                        send_mouse_input(up, 0, 0, 0)?;
                    }
                    "down" => {
                        let (dn, _) = button_flags(p.button.as_deref().unwrap_or("left"))?;
                        send_mouse_input(dn, 0, 0, 0)?;
                    }
                    "up" => {
                        let (_, up) = button_flags(p.button.as_deref().unwrap_or("left"))?;
                        send_mouse_input(up, 0, 0, 0)?;
                    }
                    "scroll" => {
                        match p.focus_mode.as_deref().unwrap_or("none") {
                            "left" => {
                                let (dn, up) = button_flags("left")?;
                                send_mouse_input(dn, 0, 0, 0)?;
                                send_mouse_input(up, 0, 0, 0)?;
                            }
                            "middle" => {
                                let (dn, up) = button_flags("middle")?;
                                send_mouse_input(dn, 0, 0, 0)?;
                                send_mouse_input(up, 0, 0, 0)?;
                            }
                            _ => {}
                        }
                        if let Some(dy) = p.delta_y {
                            let steps = dy.unsigned_abs().min(60);
                            let notch: i32 = if dy >= 0 { 120 } else { -120 };
                            for _ in 0..steps {
                                send_mouse_input(MOUSEEVENTF_WHEEL.0, 0, 0, notch as u32)?;
                                std::thread::sleep(std::time::Duration::from_millis(12));
                            }
                        }
                        if let Some(dx) = p.delta_x {
                            let steps = dx.unsigned_abs().min(60);
                            let notch: i32 = if dx >= 0 { 120 } else { -120 };
                            for _ in 0..steps {
                                send_mouse_input(MOUSEEVENTF_HWHEEL.0, 0, 0, notch as u32)?;
                                std::thread::sleep(std::time::Duration::from_millis(12));
                            }
                        }
                    }
                    other => bail!("Unsupported mouse action '{other}'"),
                }
                let metrics = virtual_desktop_metrics();
                json_ok(&json!({
                    "ok": true,
                    "action": p.action,
                    "x": p.x,
                    "y": p.y,
                    "virtual_desktop": {
                        "x": metrics.x,
                        "y": metrics.y,
                        "width": metrics.width,
                        "height": metrics.height,
                    },
                }))
            }
            #[cfg(not(windows))]
            {
                let _ = p;
                bail!("mouse_action is Windows-only")
            }
        },
    );

    registry.register_sync(
        ToolGroup::WinUi,
        "keyboard_action",
        "Type Unicode text (layout-independent KEYEVENTF_UNICODE) and/or press key chords (e.g. `ctrl+c`, `page_down`).",
        destructive_ann(),
        |_ctx, p: KeyboardActionParams| {
            if p.text.is_none() && p.key.is_none() {
                bail!("Provide 'text' and/or 'key'.");
            }
            #[cfg(windows)]
            {
                let mut typed_chars = 0usize;
                if let Some(ref text) = p.text {
                    typed_chars = send_unicode_text(text)?;
                }
                let mut pressed = 0usize;
                if let Some(ref key_spec) = p.key {
                    let chord = parse_key_chord(key_spec).context("invalid key chord")?;
                    let times = p.times.unwrap_or(1).clamp(1, 50);
                    let delay = std::time::Duration::from_millis(p.delay_ms.unwrap_or(35).min(1000));
                    for i in 0..times {
                        for &vk in &chord {
                            send_key_vk(vk, false)?;
                        }
                        for &vk in chord.iter().rev() {
                            send_key_vk(vk, true)?;
                        }
                        pressed += 1;
                        if i + 1 < times {
                            std::thread::sleep(delay);
                        }
                    }
                }
                json_ok(&json!({
                    "ok": true,
                    "typed_utf16_units": typed_chars,
                    "key_presses": pressed,
                }))
            }
            #[cfg(not(windows))]
            {
                let _ = p;
                bail!("keyboard_action is Windows-only")
            }
        },
    );
}
