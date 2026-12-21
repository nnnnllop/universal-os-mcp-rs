//! Screen capture (`xcap`), budgeted inline/link vision transport, capture listing, and pixel-diff.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use chrono::Utc;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageFormat, Rgba, RgbaImage};
use mcp_core::config::{ToolGroup, resolve_public_base_url};
use mcp_core::registry::{ToolContext, ToolRegistry, json_ok, read_only_ann};
use rmcp::model::{CallToolResult, ContentBlock, Resource};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::dpi::ensure_dpi_awareness;

fn encode_jpeg(img: &DynamicImage, quality: u8) -> Result<Vec<u8>> {
    let rgb = img.to_rgb8();
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality.clamp(35, 95));
    enc.encode_image(&rgb)?;
    Ok(buf)
}

fn encode_inline_preview(
    img: &DynamicImage,
    budget_bytes: usize,
    for_text: bool,
) -> Result<(Vec<u8>, &'static str, u32, u32)> {
    let mut current = if for_text {
        img.adjust_contrast(12.0)
    } else {
        img.clone()
    };
    for &max_side in &[1600u32, 1280, 1024, 800, 640, 480] {
        let (w, h) = current.dimensions();
        if w.max(h) > max_side {
            current = current.resize(max_side, max_side, FilterType::Triangle);
        }
        for &q in &[85u8, 72, 58, 45] {
            let bytes = encode_jpeg(&current, q)?;
            if bytes.len() <= budget_bytes {
                let (rw, rh) = current.dimensions();
                return Ok((bytes, "image/jpeg", rw, rh));
            }
        }
    }
    let bytes = encode_jpeg(&current, 40)?;
    let (rw, rh) = current.dimensions();
    Ok((bytes, "image/jpeg", rw, rh))
}

fn encode_link_payload(img: &DynamicImage) -> Result<(Vec<u8>, &'static str)> {
    let (w, h) = img.dimensions();
    if w * h <= 2_500_000 {
        let mut buf = Cursor::new(Vec::new());
        img.write_to(&mut buf, ImageFormat::Png)?;
        let raw = buf.into_inner();
        if raw.len() <= 8 * 1024 * 1024 {
            return Ok((raw, "image/png"));
        }
    }
    Ok((encode_jpeg(img, 92)?, "image/jpeg"))
}

fn resolve_image_path(ctx: &ToolContext, path_or_name: &str) -> PathBuf {
    let p = Path::new(path_or_name);
    if p.is_absolute() || p.exists() {
        return p.to_path_buf();
    }
    let in_caps = ctx.paths.captures_dir.join(path_or_name);
    if in_caps.exists() {
        return in_caps;
    }
    p.to_path_buf()
}

