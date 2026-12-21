//! All 12 consolidated `ToolGroup::Browser` CDP tools (all accept optional `session_id`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chromiumoxide::cdp::browser_protocol::dom::SetFileInputFilesParams;
use chromiumoxide::cdp::browser_protocol::input::{
    DispatchKeyEventParams, DispatchKeyEventType, DispatchMouseEventParams, DispatchMouseEventType,
    InsertTextParams, MouseButton,
};
use chromiumoxide::cdp::browser_protocol::page::{
    CaptureScreenshotFormat, CaptureScreenshotParams,
};
use chromiumoxide::cdp::js_protocol::runtime::EvaluateParams;
use chrono::Utc;
use image::ImageFormat;
use image::codecs::jpeg::JpegEncoder;
use mcp_core::config::{ToolGroup, resolve_public_base_url};
use mcp_core::registry::{ToolContext, ToolRegistry, destructive_ann, json_ok, read_only_ann};
use rmcp::model::{CallToolResult, ContentBlock, Resource};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::actionability::{call_on_object, wait_until_actionable};
use crate::ax_tree::capture_ax_tree;
use crate::session::{BrowserManager, OpenSessionOptions};

fn sess_id(opt: Option<&str>) -> String {
    opt.map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string()
}

fn default_true() -> bool {
    true
}

fn key_info(name: &str) -> (&'static str, &'static str, i64) {
    match name.to_ascii_lowercase().as_str() {
        "enter" | "return" => ("Enter", "Enter", 13),
        "tab" => ("Tab", "Tab", 9),
        "escape" | "esc" => ("Escape", "Escape", 27),
        "backspace" => ("Backspace", "Backspace", 8),
        "delete" | "del" => ("Delete", "Delete", 46),
        "space" => (" ", "Space", 32),
        "arrowdown" | "down" => ("ArrowDown", "ArrowDown", 40),
        "arrowup" | "up" => ("ArrowUp", "ArrowUp", 38),
        "arrowleft" | "left" => ("ArrowLeft", "ArrowLeft", 37),
        "arrowright" | "right" => ("ArrowRight", "ArrowRight", 39),
        "pagedown" | "page_down" => ("PageDown", "PageDown", 34),
        "pageup" | "page_up" => ("PageUp", "PageUp", 33),
        "home" => ("Home", "Home", 36),
        "end" => ("End", "End", 35),
        _ => ("Enter", "Enter", 13),
    }
}

