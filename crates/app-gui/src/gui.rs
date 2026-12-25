//! Tauri v2 desktop shell: single-instance guard, system tray, close-to-tray,
//! clean shutdown (HTTP + tunnel-mgr + browser-cdp), and IPC commands.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use mcp_core::config::{APP_VERSION, AppConfig, AppPaths};
use mcp_core::state::AuditEntry;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, State, WindowEvent};
use tracing_subscriber::EnvFilter;
use tunnel_mgr::{TunnelLogEntry, install_cloudflared, setup_custom_domain_tunnel};

use crate::runtime::{AppRuntime, AppStatusSnapshot};
use crate::updater::{self, UpdateInfo};

struct GuiState {
    runtime: Arc<AppRuntime>,
    quitting: Arc<AtomicBool>,
    updating: Arc<AtomicBool>,
}

fn copy_to_system_clipboard(text: &str) -> Result<()> {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
        };

        const CF_UNICODETEXT: u32 = 13;
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes_len = wide.len() * std::mem::size_of::<u16>();

        // SAFETY: Standard Win32 clipboard transfer using a freshly allocated GMEM_MOVEABLE buffer.
        // Once SetClipboardData succeeds, the OS owns the handle; otherwise we close without freeing.
        unsafe {
            OpenClipboard(None).map_err(|e| anyhow::anyhow!("OpenClipboard failed: {e}"))?;
            let result = (|| -> Result<()> {
                EmptyClipboard().map_err(|e| anyhow::anyhow!("EmptyClipboard failed: {e}"))?;
                let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes_len)
                    .map_err(|e| anyhow::anyhow!("GlobalAlloc failed: {e}"))?;
                let ptr = GlobalLock(hmem) as *mut u16;
                if ptr.is_null() {
                    anyhow::bail!("GlobalLock returned null");
                }
                std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                let _ = GlobalUnlock(hmem);
                SetClipboardData(CF_UNICODETEXT, Some(HANDLE(hmem.0)))
                    .map_err(|e| anyhow::anyhow!("SetClipboardData failed: {e}"))?;
                Ok(())
            })();
            let _ = CloseClipboard();
            result
        }
    }
    #[cfg(not(windows))]
    {
        let _ = text;
        Ok(())
    }
}

fn update_tray_tooltip(app: &AppHandle, snap: &AppStatusSnapshot) {
    let Some(tray) = app.tray_by_id("main-tray") else {
        return;
    };
    let is_ru = snap.config.language == "ru";
    let status_part = if !snap.http_running {
        if is_ru {
            "Остановлен"
        } else {
            "Stopped"
        }
    } else if !snap.public_url.is_empty() {
        if is_ru {
            "Туннель активен"
        } else {
            "Tunnel Live"
        }
    } else if is_ru {
        "Локально"
    } else {
        "Local"
    };
    let ro_part = if snap.config.read_only_mode {
        if is_ru {
            " · Только чтение"
        } else {
            " · Read-Only"
        }
    } else {
        ""
    };
    let tip = format!(
        "Universal OS MCP v{} — {status_part}{ro_part}",
        snap.version
    );
    let _ = tray.set_tooltip(Some(tip));
}

fn emit_status(app: &AppHandle, state: &GuiState) -> AppStatusSnapshot {
    let snap = state.runtime.status_snapshot();
    update_tray_tooltip(app, &snap);
    let _ = app.emit("status-updated", &snap);
    snap
}

