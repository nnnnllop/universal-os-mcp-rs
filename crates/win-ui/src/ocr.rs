//! Native in-process WinRT `Windows.Media.Ocr` engine (zero PowerShell spawn).
//!
//! Supports optional `language` BCP-47 tag with fallback to `TryCreateFromUserProfileLanguages()`
//! and reports `AvailableRecognizerLanguages()` whenever a requested language is unavailable.

use std::path::Path;

use anyhow::{Context, bail};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView};
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolRegistry, json_ok, read_only_ann};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

#[cfg(windows)]
use windows::Globalization::Language;
#[cfg(windows)]
use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
#[cfg(windows)]
use windows::Media::Ocr::OcrEngine;
#[cfg(windows)]
use windows::Security::Cryptography::CryptographicBuffer;
#[cfg(windows)]
use windows::core::HSTRING;

#[cfg(windows)]
pub fn available_ocr_languages() -> Vec<String> {
    let Ok(langs) = OcrEngine::AvailableRecognizerLanguages() else {
        return Vec::new();
    };
    let count = langs.Size().unwrap_or(0);
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        if let Ok(lang) = langs.GetAt(i)
            && let Ok(tag) = lang.LanguageTag()
        {
            out.push(tag.to_string_lossy());
        }
    }
    out
}

#[cfg(not(windows))]
pub fn available_ocr_languages() -> Vec<String> {
    Vec::new()
}