async fn dispatch_mouse_click(
    page: &chromiumoxide::Page,
    x: f64,
    y: f64,
    button: &str,
    click_count: i64,
) -> Result<()> {
    let btn = match button.to_ascii_lowercase().as_str() {
        "right" => MouseButton::Right,
        "middle" => MouseButton::Middle,
        _ => MouseButton::Left,
    };
    page.execute(
        DispatchMouseEventParams::builder()
            .r#type(DispatchMouseEventType::MouseMoved)
            .x(x)
            .y(y)
            .build()
            .map_err(|e| anyhow::anyhow!("{e}"))?,
    )
    .await?;
    for i in 1..=click_count.clamp(1, 3) {
        page.execute(
            DispatchMouseEventParams::builder()
                .r#type(DispatchMouseEventType::MousePressed)
                .x(x)
                .y(y)
                .button(btn.clone())
                .click_count(i)
                .build()
                .map_err(|e| anyhow::anyhow!("{e}"))?,
        )
        .await?;
        page.execute(
            DispatchMouseEventParams::builder()
                .r#type(DispatchMouseEventType::MouseReleased)
                .x(x)
                .y(y)
                .button(btn.clone())
                .click_count(i)
                .build()
                .map_err(|e| anyhow::anyhow!("{e}"))?,
        )
        .await?;
    }
    Ok(())
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrowserOpenParams {
    pub url: String,
    pub session_id: Option<String>,
    #[serde(default = "default_true")]
    pub headless: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub device_scale_factor: Option<f64>,
    #[serde(default)]
    pub is_mobile: bool,
    #[serde(default)]
    pub has_touch: bool,
    pub idle_timeout_seconds: Option<u64>,
    /// Optional persistent user-data-dir (temporary dirs are auto-deleted on close).
    pub profile_dir: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowserCloseParams {
    pub session_id: Option<String>,
    #[serde(default)]
    pub all: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowserSessionsParams {}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowserSnapshotParams {
    pub session_id: Option<String>,
    /// Max AX-Tree nodes to return (defaults to config `browser_ax_max_nodes`, ~300).
    pub max_nodes: Option<usize>,
    /// Capture and attach a screenshot alongside the AX-Tree.
    #[serde(default)]
    pub include_screenshot: bool,
    /// `jpeg` (default, compact) or `png`.
    pub format: Option<String>,
    /// JPEG quality 40..95 (defaults to config `browser_jpeg_quality`).
    pub jpeg_quality: Option<u8>,
    #[serde(default)]
    pub full_page: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrowserClickParams {
    /// Target AX-Tree ref (`@e1`) or CSS selector fallback.
    pub target: String,
    pub session_id: Option<String>,
    pub button: Option<String>,
    pub click_count: Option<i64>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrowserTypeParams {
    /// Target AX-Tree ref (`@e1`) or CSS selector fallback.
    pub target: String,
    /// `fill` (default), `type`, `press`, `select`, or `hover`.
    pub action: Option<String>,
    /// Text value / key name / option value depending on `action`.
    pub value: Option<String>,
    pub session_id: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowserWaitParams {
    pub session_id: Option<String>,
    pub target: Option<String>,
    /// `visible` (default), `present`, or `gone`.
    pub state: Option<String>,
    pub url_contains: Option<String>,
    pub text_contains: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrowserEvalParams {
    pub expression: String,
    pub session_id: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowserTabsParams {
    /// `list` (default), `new`, `switch`, or `close`.
    pub action: Option<String>,
    pub session_id: Option<String>,
    pub url: Option<String>,
    pub index: Option<usize>,
    pub url_contains: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowserConsoleParams {
    pub session_id: Option<String>,
    #[serde(default)]
    pub drain: bool,
    pub max_entries: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BrowserTransferParams {
    /// `upload` or `downloads`.
    pub action: String,
    pub session_id: Option<String>,
    /// File input `@eN` ref or CSS selector (for `upload`).
    pub target: Option<String>,
    /// Local file paths to upload (for `upload`).
    pub files: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct BrowserPerformanceParams {
    pub session_id: Option<String>,
    pub sample_ms: Option<u64>,
}

pub fn register(registry: &mut ToolRegistry, mgr: Arc<BrowserManager>) {
    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_open",
        "Open a URL in system Edge/Chrome via direct CDP (auto-launches session inside Job Object).",
        destructive_ann(),
        move |ctx: ToolContext, p: BrowserOpenParams| {
            let mgr = Arc::clone(&m);
            async move {
                let cfg = ctx.config_snapshot();
                let id = sess_id(p.session_id.as_deref());
                let opts = OpenSessionOptions {
                    headless: p.headless,
                    width: p.width.unwrap_or(1280).clamp(320, 3840),
                    height: p.height.unwrap_or(800).clamp(240, 2160),
                    device_scale_factor: p.device_scale_factor.unwrap_or(1.0).clamp(0.5, 4.0),
                    is_mobile: p.is_mobile,
                    has_touch: p.has_touch,
                    idle_timeout_secs: p
                        .idle_timeout_seconds
                        .unwrap_or(cfg.browser_idle_timeout_secs),
                    profile_dir: p.profile_dir.map(PathBuf::from),
                    download_dir: ctx.paths.root.join("downloads"),
                };
                let sess_arc = mgr.get_or_launch(&id, opts).await?;
                let mut sess = sess_arc.lock().await;
                sess.touch();
                sess.active_page
                    .goto(p.url.as_str())
                    .await
                    .with_context(|| format!("failed navigating to {}", p.url))?;
                let title = sess
                    .active_page
                    .get_title()
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                let current_url = sess
                    .active_page
                    .url()
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| p.url.clone());
                json_ok(&json!({
                    "session_id": id,
                    "url": current_url,
                    "title": title,
                    "browser_exe": sess.launched.exe_path.display().to_string(),
                    "pid": sess.launched.pid,
                    "is_temp_profile": sess.launched.is_temp_profile,
                    "user_data_dir": sess.launched.user_data_dir.display().to_string(),
                }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_close",
        "Close a CDP browser session (or all) and delete its temporary --user-data-dir cache.",
        destructive_ann(),
        move |_ctx, p: BrowserCloseParams| {
            let mgr = Arc::clone(&m);
            async move {
                if p.all {
                    let count = mgr.close_all().await;
                    return json_ok(&json!({ "closed_all": true, "closed_count": count }));
                }
                let id = sess_id(p.session_id.as_deref());
                let cleaned = mgr.close_session(&id).await;
                json_ok(&json!({
                    "session_id": id,
                    "closed": true,
                    "temp_profile_cleaned": cleaned.map(|p| p.display().to_string()),
                }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_sessions",
        "List active CDP browser sessions.",
        read_only_ann(),
        move |_ctx, _p: BrowserSessionsParams| {
            let mgr = Arc::clone(&m);
            async move {
                let sessions = mgr.list_summaries().await;
                json_ok(&json!({ "count": sessions.len(), "sessions": sessions }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_snapshot",
        "Capture the page's Accessibility Tree with compact @e1..@eN refs (capped at max_nodes) and optional JPEG/PNG screenshot.",
        read_only_ann(),
        move |ctx: ToolContext, p: BrowserSnapshotParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'. Call browser_open first."))?;
                let mut sess = sess_arc.lock().await;
                sess.touch();
                let cfg = ctx.config_snapshot();
                let max_nodes = p.max_nodes.unwrap_or(cfg.browser_ax_max_nodes);
                let (ax_index, ax_text, count, truncated) =
                    capture_ax_tree(&sess.active_page, max_nodes).await?;
                sess.ax_index = ax_index;

                let url = sess.active_page.url().await.ok().flatten().unwrap_or_default();
                let title = sess
                    .active_page
                    .get_title()
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();

                let header = format!(
                    "Page: {title} ({url})\nSession: {id} | AX refs: {count}{} | max_nodes: {max_nodes}\n\n{ax_text}",
                    if truncated { " (truncated)" } else { "" }
                );

                if !p.include_screenshot {
                    return Ok(CallToolResult::success(vec![ContentBlock::text(header)]));
                }

                let fmt = p.format.as_deref().unwrap_or("jpeg").to_ascii_lowercase();
                let (shot_bytes, mime, ext) = if fmt == "png" {
                    let b = sess
                        .active_page
                        .screenshot(
                            CaptureScreenshotParams::builder()
                                .format(CaptureScreenshotFormat::Png)
                                .capture_beyond_viewport(p.full_page)
                                .build(),
                        )
                        .await?;
                    (b, "image/png", "png")
                } else {
                    let quality = p.jpeg_quality.unwrap_or(cfg.browser_jpeg_quality).clamp(40, 95);
                    let raw = sess
                        .active_page
                        .screenshot(
                            CaptureScreenshotParams::builder()
                                .format(CaptureScreenshotFormat::Jpeg)
                                .quality(i64::from(quality))
                                .capture_beyond_viewport(p.full_page)
                                .build(),
                        )
                        .await?;
                    // Ensure JPEG bytes are valid if CDP ignores quality.
                    let final_bytes = if raw.starts_with(&[0xFF, 0xD8]) {
                        raw
                    } else {
                        let img = image::load_from_memory(&raw)?;
                        let rgb = img.to_rgb8();
                        let mut out = Vec::new();
                        JpegEncoder::new_with_quality(&mut out, quality).encode_image(&rgb)?;
                        out
                    };
                    (final_bytes, "image/jpeg", "jpg")
                };

                fs::create_dir_all(&ctx.paths.captures_dir)?;
                let cap_path = ctx
                    .paths
                    .captures_dir
                    .join(format!("browser_{}.{ext}", Utc::now().format("%Y%m%d_%H%M%S_%3f")));
                fs::write(&cap_path, &shot_bytes)?;

                let mut blocks = vec![ContentBlock::text(format!(
                    "{header}\n\nScreenshot: {} ({mime}, {} bytes)",
                    cap_path.display(),
                    shot_bytes.len()
                ))];
                if let Some(base) = resolve_public_base_url(&ctx.paths, &cfg)
                    && let Ok(vtok) = ctx.vision.put(shot_bytes.clone(), mime, None)
                {
                    let mut res = Resource::new(
                        format!("{base}/_vision/{vtok}"),
                        cap_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("browser.jpg"),
                    );
                    res.mime_type = Some(mime.to_string());
                    res.size = Some(shot_bytes.len() as u64);
                    blocks.push(ContentBlock::resource_link(res));
                }
                // Include inline image if compact enough (<= 192 KiB), otherwise downscale JPEG preview.
                let inline = if shot_bytes.len() <= 192 * 1024 {
                    (shot_bytes, mime)
                } else if let Ok(img) = image::load_from_memory_with_format(
                    &shot_bytes,
                    if ext == "png" {
                        ImageFormat::Png
                    } else {
                        ImageFormat::Jpeg
                    },
                ) {
                    let resized = img.resize(960, 720, image::imageops::FilterType::Triangle).to_rgb8();
                    let mut buf = Vec::new();
                    let _ = JpegEncoder::new_with_quality(&mut buf, 62).encode_image(&resized);
                    (buf, "image/jpeg")
                } else {
                    (shot_bytes, mime)
                };
                blocks.push(ContentBlock::image(BASE64_STD.encode(&inline.0), inline.1));
                Ok(CallToolResult::success(blocks))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_click",
        "Click an @eN AX-Tree ref (or CSS selector) after 5-check actionability auto-wait.",
        destructive_ann(),
        move |_ctx, p: BrowserClickParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'"))?;
                let mut sess = sess_arc.lock().await;
                sess.touch();
                let pt = wait_until_actionable(
                    &sess.active_page,
                    &sess.ax_index,
                    &p.target,
                    p.timeout_ms.unwrap_or(8_000),
                )
                .await?;
                dispatch_mouse_click(
                    &sess.active_page,
                    pt.x,
                    pt.y,
                    p.button.as_deref().unwrap_or("left"),
                    p.click_count.unwrap_or(1),
                )
                .await?;
                json_ok(&json!({
                    "ok": true,
                    "target": p.target,
                    "tag": pt.tag,
                    "x": pt.x,
                    "y": pt.y,
                }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_type",
        "Interact with an @eN ref (or CSS selector) after actionability auto-wait (`fill`, `type`, `press`, `select`, `hover`).",
        destructive_ann(),
        move |_ctx, p: BrowserTypeParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'"))?;
                let mut sess = sess_arc.lock().await;
                sess.touch();
                let pt = wait_until_actionable(
                    &sess.active_page,
                    &sess.ax_index,
                    &p.target,
                    p.timeout_ms.unwrap_or(8_000),
                )
                .await?;
                let action = p.action.as_deref().unwrap_or("fill").to_ascii_lowercase();
                match action.as_str() {
                    "hover" => {
                        sess.active_page
                            .execute(
                                DispatchMouseEventParams::builder()
                                    .r#type(DispatchMouseEventType::MouseMoved)
                                    .x(pt.x)
                                    .y(pt.y)
                                    .build()
                                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                            )
                            .await?;
                    }
                    "fill" => {
                        let val = p.value.unwrap_or_default();
                        let _ = call_on_object(
                            &sess.active_page,
                            pt.object_id,
                            r#"function(v) {
                                this.focus();
                                if ('value' in this) {
                                  const proto = this.tagName === 'TEXTAREA'
                                    ? HTMLTextAreaElement.prototype
                                    : HTMLInputElement.prototype;
                                  const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
                                  if (setter) setter.call(this, v); else this.value = v;
                                } else if (this.isContentEditable) {
                                  this.textContent = v;
                                }
                                this.dispatchEvent(new Event('input', { bubbles: true }));
                                this.dispatchEvent(new Event('change', { bubbles: true }));
                                return true;
                            }"#,
                            vec![json!(val)],
                        )
                        .await?;
                    }
                    "type" => {
                        let val = p.value.unwrap_or_default();
                        let _ = call_on_object(
                            &sess.active_page,
                            pt.object_id,
                            "function() { this.focus(); return true; }",
                            vec![],
                        )
                        .await?;
                        sess.active_page
                            .execute(InsertTextParams::new(val))
                            .await?;
                    }
                    "press" => {
                        let key_name = p.value.as_deref().unwrap_or("Enter");
                        let (key, code, vk) = key_info(key_name);
                        let _ = call_on_object(
                            &sess.active_page,
                            pt.object_id,
                            "function() { this.focus(); return true; }",
                            vec![],
                        )
                        .await?;
                        sess.active_page
                            .execute(
                                DispatchKeyEventParams::builder()
                                    .r#type(DispatchKeyEventType::KeyDown)
                                    .key(key)
                                    .code(code)
                                    .windows_virtual_key_code(vk)
                                    .build()
                                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                            )
                            .await?;
                        sess.active_page
                            .execute(
                                DispatchKeyEventParams::builder()
                                    .r#type(DispatchKeyEventType::KeyUp)
                                    .key(key)
                                    .code(code)
                                    .windows_virtual_key_code(vk)
                                    .build()
                                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                            )
                            .await?;
                    }
                    "select" => {
                        let val = p.value.unwrap_or_default();
                        let ok = call_on_object(
                            &sess.active_page,
                            pt.object_id,
                            r#"function(targetVal) {
                                if (this.tagName !== 'SELECT') return false;
                                for (const opt of this.options) {
                                  if (opt.value === targetVal || opt.text.trim() === targetVal) {
                                    this.value = opt.value;
                                    this.dispatchEvent(new Event('input', { bubbles: true }));
                                    this.dispatchEvent(new Event('change', { bubbles: true }));
                                    return true;
                                  }
                                }
                                return false;
                            }"#,
                            vec![json!(val)],
                        )
                        .await?;
                        if ok != json!(true) {
                            bail!("Option '{val}' not found in select element '{}'", p.target);
                        }
                    }
                    other => bail!("Unsupported browser_type action '{other}'"),
                }
                json_ok(&json!({ "ok": true, "target": p.target, "action": action }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_wait",
        "Wait for an @eN/CSS target (`visible`/`present`/`gone`), URL substring, or page text substring.",
        read_only_ann(),
        move |_ctx, p: BrowserWaitParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'"))?;
                let sess = sess_arc.lock().await;
                let timeout_ms = p.timeout_ms.unwrap_or(8_000).clamp(100, 30_000);
                let deadline = Instant::now() + Duration::from_millis(timeout_ms);

                if let Some(ref target) = p.target {
                    let state = p.state.as_deref().unwrap_or("visible");
                    if state.eq_ignore_ascii_case("visible") {
                        let _ =
                            wait_until_actionable(&sess.active_page, &sess.ax_index, target, timeout_ms)
                                .await?;
                        return json_ok(&json!({ "matched": true, "target": target, "state": state }));
                    }
                    let want_gone = state.eq_ignore_ascii_case("gone");
                    loop {
                        let exists = crate::actionability::resolve_target_object(
                            &sess.active_page,
                            &sess.ax_index,
                            target,
                        )
                        .await
                        .is_ok();
                        if exists != want_gone {
                            return json_ok(&json!({ "matched": true, "target": target, "state": state }));
                        }
                        if Instant::now() >= deadline {
                            return json_ok(&json!({ "matched": false, "timed_out": true }));
                        }
                        tokio::time::sleep(Duration::from_millis(120)).await;
                    }
                }

                loop {
                    let mut ok = true;
                    if let Some(ref u) = p.url_contains {
                        let cur = sess.active_page.url().await.ok().flatten().unwrap_or_default();
                        ok &= cur.contains(u);
                    }
                    if ok && let Some(ref txt) = p.text_contains {
                        let res = sess
                            .active_page
                            .execute(
                                EvaluateParams::builder()
                                    .expression("document.body ? document.body.innerText : ''")
                                    .return_by_value(true)
                                    .build()
                                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                            )
                            .await?;
                        let body = res
                            .result
                            .result
                            .value
                            .and_then(|v| v.as_str().map(ToString::to_string))
                            .unwrap_or_default();
                        ok &= body.contains(txt);
                    }
                    if ok {
                        return json_ok(&json!({ "matched": true }));
                    }
                    if Instant::now() >= deadline {
                        return json_ok(&json!({ "matched": false, "timed_out": true }));
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_eval",
        "Evaluate a JavaScript expression on the active page and return its JSON value.",
        destructive_ann(),
        move |_ctx, p: BrowserEvalParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'"))?;
                let mut sess = sess_arc.lock().await;
                sess.touch();
                let resp = sess
                    .active_page
                    .execute(
                        EvaluateParams::builder()
                            .expression(p.expression)
                            .await_promise(true)
                            .return_by_value(true)
                            .build()
                            .map_err(|e| anyhow::anyhow!("{e}"))?,
                    )
                    .await?;
                if let Some(exc) = resp.result.exception_details {
                    bail!("JS error: {}", exc.text);
                }
                json_ok(&json!({ "value": resp.result.result.value }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_tabs",
        "Manage tabs inside a browser session (`list`, `new`, `switch`, `close`).",
        destructive_ann(),
        move |_ctx, p: BrowserTabsParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'"))?;
                let mut sess = sess_arc.lock().await;
                sess.touch();
                let action = p.action.as_deref().unwrap_or("list").to_ascii_lowercase();
                match action.as_str() {
                    "list" => {
                        let pages = sess.browser.pages().await?;
                        let mut tabs = Vec::new();
                        for (idx, pg) in pages.iter().enumerate() {
                            tabs.push(json!({
                                "index": idx,
                                "url": pg.url().await.ok().flatten().unwrap_or_default(),
                                "title": pg.get_title().await.ok().flatten().unwrap_or_default(),
                            }));
                        }
                        json_ok(&json!({ "count": tabs.len(), "tabs": tabs }))
                    }
                    "new" => {
                        let url = p.url.unwrap_or_else(|| "about:blank".to_string());
                        let new_pg = sess.browser.new_page(url.as_str()).await?;
                        sess.active_page = new_pg;
                        sess.ax_index = Default::default();
                        json_ok(&json!({ "ok": true, "url": url }))
                    }
                    "switch" => {
                        let pages = sess.browser.pages().await?;
                        let target = if let Some(idx) = p.index {
                            pages.get(idx).cloned()
                        } else if let Some(ref needle) = p.url_contains {
                            let mut found = None;
                            for pg in pages {
                                if pg
                                    .url()
                                    .await
                                    .ok()
                                    .flatten()
                                    .unwrap_or_default()
                                    .contains(needle)
                                {
                                    found = Some(pg);
                                    break;
                                }
                            }
                            found
                        } else {
                            None
                        };
                        let pg = target.context("Target tab not found")?;
                        pg.bring_to_front().await?;
                        sess.active_page = pg;
                        sess.ax_index = Default::default();
                        json_ok(&json!({ "ok": true }))
                    }
                    "close" => {
                        let pages = sess.browser.pages().await?;
                        let target = if let Some(idx) = p.index {
                            pages.get(idx).cloned()
                        } else {
                            Some(sess.active_page.clone())
                        };
                        if let Some(pg) = target {
                            let _ = pg.close().await;
                        }
                        if let Ok(rem) = sess.browser.pages().await
                            && let Some(first) = rem.into_iter().next()
                        {
                            sess.active_page = first;
                        }
                        json_ok(&json!({ "ok": true }))
                    }
                    other => bail!("Unsupported browser_tabs action '{other}'"),
                }
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_console",
        "Read captured console messages and JS exceptions from the active browser session.",
        read_only_ann(),
        move |_ctx, p: BrowserConsoleParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'"))?;
                let sess = sess_arc.lock().await;
                let max = p.max_entries.unwrap_or(50).clamp(1, 300);
                let entries: Vec<Value> = {
                    let mut q = sess
                        .console_logs
                        .lock()
                        .map_err(|_| anyhow::anyhow!("console log lock poisoned"))?;
                    if p.drain {
                        q.drain(..).collect()
                    } else {
                        q.iter().cloned().collect()
                    }
                };
                let start = entries.len().saturating_sub(max);
                json_ok(&json!({ "count": entries.len() - start, "entries": &entries[start..] }))
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_transfer",
        "Upload files to an `<input type=\"file\">` (`action='upload'`) or list downloaded files (`action='downloads'`).",
        destructive_ann(),
        move |_ctx, p: BrowserTransferParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'"))?;
                let sess = sess_arc.lock().await;
                match p.action.to_ascii_lowercase().as_str() {
                    "upload" => {
                        let target = p.target.context("upload requires 'target'")?;
                        let files = p.files.context("upload requires 'files'")?;
                        let obj_id = crate::actionability::resolve_target_object(
                            &sess.active_page,
                            &sess.ax_index,
                            &target,
                        )
                        .await?;
                        sess.active_page
                            .execute(
                                SetFileInputFilesParams::builder()
                                    .files(files.clone())
                                    .object_id(obj_id)
                                    .build()
                                    .map_err(|e| anyhow::anyhow!("{e}"))?,
                            )
                            .await?;
                        json_ok(&json!({ "ok": true, "uploaded": files }))
                    }
                    "downloads" => {
                        let mut list = Vec::new();
                        if sess.download_dir.is_dir() {
                            for entry in fs::read_dir(&sess.download_dir)? {
                                let entry = entry?;
                                let meta = entry.metadata().ok();
                                list.push(json!({
                                    "name": entry.file_name().to_string_lossy(),
                                    "path": entry.path().display().to_string(),
                                    "size_bytes": meta.map(|m| m.len()).unwrap_or(0),
                                }));
                            }
                        }
                        json_ok(&json!({
                            "download_dir": Path::new(&sess.download_dir).display().to_string(),
                            "files": list,
                        }))
                    }
                    other => bail!("Unsupported browser_transfer action '{other}'"),
                }
            }
        },
    );

    let m = Arc::clone(&mgr);
    registry.register_async(
        ToolGroup::Browser,
        "browser_performance",
        "Measure real page FPS, p50/p95/max frame time, DOM node count, JS heap, and WebGL renderer.",
        read_only_ann(),
        move |_ctx, p: BrowserPerformanceParams| {
            let mgr = Arc::clone(&m);
            async move {
                let id = sess_id(p.session_id.as_deref());
                let sess_arc = mgr
                    .get_session(&id)
                    .await
                    .with_context(|| format!("No active browser session '{id}'"))?;
                let mut sess = sess_arc.lock().await;
                sess.touch();
                let sample_ms = p.sample_ms.unwrap_or(400).clamp(100, 3_000);
                let js = format!(
                    r#"(async () => {{
                      const deltas = [];
                      let last = performance.now();
                      const end = last + {sample_ms};
                      await new Promise(resolve => {{
                        function step(now) {{
                          deltas.push(now - last);
                          last = now;
                          if (now >= end) return resolve();
                          requestAnimationFrame(step);
                        }}
                        requestAnimationFrame(step);
                      }});
                      deltas.sort((a, b) => a - b);
                      const pct = p => deltas.length ? deltas[Math.min(deltas.length - 1, Math.floor(p * deltas.length))] : 0;
                      const avg = deltas.length ? deltas.reduce((s, v) => s + v, 0) / deltas.length : 0;
                      let webgl = null;
                      try {{
                        const c = document.createElement('canvas');
                        const gl = c.getContext('webgl') || c.getContext('experimental-webgl');
                        if (gl) {{
                          const ext = gl.getExtension('WEBGL_debug_renderer_info');
                          webgl = ext ? gl.getParameter(ext.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER);
                        }}
                      }} catch (_) {{}}
                      const mem = performance.memory ? {{
                        used_mb: +(performance.memory.usedJSHeapSize / 1048576).toFixed(2),
                        total_mb: +(performance.memory.totalJSHeapSize / 1048576).toFixed(2),
                      }} : null;
                      return {{
                        frames: deltas.length,
                        fps: avg > 0 ? +(1000 / avg).toFixed(1) : 0,
                        p50_ms: +pct(0.5).toFixed(2),
                        p95_ms: +pct(0.95).toFixed(2),
                        max_ms: deltas.length ? +deltas[deltas.length - 1].toFixed(2) : 0,
                        dom_nodes: document.getElementsByTagName('*').length,
                        js_heap: mem,
                        webgl_renderer: webgl,
                      }};
                    }})()"#
                );
                let resp = sess
                    .active_page
                    .execute(
                        EvaluateParams::builder()
                            .expression(js)
                            .await_promise(true)
                            .return_by_value(true)
                            .build()
                            .map_err(|e| anyhow::anyhow!("{e}"))?,
                    )
                    .await?;
                json_ok(&resp.result.result.value.unwrap_or(json!({})))
            }
        },
    );
}