fn restore_main_window(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

fn trigger_clean_quit(app: AppHandle) {
    let state = app.state::<GuiState>();
    if state.quitting.swap(true, Ordering::SeqCst) {
        return;
    }
    let runtime = Arc::clone(&state.runtime);
    tauri::async_runtime::spawn(async move {
        runtime.shutdown_all().await;
        app.exit(0);
    });
}

fn emit_app_log(app: &AppHandle, runtime: &AppRuntime, source: &str, line: impl Into<String>) {
    let entry = runtime.push_app_log(source, line);
    let _ = app.emit("app-log", entry);
}

#[tauri::command]
fn get_status(state: State<'_, GuiState>) -> AppStatusSnapshot {
    state.runtime.status_snapshot()
}

#[tauri::command]
async fn start_server(
    app: AppHandle,
    state: State<'_, GuiState>,
    start_tunnel: bool,
    mode_override: Option<String>,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .start_stack(start_tunnel, mode_override.as_deref())
        .await
        .map_err(|e| format!("{e:#}"))?;
    let snap = emit_status(&app, &state);
    Ok(snap)
}

#[tauri::command]
async fn stop_server(
    app: AppHandle,
    state: State<'_, GuiState>,
) -> std::result::Result<AppStatusSnapshot, String> {
    state.runtime.stop_stack().await;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn save_settings(
    app: AppHandle,
    state: State<'_, GuiState>,
    config: AppConfig,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .update_config(config)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn set_mode(
    app: AppHandle,
    state: State<'_, GuiState>,
    mode: String,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .set_mode(&mode)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn set_read_only(
    app: AppHandle,
    state: State<'_, GuiState>,
    enabled: bool,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .set_read_only(enabled)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn set_theme(
    app: AppHandle,
    state: State<'_, GuiState>,
    theme: String,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .set_theme(&theme)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn set_auth_enabled(
    app: AppHandle,
    state: State<'_, GuiState>,
    enabled: bool,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .set_auth_enabled(enabled)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn set_auth_style(
    app: AppHandle,
    state: State<'_, GuiState>,
    style: String,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .set_auth_style(&style)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn set_auth_options(
    app: AppHandle,
    state: State<'_, GuiState>,
    allow_query_token: bool,
    custom_auth_header: String,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .set_auth_options(allow_query_token, &custom_auth_header)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn create_api_key(
    app: AppHandle,
    state: State<'_, GuiState>,
    name: String,
    read_only: bool,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .create_api_key(&name, read_only)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn toggle_api_key(
    app: AppHandle,
    state: State<'_, GuiState>,
    id: String,
    enabled: bool,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .toggle_api_key(&id, enabled)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn delete_api_key(
    app: AppHandle,
    state: State<'_, GuiState>,
    id: String,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .delete_api_key(&id)
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn regenerate_auth_token(
    app: AppHandle,
    state: State<'_, GuiState>,
) -> std::result::Result<AppStatusSnapshot, String> {
    state
        .runtime
        .regenerate_auth_token()
        .map_err(|e| format!("{e:#}"))?;
    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn export_audit_log(
    state: State<'_, GuiState>,
    format: String,
) -> std::result::Result<String, String> {
    let path = state
        .runtime
        .export_audit_log(&format)
        .map_err(|e| format!("{e:#}"))?;
    Ok(path.display().to_string())
}

#[tauri::command]
fn get_logs(state: State<'_, GuiState>) -> Vec<TunnelLogEntry> {
    state.runtime.combined_logs()
}

#[tauri::command]
fn get_audit_log(
    state: State<'_, GuiState>,
    limit: Option<usize>,
) -> std::result::Result<Vec<AuditEntry>, String> {
    state
        .runtime
        .recent_audit(limit.unwrap_or(150).min(500))
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn install_cloudflared_cmd(
    app: AppHandle,
    state: State<'_, GuiState>,
) -> std::result::Result<String, String> {
    let paths = state.runtime.paths.clone();
    let app_log = app.clone();
    let exe = install_cloudflared(&paths, move |line| {
        let entry = TunnelLogEntry {
            ts: Utc::now().format("%H:%M:%S").to_string(),
            source: "setup".to_string(),
            line: line.to_string(),
        };
        let _ = app_log.emit("setup-log", entry);
    })
    .await
    .map_err(|e| format!("{e:#}"))?;

    let ready_msg = if state.runtime.is_ru() {
        format!("cloudflared готов: {}", exe.display())
    } else {
        format!("cloudflared ready: {}", exe.display())
    };
    emit_app_log(&app, &state.runtime, "setup", ready_msg);
    Ok(exe.display().to_string())
}

#[tauri::command]
async fn setup_custom_domain_cmd(
    app: AppHandle,
    state: State<'_, GuiState>,
    hostname: String,
    tunnel_name: String,
    region: String,
) -> std::result::Result<AppStatusSnapshot, String> {
    let mut cfg = state.runtime.config_snapshot();
    let paths = state.runtime.paths.clone();
    let app_log = app.clone();

    let res = setup_custom_domain_tunnel(
        &paths,
        &hostname,
        &tunnel_name,
        cfg.port,
        &region,
        None,
        move |line| {
            let entry = TunnelLogEntry {
                ts: Utc::now().format("%H:%M:%S").to_string(),
                source: "setup".to_string(),
                line: line.to_string(),
            };
            let _ = app_log.emit("setup-log", entry);
        },
    )
    .await
    .map_err(|e| format!("{e:#}"))?;

    cfg.mode = "custom".to_string();
    cfg.hostname = res.hostname;
    cfg.tunnel_name = if tunnel_name.trim().is_empty() {
        "universal-os-mcp".to_string()
    } else {
        tunnel_name.trim().to_string()
    };
    cfg.cf_region = region.trim().to_string();
    state
        .runtime
        .update_config(cfg)
        .map_err(|e| format!("{e:#}"))?;

    Ok(emit_status(&app, &state))
}

#[tauri::command]
fn open_data_dir(state: State<'_, GuiState>) -> std::result::Result<(), String> {
    let dir = &state.runtime.paths.root;
    #[cfg(windows)]
    {
        std::process::Command::new("explorer.exe")
            .arg(dir)
            .spawn()
            .map_err(|e| format!("failed to open Explorer: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
    }
    Ok(())
}

#[tauri::command]
async fn check_local_health(
    state: State<'_, GuiState>,
) -> std::result::Result<serde_json::Value, String> {
    let port = state.runtime.active_http_port();
    let url = format!("http://127.0.0.1:{port}/health");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("health check failed ({url}): {e}"))?;
    let status = resp.status().as_u16();
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("invalid JSON (HTTP {status}): {e}"))?;
    Ok(body)
}

#[tauri::command]
fn set_autostart_cmd(
    app: AppHandle,
    state: State<'_, GuiState>,
    enabled: bool,
    minimized: Option<bool>,
) -> std::result::Result<AppStatusSnapshot, String> {
    let min_flag =
        minimized.unwrap_or_else(|| state.runtime.config_snapshot().start_minimized_on_autostart);
    crate::autostart::set_autostart_enabled(enabled, min_flag).map_err(|e| format!("{e:#}"))?;
    let msg = match (state.runtime.is_ru(), enabled) {
        (true, true) => "Автозапуск с Windows включён.",
        (true, false) => "Автозапуск с Windows отключён.",
        (false, true) => "Windows sign-in autostart enabled.",
        (false, false) => "Windows sign-in autostart disabled.",
    };
    emit_app_log(&app, &state.runtime, "app", msg);
    Ok(emit_status(&app, &state))
}

fn extract_https_host(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))?;
    let authority = without_scheme.split('/').next()?;
    let host = authority.split(':').next()?.trim().to_ascii_lowercase();
    if host.is_empty() || !host.contains('.') {
        None
    } else {
        Some(host)
    }
}

async fn resolve_via_cloudflare_doh(host: &str) -> Option<IpAddr> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
        .ok()?;
    let resp = client
        .get("https://cloudflare-dns.com/dns-query")
        .query(&[("name", host), ("type", "A")])
        .header("Accept", "application/dns-json")
        .send()
        .await
        .ok()?;
    let body: serde_json::Value = resp.json().await.ok()?;
    let answers = body.get("Answer")?.as_array()?;
    for ans in answers {
        if ans.get("type").and_then(|v| v.as_u64()) == Some(1)
            && let Some(data) = ans.get("data").and_then(|v| v.as_str())
            && let Ok(ip) = data.parse::<IpAddr>()
        {
            return Some(ip);
        }
    }
    None
}

#[tauri::command]
async fn check_external_health(
    state: State<'_, GuiState>,
) -> std::result::Result<serde_json::Value, String> {
    let snap = state.runtime.status_snapshot();
    let public_url = snap.public_url.trim().trim_end_matches('/').to_string();
    if public_url.is_empty() {
        return Err("No active public tunnel URL yet.".to_string());
    }
    let Some(host) = extract_https_host(&public_url) else {
        return Err(format!("Invalid public URL: {public_url}"));
    };

    let resolved_ip = resolve_via_cloudflare_doh(&host).await;
    let mut builder = reqwest::Client::builder().timeout(Duration::from_secs(10));
    if let Some(ip) = resolved_ip {
        builder = builder.resolve(&host, SocketAddr::new(ip, 443));
    }
    let client = builder.build().map_err(|e| e.to_string())?;
    let health_url = format!("https://{host}/health");
    let resp = client
        .get(&health_url)
        .send()
        .await
        .map_err(|e| format!("external check failed ({health_url}): {e}"))?;
    let status = resp.status().as_u16();
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("HTTP {status}, invalid JSON: {e}"))?;
    Ok(serde_json::json!({
        "ok": status == 200 && body.get("ok").and_then(|v| v.as_bool()) == Some(true),
        "status": status,
        "url": health_url,
        "via_doh": resolved_ip.is_some(),
        "resolved_ip": resolved_ip.map(|ip| ip.to_string()),
        "body": body,
    }))
}

#[tauri::command]
async fn check_for_updates() -> std::result::Result<UpdateInfo, String> {
    updater::check_latest_release()
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn install_update(
    app: AppHandle,
    state: State<'_, GuiState>,
    info: UpdateInfo,
) -> std::result::Result<(), String> {
    if state.updating.swap(true, Ordering::SeqCst) {
        return Err("An update is already in progress.".to_string());
    }
    if let Err(err) = updater::ensure_install_dir_writable() {
        state.updating.store(false, Ordering::SeqCst);
        return Err(format!("{err:#}"));
    }
    let is_ru = state.runtime.is_ru();
    let paths = state.runtime.paths.clone();
    let app_prog = app.clone();

    let staged = match updater::download_and_verify_update(&paths, &info, is_ru, move |progress| {
        let _ = app_prog.emit("update-progress", progress);
    })
    .await
    {
        Ok(p) => p,
        Err(err) => {
            state.updating.store(false, Ordering::SeqCst);
            return Err(format!("{err:#}"));
        }
    };

    state.quitting.store(true, Ordering::SeqCst);
    let _ = app.emit(
        "update-progress",
        updater::UpdateProgress {
            stage: "restarting".to_string(),
            downloaded_bytes: 0,
            total_bytes: 0,
            percent: 100,
            message: if is_ru {
                "Останавливаем сервер и устанавливаем обновление..."
            } else {
                "Stopping server and installing update..."
            }
            .to_string(),
        },
    );

    // Start the script before stopping anything: it waits for this process to
    // exit, and if it cannot start the server keeps running.
    if let Err(err) = updater::spawn_windows_self_replace(&staged, &paths, false) {
        state.quitting.store(false, Ordering::SeqCst);
        state.updating.store(false, Ordering::SeqCst);
        return Err(format!("{err:#}"));
    }

    // Shorter than the script's own 25 s wait for this process.
    let _ = tokio::time::timeout(Duration::from_secs(15), state.runtime.shutdown_all()).await;

    app.exit(0);
    Ok(())
}

#[tauri::command]
fn open_url(url: String) -> std::result::Result<(), String> {
    let trimmed = url.trim();
    if !trimmed.starts_with("https://github.com/nnnnllop/universal-os-mcp-rs") {
        return Err("Refusing to open non-repository URL.".to_string());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", trimmed])
            .creation_flags(tunnel_mgr::CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| format!("failed to open browser: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        let _ = trimmed;
    }
    Ok(())
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    trigger_clean_quit(app);
}

pub fn run_gui(start_minimized: bool) -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .try_init();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            restore_main_window(app);
        }))
        .setup(move |app| {
            // BrowserManager::new spawns an idle reaper task, so build AppRuntime
            // inside Tauri's active Tokio runtime context (and only after single-instance check).
            let paths = AppPaths::default_app_paths();
            updater::cleanup_old_update_artifacts(&paths);
            let runtime =
                tauri::async_runtime::block_on(async move { AppRuntime::build(paths, None) })?;
            let quitting = Arc::new(AtomicBool::new(false));
            let updating = Arc::new(AtomicBool::new(false));

            app.manage(GuiState {
                runtime: Arc::clone(&runtime),
                quitting: Arc::clone(&quitting),
                updating,
            });

            // Forward tunnel status and log events to the WebView and keep tray tooltip in sync.
            let mut rx = runtime.tunnel.subscribe();
            let handle_evt = app.handle().clone();
            let rt_evt = Arc::clone(&runtime);
            tauri::async_runtime::spawn(async move {
                while let Ok(evt) = rx.recv().await {
                    if matches!(evt, tunnel_mgr::TunnelEvent::Status(_)) {
                        update_tray_tooltip(&handle_evt, &rt_evt.status_snapshot());
                    }
                    let _ = handle_evt.emit("tunnel-event", evt);
                }
            });

            let is_ru = runtime.is_ru();
            // System tray menu & left-click restore.
            let (show_lbl, toggle_lbl, copy_lbl, ro_lbl, quit_lbl) = if is_ru {
                (
                    "Показать окно",
                    "Запустить / Остановить сервер",
                    "Копировать /mcp",
                    "Переключить «Только чтение»",
                    "Выход",
                )
            } else {
                (
                    "Show Window",
                    "Start / Stop Server",
                    "Copy /mcp URL",
                    "Toggle Read-Only Mode",
                    "Quit",
                )
            };
            let show_i = MenuItem::with_id(app, "show", show_lbl, true, None::<&str>)?;
            let toggle_i = MenuItem::with_id(app, "toggle", toggle_lbl, true, None::<&str>)?;
            let copy_i = MenuItem::with_id(app, "copy_mcp", copy_lbl, true, None::<&str>)?;
            let ro_i = MenuItem::with_id(app, "toggle_ro", ro_lbl, true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", quit_lbl, true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &toggle_i, &copy_i, &ro_i, &quit_i])?;

            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .menu(&menu)
                .tooltip(format!("Universal OS MCP v{APP_VERSION}"))
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => restore_main_window(app),
                    "toggle" => {
                        let app_handle = app.clone();
                        let runtime = Arc::clone(&app.state::<GuiState>().runtime);
                        tauri::async_runtime::spawn(async move {
                            if runtime.is_http_running() {
                                runtime.stop_stack().await;
                            } else if let Err(err) = runtime.start_from_config().await {
                                let msg = if runtime.is_ru() {
                                    format!("Ошибка запуска: {err:#}")
                                } else {
                                    format!("Start failed: {err:#}")
                                };
                                emit_app_log(&app_handle, &runtime, "tray", msg);
                            }
                            let snap = runtime.status_snapshot();
                            update_tray_tooltip(&app_handle, &snap);
                            let _ = app_handle.emit("status-updated", &snap);
                        });
                    }
                    "copy_mcp" => {
                        let state = app.state::<GuiState>();
                        let snap = state.runtime.status_snapshot();
                        let url = snap.snippets.mcp_url;
                        if !url.is_empty() {
                            if let Err(err) = copy_to_system_clipboard(&url) {
                                emit_app_log(
                                    app,
                                    &state.runtime,
                                    "tray",
                                    format!("Clipboard copy failed: {err}"),
                                );
                            } else {
                                let msg = if state.runtime.is_ru() {
                                    format!("Ссылка /mcp скопирована из трея: {url}")
                                } else {
                                    format!("Copied /mcp URL from tray: {url}")
                                };
                                emit_app_log(app, &state.runtime, "tray", msg);
                            }
                        }
                    }
                    "toggle_ro" => {
                        let state = app.state::<GuiState>();
                        let next = !state.runtime.config_snapshot().read_only_mode;
                        if let Err(err) = state.runtime.set_read_only(next) {
                            emit_app_log(
                                app,
                                &state.runtime,
                                "tray",
                                format!("Read-Only toggle failed: {err}"),
                            );
                        } else {
                            let _ = emit_status(app, &state);
                        }
                    }
                    "quit" => trigger_clean_quit(app.clone()),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        restore_main_window(tray.app_handle());
                    }
                });

            if let Some(icon) = app.default_window_icon().cloned() {
                tray_builder = tray_builder.icon(icon);
            }
            tray_builder.build(app)?;
            update_tray_tooltip(app.handle(), &runtime.status_snapshot());

            // Show the window only on normal launches; `--minimized` starts silently in tray.
            if !start_minimized {
                restore_main_window(app.handle());
            }

            // Optional auto-start of MCP server strictly honoring persisted mode (`quick`/`custom`/`local`).
            if runtime.config_snapshot().auto_start_server {
                let app_start = app.handle().clone();
                let rt_start = Arc::clone(&runtime);
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = rt_start.start_from_config().await {
                        let msg = if rt_start.is_ru() {
                            format!("Автозапуск сервера не удался: {err:#}")
                        } else {
                            format!("Auto-start server failed: {err:#}")
                        };
                        emit_app_log(&app_start, &rt_start, "app", msg);
                    }
                    let snap = rt_start.status_snapshot();
                    update_tray_tooltip(&app_start, &snap);
                    let _ = app_start.emit("status-updated", &snap);
                });
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let state = app.state::<GuiState>();
                if state.quitting.load(Ordering::SeqCst) {
                    return;
                }
                api.prevent_close();
                if state.runtime.config_snapshot().minimize_to_tray {
                    let _ = window.hide();
                } else {
                    trigger_clean_quit(app.clone());
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            get_status,
            start_server,
            stop_server,
            save_settings,
            set_mode,
            set_read_only,
            set_theme,
            set_auth_enabled,
            set_auth_style,
            set_auth_options,
            create_api_key,
            toggle_api_key,
            delete_api_key,
            set_autostart_cmd,
            regenerate_auth_token,
            get_logs,
            get_audit_log,
            export_audit_log,
            install_cloudflared_cmd,
            setup_custom_domain_cmd,
            open_data_dir,
            open_url,
            check_local_health,
            check_external_health,
            check_for_updates,
            install_update,
            quit_app,
        ])
        .run(tauri::generate_context!())
        .map_err(|e| anyhow::anyhow!("Tauri application error: {e}"))
}