fn build_vision_result(
    ctx: &ToolContext,
    source_label: &str,
    img: &DynamicImage,
    response_mode: &str,
    inline_max_kb: usize,
    for_text: bool,
) -> Result<CallToolResult> {
    let mode = response_mode.trim().to_ascii_lowercase();
    if !matches!(mode.as_str(), "auto" | "inline" | "link") {
        bail!("response_mode must be 'auto', 'inline', or 'link'");
    }
    let budget = inline_max_kb.clamp(16, 512) * 1024;
    let cfg = ctx.config_snapshot();
    let public_base = resolve_public_base_url(&ctx.paths, &cfg);

    let mut content = Vec::new();
    let mut link_status = "no".to_string();

    if mode == "link" {
        let Some(base) = public_base else {
            return Ok(CallToolResult::error(vec![ContentBlock::text(
                "Error: response_mode='link' requires an active HTTPS tunnel or MCP_VISION_PUBLIC_BASE_URL.",
            )]));
        };
        let (bytes, mime) = encode_link_payload(img)?;
        let len = bytes.len();
        let token = ctx.vision.put(bytes, mime, None)?;
        let mut res = Resource::new(
            format!("{base}/_vision/{token}"),
            Path::new(source_label)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("image"),
        );
        res.mime_type = Some(mime.to_string());
        res.size = Some(len as u64);
        res.title = Some("Temporary vision image".to_string());
        content.push(ContentBlock::resource_link(res));
        link_status = format!("yes ({len} bytes)");
    } else if mode == "auto" {
        if let Some(base) = public_base {
            let (bytes, mime) = encode_link_payload(img)?;
            let len = bytes.len();
            let token = ctx.vision.put(bytes, mime, None)?;
            let mut res = Resource::new(
                format!("{base}/_vision/{token}"),
                Path::new(source_label)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("image"),
            );
            res.mime_type = Some(mime.to_string());
            res.size = Some(len as u64);
            res.title = Some("Temporary vision image".to_string());
            content.push(ContentBlock::resource_link(res));
            link_status = format!("yes ({len} bytes)");
        } else {
            link_status = "disabled(no public HTTPS URL)".to_string();
        }
    }

    let mut preview_status = "none".to_string();
    if mode == "auto" || mode == "inline" {
        let (bytes, mime, pw, ph) = encode_inline_preview(img, budget, for_text)?;
        preview_status = format!("{pw}x{ph} {mime}, {} bytes", bytes.len());
        content.push(ContentBlock::image(BASE64_STD.encode(&bytes), mime));
    }

    let meta = format!(
        "Path: {source_label}\nResolution: {}x{}\nTransport: {mode}; inline preview: {preview_status}; budget: {budget} bytes; full-quality link: {link_status}.",
        img.width(),
        img.height()
    );
    content.insert(0, ContentBlock::text(meta));
    Ok(CallToolResult::success(content))
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct CaptureScreenParams {
    /// Optional output PNG filename under captures directory.
    pub filename: Option<String>,
    /// Optional 0-based monitor index (defaults to primary monitor).
    pub monitor_index: Option<usize>,
    /// Optional crop region (provide all four together).
    pub x: Option<u32>,
    pub y: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Include inline/link image payload (default true).
    #[serde(default = "default_true")]
    pub include_image: bool,
    /// `auto` (default), `inline`, or `link`.
    pub response_mode: Option<String>,
    pub inline_max_kb: Option<usize>,
    #[serde(default)]
    pub for_text: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ViewImageParams {
    /// File path OR capture basename inside captures directory.
    pub path: String,
    pub x: Option<u32>,
    pub y: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub response_mode: Option<String>,
    pub inline_max_kb: Option<usize>,
    #[serde(default)]
    pub for_text: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListCapturesParams {
    pub max_items: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CompareCapturesParams {
    pub before: String,
    pub after: String,
    /// Per-channel RGB diff threshold (default 15).
    pub threshold: Option<u8>,
    /// Optional filename to save a highlighted diff PNG inside captures dir.
    pub save_diff_filename: Option<String>,
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::WinUi,
        "capture_screen",
        "Capture a monitor via xcap (DXGI/GDI), save PNG to captures dir, and optionally return bounded inline preview + /_vision link.",
        read_only_ann(),
        |ctx: ToolContext, p: CaptureScreenParams| {
            ensure_dpi_awareness();
            fs::create_dir_all(&ctx.paths.captures_dir)?;
            let monitors = xcap::Monitor::all().context("xcap::Monitor::all failed")?;
            if monitors.is_empty() {
                bail!("No monitors detected for capture_screen");
            }
            let monitor = if let Some(idx) = p.monitor_index {
                monitors
                    .get(idx)
                    .with_context(|| format!("Monitor index {idx} out of range ({})", monitors.len()))?
            } else {
                monitors
                    .iter()
                    .find(|m| m.is_primary().unwrap_or(false))
                    .unwrap_or(&monitors[0])
            };
            let raw_img = monitor
                .capture_image()
                .context("xcap capture_image failed")?;
            let (w, h) = (raw_img.width(), raw_img.height());
            let rgba = RgbaImage::from_raw(w, h, raw_img.into_raw())
                .context("failed to convert captured RGBA buffer")?;
            let mut img = DynamicImage::ImageRgba8(rgba);
            if let (Some(x), Some(y), Some(cw), Some(ch)) = (p.x, p.y, p.width, p.height) {
                img = img.crop_imm(x, y, cw.max(1), ch.max(1));
            }
            let fname = p.filename.unwrap_or_else(|| {
                format!("capture_{}.png", Utc::now().format("%Y%m%d_%H%M%S_%3f"))
            });
            let out_path = ctx.paths.captures_dir.join(&fname);
            img.save(&out_path)
                .with_context(|| format!("failed to save {}", out_path.display()))?;

            if !p.include_image {
                return json_ok(&json!({
                    "path": out_path.display().to_string(),
                    "width": img.width(),
                    "height": img.height(),
                    "size_bytes": fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0),
                }));
            }
            build_vision_result(
                &ctx,
                &out_path.display().to_string(),
                &img,
                p.response_mode.as_deref().unwrap_or("auto"),
                p.inline_max_kb.unwrap_or(48),
                p.for_text,
            )
        },
    );

    registry.register_sync(
        ToolGroup::WinUi,
        "view_image",
        "View any image file or saved capture with bounded inline preview and optional HTTPS /_vision link.",
        read_only_ann(),
        |ctx: ToolContext, p: ViewImageParams| {
            let full = resolve_image_path(&ctx, &p.path);
            let mut img = image::open(&full)
                .with_context(|| format!("failed to open image {}", full.display()))?;
            if let (Some(x), Some(y), Some(w), Some(h)) = (p.x, p.y, p.width, p.height) {
                img = img.crop_imm(x, y, w.max(1), h.max(1));
            }
            build_vision_result(
                &ctx,
                &full.display().to_string(),
                &img,
                p.response_mode.as_deref().unwrap_or("auto"),
                p.inline_max_kb.unwrap_or(48),
                p.for_text,
            )
        },
    );

    registry.register_sync(
        ToolGroup::WinUi,
        "list_captures",
        "List saved screenshot files in the captures directory sorted newest-first.",
        read_only_ann(),
        |ctx: ToolContext, p: ListCapturesParams| {
            fs::create_dir_all(&ctx.paths.captures_dir)?;
            let mut entries = Vec::new();
            for item in fs::read_dir(&ctx.paths.captures_dir)? {
                let item = item?;
                let path = item.path();
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
                    continue;
                }
                let meta = item.metadata().ok();
                let mtime = meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                entries.push((
                    mtime,
                    json!({
                        "name": item.file_name().to_string_lossy(),
                        "path": path.display().to_string(),
                        "size_bytes": meta.map(|m| m.len()).unwrap_or(0),
                        "mtime_unix": mtime,
                    }),
                ));
            }
            entries.sort_by_key(|e| std::cmp::Reverse(e.0));
            let limit = p.max_items.unwrap_or(50).clamp(1, 500);
            let out: Vec<_> = entries.into_iter().take(limit).map(|(_, v)| v).collect();
            json_ok(&json!({
                "dir": ctx.paths.captures_dir.display().to_string(),
                "count": out.len(),
                "captures": out,
            }))
        },
    );

    registry.register_sync(
        ToolGroup::WinUi,
        "compare_captures",
        "Compute pixel-diff between two images/captures (% changed, SIGNIFICANT_CHANGE, optional diff PNG).",
        read_only_ann(),
        |ctx: ToolContext, p: CompareCapturesParams| {
            let path_a = resolve_image_path(&ctx, &p.before);
            let path_b = resolve_image_path(&ctx, &p.after);
            let img_a = image::open(&path_a)
                .with_context(|| format!("failed to open {}", path_a.display()))?
                .to_rgba8();
            let raw_b = image::open(&path_b)
                .with_context(|| format!("failed to open {}", path_b.display()))?;
            let img_b = if raw_b.dimensions() != img_a.dimensions() {
                raw_b
                    .resize_exact(img_a.width(), img_a.height(), FilterType::Nearest)
                    .to_rgba8()
            } else {
                raw_b.to_rgba8()
            };

            let thresh = i32::from(p.threshold.unwrap_or(15));
            let (w, h) = img_a.dimensions();
            let total = u64::from(w) * u64::from(h);
            let mut changed = 0u64;
            let mut diff_img = p.save_diff_filename.as_ref().map(|_| RgbaImage::new(w, h));

            for y in 0..h {
                for x in 0..w {
                    let pa = img_a.get_pixel(x, y);
                    let pb = img_b.get_pixel(x, y);
                    let dr = (i32::from(pa[0]) - i32::from(pb[0])).abs();
                    let dg = (i32::from(pa[1]) - i32::from(pb[1])).abs();
                    let db = (i32::from(pa[2]) - i32::from(pb[2])).abs();
                    let is_diff = dr > thresh || dg > thresh || db > thresh;
                    if is_diff {
                        changed += 1;
                    }
                    if let Some(ref mut d) = diff_img {
                        if is_diff {
                            d.put_pixel(x, y, Rgba([255, 48, 48, 255]));
                        } else {
                            let lum = ((u16::from(pb[0]) + u16::from(pb[1]) + u16::from(pb[2])) / 6) as u8;
                            d.put_pixel(x, y, Rgba([lum, lum, lum, 255]));
                        }
                    }
                }
            }

            let pct = if total > 0 {
                (changed as f64 * 100.0 / total as f64 * 1000.0).round() / 1000.0
            } else {
                0.0
            };
            let diff_path = if let (Some(name), Some(dimg)) = (p.save_diff_filename, diff_img) {
                fs::create_dir_all(&ctx.paths.captures_dir)?;
                let target = ctx.paths.captures_dir.join(name);
                dimg.save(&target)?;
                Some(target.display().to_string())
            } else {
                None
            };

            json_ok(&json!({
                "total_pixels": total,
                "changed_pixels": changed,
                "percent_changed": pct,
                "significant_change": pct >= 0.5,
                "threshold": thresh,
                "diff_path": diff_path,
            }))
        },
    );
}
