use std::fs;
use std::path::Path;
use std::sync::Arc;

use image::{Rgba, RgbaImage};
use mcp_core::config::AppPaths;
use mcp_core::registry::{ToolContext, ToolRegistry};
use mcp_core::state::StateDb;
use mcp_core::tools::watchers::WatcherManager;
use mcp_core::vision_store::VisionStore;
use serde_json::{Value, json};
use win_ui::{
    VirtualDesktopMetrics, WinUiState, parse_key_chord, pixel_to_abs_virtual, register_all,
};

fn build_harness(root: &Path) -> (ToolContext, ToolRegistry) {
    let paths = AppPaths::from_root(root);
    paths.ensure_dirs().unwrap();
    let ctx = ToolContext {
        paths,
        config: Arc::new(std::sync::RwLock::new(
            mcp_core::config::AppConfig::default(),
        )),
        db: Arc::new(StateDb::open_in_memory().unwrap()),
        vision: Arc::new(VisionStore::from_mb(16, 60)),
        watchers: Arc::new(WatcherManager::new()),
        started_at: std::time::Instant::now(),
    };
    let mut reg = ToolRegistry::new();
    let state = WinUiState::new();
    register_all(&mut reg, state);
    (ctx, reg)
}

async fn call_tool(
    ctx: &ToolContext,
    reg: &ToolRegistry,
    name: &str,
    args: Value,
) -> rmcp::model::CallToolResult {
    let entry = reg
        .get(name)
        .unwrap_or_else(|| panic!("missing tool {name}"));
    (entry.handler)(ctx.clone(), args)
        .await
        .unwrap_or_else(|e| panic!("tool {name} failed: {e:#}"))
}

#[cfg(windows)]
fn render_text_png(path: &Path, text: &str) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, CreateFontW,
        DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
        HGDIOBJ, SelectObject, SetBkColor, SetTextColor,
    };

    let (w, h) = (900i32, 200i32);
    // SAFETY: Creates an in-memory 32-bit DIB section, draws text with GDI Arial, saves PNG, frees GDI objects.
    unsafe {
        let hdc = CreateCompatibleDC(None);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let hbm = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
        let old_bm = SelectObject(hdc, HGDIOBJ(hbm.0));

        // Fill white background.
        let slice = std::slice::from_raw_parts_mut(bits.cast::<u8>(), (w * h * 4) as usize);
        slice.fill(255);

        let face: Vec<u16> = "Arial\0".encode_utf16().collect();
        let hfont = CreateFontW(
            92,
            0,
            0,
            0,
            700,
            0,
            0,
            0,
            windows::Win32::Graphics::Gdi::FONT_CHARSET(0),
            windows::Win32::Graphics::Gdi::FONT_OUTPUT_PRECISION(0),
            windows::Win32::Graphics::Gdi::FONT_CLIP_PRECISION(0),
            windows::Win32::Graphics::Gdi::FONT_QUALITY(0),
            0,
            windows::core::PCWSTR(face.as_ptr()),
        );
        let old_font = SelectObject(hdc, HGDIOBJ(hfont.0));
        SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x0000_0000));
        SetBkColor(hdc, windows::Win32::Foundation::COLORREF(0x00FF_FFFF));

        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        DrawTextW(
            hdc,
            &mut wide,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        let mut img = RgbaImage::new(w as u32, h as u32);
        for y in 0..h as u32 {
            for x in 0..w as u32 {
                let idx = ((y * w as u32 + x) * 4) as usize;
                let b = slice[idx];
                let g = slice[idx + 1];
                let r = slice[idx + 2];
                img.put_pixel(x, y, Rgba([r, g, b, 255]));
            }
        }
        img.save(path).unwrap();

        SelectObject(hdc, old_font);
        let _ = DeleteObject(HGDIOBJ(hfont.0));
        SelectObject(hdc, old_bm);
        let _ = DeleteObject(HGDIOBJ(hbm.0));
        let _ = DeleteDC(hdc);
    }
}

#[test]
fn virtual_desktop_dpi_math_and_key_chords() {
    // Single 1920x1080 monitor
    let single = VirtualDesktopMetrics {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };
    assert_eq!(pixel_to_abs_virtual(0, 0, single), (0, 0));
    assert_eq!(pixel_to_abs_virtual(1919, 1079, single), (65_535, 65_535));

    // Dual monitor where secondary monitor is to the LEFT at negative X (-1920..1920)
    let dual = VirtualDesktopMetrics {
        x: -1920,
        y: 0,
        width: 3840,
        height: 1080,
    };
    assert_eq!(pixel_to_abs_virtual(-1920, 0, dual), (0, 0));
    assert_eq!(pixel_to_abs_virtual(1919, 1079, dual), (65_535, 65_535));
    let (mid_x, _) = pixel_to_abs_virtual(0, 540, dual);
    assert!(
        (32_700..=32_850).contains(&mid_x),
        "unexpected mid_x={mid_x}"
    );

    // Key chords
    assert_eq!(parse_key_chord("ctrl+c").unwrap(), vec![0x11, b'C' as u16]);
    assert_eq!(parse_key_chord("alt+f4").unwrap(), vec![0x12, 0x73]);
    assert_eq!(parse_key_chord("page_down").unwrap(), vec![0x22]);
    assert!(parse_key_chord("nonexistent_key").is_err());
}