fn prepare_ocr_image(img: DynamicImage, preprocess: &str) -> DynamicImage {
    let max_side = 2_400u32;
    let (w, h) = img.dimensions();
    let long = w.max(h);
    let mut out = if preprocess.eq_ignore_ascii_case("auto") && long > 0 && long < 1_000 {
        let scale = (1_600.0 / long as f32).clamp(1.0, 2.5);
        img.resize(
            ((w as f32 * scale) as u32).min(max_side),
            ((h as f32 * scale) as u32).min(max_side),
            FilterType::Lanczos3,
        )
    } else if long > max_side {
        let scale = max_side as f32 / long as f32;
        img.resize(
            ((w as f32 * scale) as u32).max(1),
            ((h as f32 * scale) as u32).max(1),
            FilterType::Lanczos3,
        )
    } else {
        img
    };

    if preprocess.eq_ignore_ascii_case("auto") {
        out = DynamicImage::ImageLuma8(out.to_luma8()).adjust_contrast(18.0);
    }
    out
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OcrImageParams {
    /// Absolute or relative path to an image file.
    pub path: String,
    /// Optional BCP-47 language tag (e.g. `ru-RU`, `en-US`, or `auto`).
    pub language: Option<String>,
    /// Fall back to user profile languages when `language` is unavailable (default true).
    #[serde(default = "default_true")]
    pub fallback_to_profile: bool,
    /// `auto` (upscale small text + contrast boost) or `none`.
    pub preprocess: Option<String>,
    pub x: Option<u32>,
    pub y: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    #[serde(default)]
    pub include_lines: bool,
}

fn default_true() -> bool {
    true
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::WinUi,
        "ocr_image",
        "Recognize text from an image natively via WinRT Windows.Media.Ocr (supports language tag, profile fallback, crops, and preprocessing).",
        read_only_ann(),
        |_ctx, p: OcrImageParams| {
            let full_path = Path::new(&p.path);
            let mut img = image::open(full_path)
                .with_context(|| format!("failed to open image {}", full_path.display()))?;
            if let (Some(x), Some(y), Some(w), Some(h)) = (p.x, p.y, p.width, p.height) {
                img = img.crop_imm(x, y, w.max(1), h.max(1));
            }
            let preprocess = p.preprocess.as_deref().unwrap_or("auto");
            let prepared = prepare_ocr_image(img, preprocess);
            let rgba = prepared.to_rgba8();
            let (w, h) = rgba.dimensions();
            let raw_bytes = rgba.into_raw();

            #[cfg(windows)]
            {
                let available = available_ocr_languages();
                let requested = p
                    .language
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));

                let mut fallback_used = false;
                let engine = if let Some(tag) = requested {
                    let lang_obj = Language::CreateLanguage(&HSTRING::from(tag)).ok();
                    let created = lang_obj
                        .as_ref()
                        .and_then(|l| OcrEngine::TryCreateFromLanguage(l).ok());
                    if let Some(eng) = created {
                        eng
                    } else if p.fallback_to_profile {
                        fallback_used = true;
                        OcrEngine::TryCreateFromUserProfileLanguages().map_err(|e| {
                            anyhow::anyhow!(
                                "OCR language '{tag}' unavailable and user-profile fallback failed ({e}). Available recognizer languages: {available:?}"
                            )
                        })?
                    } else {
                        bail!(
                            "OCR language '{tag}' is not installed. Available recognizer languages: {available:?}"
                        );
                    }
                } else {
                    match OcrEngine::TryCreateFromUserProfileLanguages() {
                        Ok(eng) => eng,
                        Err(profile_err) => {
                            if let Some(first_tag) = available.first() {
                                fallback_used = true;
                                let l = Language::CreateLanguage(&HSTRING::from(first_tag.as_str()))
                                    .with_context(|| {
                                        format!("failed to create OCR Language '{first_tag}'")
                                    })?;
                                OcrEngine::TryCreateFromLanguage(&l).map_err(|e| {
                                    anyhow::anyhow!(
                                        "TryCreateFromUserProfileLanguages failed ({profile_err}) and '{first_tag}' failed ({e}). Available recognizer languages: {available:?}"
                                    )
                                })?
                            } else {
                                bail!(
                                    "No Windows OCR recognizer languages are available ({profile_err}). Available: {available:?}"
                                );
                            }
                        }
                    }
                };

                let lang_used = engine
                    .RecognizerLanguage()
                    .and_then(|l| l.LanguageTag())
                    .map(|t| t.to_string_lossy())
                    .unwrap_or_else(|_| "unknown".to_string());

                let ibuf = CryptographicBuffer::CreateFromByteArray(&raw_bytes)
                    .context("CryptographicBuffer::CreateFromByteArray failed")?;
                let bitmap = SoftwareBitmap::CreateCopyFromBuffer(
                    &ibuf,
                    BitmapPixelFormat::Rgba8,
                    w as i32,
                    h as i32,
                )
                .context("SoftwareBitmap::CreateCopyFromBuffer failed")?;

                // Blocking wait is safe because register_sync executes inside spawn_blocking.
                let result = engine
                    .RecognizeAsync(&bitmap)
                    .context("OcrEngine::RecognizeAsync failed")?
                    .join()
                    .context("OcrEngine::RecognizeAsync wait failed")?;
                let text = result.Text()?.to_string_lossy();

                let mut out = json!({
                    "path": p.path,
                    "language_used": lang_used,
                    "fallback_used": fallback_used,
                    "available_languages": available,
                    "image_size": [w, h],
                    "text": text,
                });

                if p.include_lines {
                    let mut lines_vec = Vec::new();
                    if let Ok(lines) = result.Lines() {
                        let cnt = lines.Size().unwrap_or(0);
                        for i in 0..cnt {
                            if let Ok(line) = lines.GetAt(i)
                                && let Ok(lt) = line.Text()
                            {
                                lines_vec.push(Value::String(lt.to_string_lossy()));
                            }
                        }
                    }
                    out["line_count"] = json!(lines_vec.len());
                    out["lines"] = json!(lines_vec);
                }

                json_ok(&out)
            }
            #[cfg(not(windows))]
            {
                let _ = (w, h, raw_bytes);
                bail!("ocr_image (WinRT Windows.Media.Ocr) is Windows-only")
            }
        },
    );
}