#[tokio::test]
async fn capture_view_compare_ocr_windows_and_uia() {
    let td = tempfile::tempdir().unwrap();
    let (ctx, reg) = build_harness(td.path());

    // 1. Compare captures on synthetic images
    let img_a = td.path().join("a.png");
    let img_b = td.path().join("b.png");
    let a = RgbaImage::from_pixel(100, 100, Rgba([20, 20, 20, 255]));
    let mut b = a.clone();
    for y in 0..40 {
        for x in 0..40 {
            b.put_pixel(x, y, Rgba([240, 240, 240, 255]));
        }
    }
    a.save(&img_a).unwrap();
    b.save(&img_b).unwrap();

    let cmp_same = call_tool(
        &ctx,
        &reg,
        "compare_captures",
        json!({ "before": img_a.display().to_string(), "after": img_a.display().to_string() }),
    )
    .await;
    let same_json: Value =
        serde_json::from_str(cmp_same.content[0].as_text().unwrap().text.as_str()).unwrap();
    assert_eq!(same_json["percent_changed"], 0.0);
    assert_eq!(same_json["significant_change"], false);

    let cmp_diff = call_tool(
        &ctx,
        &reg,
        "compare_captures",
        json!({
            "before": img_a.display().to_string(),
            "after": img_b.display().to_string(),
            "save_diff_filename": "diff_test.png"
        }),
    )
    .await;
    let diff_json: Value =
        serde_json::from_str(cmp_diff.content[0].as_text().unwrap().text.as_str()).unwrap();
    assert_eq!(diff_json["significant_change"], true);
    assert!(ctx.paths.captures_dir.join("diff_test.png").exists());

    // 2. view_image(auto) graceful inline fallback when no HTTPS URL is set
    let view_inline = call_tool(
        &ctx,
        &reg,
        "view_image",
        json!({ "path": img_b.display().to_string(), "response_mode": "auto" }),
    )
    .await;
    assert_ne!(view_inline.is_error, Some(true));
    let meta = view_inline.content[0].as_text().unwrap().text.as_str();
    assert!(meta.contains("disabled(no public HTTPS URL)"), "{meta}");

    // 3. view_image(auto) with public_url.txt emits a /_vision/{token} resource_link
    fs::write(
        &ctx.paths.public_url_txt,
        "https://demo-test.trycloudflare.com\n",
    )
    .unwrap();
    let view_link = call_tool(
        &ctx,
        &reg,
        "view_image",
        json!({ "path": img_b.display().to_string(), "response_mode": "auto" }),
    )
    .await;
    assert_ne!(view_link.is_error, Some(true));
    let link_meta = view_link.content[0].as_text().unwrap().text.as_str();
    assert!(link_meta.contains("full-quality link: yes"), "{link_meta}");

    // 4. Native WinRT OCR on rendered "HELLO 123"
    #[cfg(windows)]
    {
        let ocr_path = td.path().join("ocr_sample.png");
        render_text_png(&ocr_path, "HELLO 123");
        let ocr_res = call_tool(
            &ctx,
            &reg,
            "ocr_image",
            json!({ "path": ocr_path.display().to_string(), "language": "en-US", "include_lines": true }),
        )
        .await;
        let ocr_txt = ocr_res.content[0].as_text().unwrap().text.as_str();
        assert_ne!(ocr_res.is_error, Some(true), "OCR failed: {ocr_txt}");
        let ocr_json: Value = serde_json::from_str(ocr_txt).unwrap();
        let recognized = ocr_json["text"].as_str().unwrap_or("").to_uppercase();
        assert!(
            recognized.contains("HELLO") && recognized.contains("123"),
            "unexpected OCR text: {ocr_json}"
        );

        // Unsupported language with fallback disabled must list available_languages
        let bad_entry = reg.get("ocr_image").unwrap();
        let bad_res = (bad_entry.handler)(
            ctx.clone(),
            json!({
                "path": ocr_path.display().to_string(),
                "language": "xx-INVALID-99",
                "fallback_to_profile": false
            }),
        )
        .await;
        let err_msg = match bad_res {
            Err(e) => e.to_string(),
            Ok(r) => r.content[0].as_text().unwrap().text.clone(),
        };
        assert!(
            err_msg.to_lowercase().contains("available"),
            "expected available languages in error: {err_msg}"
        );
    }

    // 5. list_windows & bounded uia_index
    let wins = call_tool(&ctx, &reg, "list_windows", json!({ "max_lines": 10 })).await;
    assert_ne!(wins.is_error, Some(true));

    let uia_res = call_tool(
        &ctx,
        &reg,
        "uia_index",
        json!({ "max_depth": 3, "max_nodes": 30, "exclude_offscreen": true }),
    )
    .await;
    if uia_res.is_error != Some(true) {
        let uj: Value =
            serde_json::from_str(uia_res.content[0].as_text().unwrap().text.as_str()).unwrap();
        assert!(uj["indexed_count"].as_u64().unwrap_or(0) <= 30, "{uj}");
    }

    // 6. list_captures sees diff_test.png
    let caps = call_tool(&ctx, &reg, "list_captures", json!({})).await;
    let cj: Value = serde_json::from_str(caps.content[0].as_text().unwrap().text.as_str()).unwrap();
    assert!(cj["count"].as_u64().unwrap_or(0) >= 1, "{cj}");
}
