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

struct GuiState {
    runtime: Arc<AppRuntime>,
    quitting: Arc<AtomicBool>,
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
    let snap = state.runtime.status_snapshot();
    let _ = app.emit("status-updated", &snap);
    Ok(snap)
}

#[tauri::command]
async fn stop_server(
    app: AppHandle,
    state: State<'_, GuiState>,
) -> std::result::Result<AppStatusSnapshot, String> {
    state.runtime.stop_stack().await;
    let snap = state.runtime.status_snapshot();
    let _ = app.emit("status-updated", &snap);
    Ok(snap)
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
    let snap = state.runtime.status_snapshot();
    let _ = app.emit("status-updated", &snap);
    Ok(snap)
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
    let snap = state.runtime.status_snapshot();
    let _ = app.emit("status-updated", &snap);
    Ok(snap)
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
    let snap = state.runtime.status_snapshot();
    let _ = app.emit("status-updated", &snap);
    Ok(snap)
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

    let snap = state.runtime.status_snapshot();
    let _ = app.emit("status-updated", &snap);
    Ok(snap)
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
) -> std::result::Result<AppStatusSnapshot, String> {
    crate::autostart::set_autostart_enabled(enabled).map_err(|e| format!("{e:#}"))?;
    let msg = match (state.runtime.is_ru(), enabled) {
        (true, true) => "Автозапуск с Windows включён.",
        (true, false) => "Автозапуск с Windows отключён.",
        (false, true) => "Windows sign-in autostart enabled.",
        (false, false) => "Windows sign-in autostart disabled.",
    };
    emit_app_log(&app, &state.runtime, "app", msg);
    let snap = state.runtime.status_snapshot();
    let _ = app.emit("status-updated", &snap);
    Ok(snap)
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

fn parse_semver(tag: &str) -> Option<(u64, u64, u64)> {
    let clean = tag.trim().trim_start_matches(['v', 'V']);
    let core = clean.split('-').next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

#[tauri::command]
async fn check_for_updates() -> std::result::Result<serde_json::Value, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent(format!("UniversalOSMCP/{APP_VERSION}"))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = client
        .get("https://api.github.com/repos/nnnnllop/universal-os-mcp-rs/releases/latest")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("GitHub update check failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("GitHub API returned HTTP {}", resp.status()));
    }
    let data: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("invalid GitHub response: {e}"))?;
    let latest_tag = data
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let release_url = data
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://github.com/nnnnllop/universal-os-mcp-rs/releases/latest")
        .to_string();
    let current = parse_semver(APP_VERSION);
    let latest = parse_semver(&latest_tag);
    let update_available = match (current, latest) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    };
    Ok(serde_json::json!({
        "current_version": APP_VERSION,
        "latest_version": latest_tag.trim_start_matches(['v', 'V']),
        "update_available": update_available,
        "release_url": release_url,
    }))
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

pub fn run_gui() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .try_init();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            restore_main_window(app);
        }))
        .setup(|app| {
            // BrowserManager::new spawns an idle reaper task, so build AppRuntime
            // inside Tauri's active Tokio runtime context (and only after single-instance check).
            let paths = AppPaths::default_app_paths();
            let runtime =
                tauri::async_runtime::block_on(async move { AppRuntime::build(paths, None) })?;
            let quitting = Arc::new(AtomicBool::new(false));

            app.manage(GuiState {
                runtime: Arc::clone(&runtime),
                quitting: Arc::clone(&quitting),
            });

            // Forward tunnel status and log events to the WebView.
            let mut rx = runtime.tunnel.subscribe();
            let handle_evt = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                while let Ok(evt) = rx.recv().await {
                    let _ = handle_evt.emit("tunnel-event", evt);
                }
            });

            let is_ru = runtime.is_ru();
            // System tray menu & left-click restore.
            let (show_lbl, toggle_lbl, quit_lbl) = if is_ru {
                ("Показать окно", "Запустить / Остановить сервер", "Выход")
            } else {
                ("Show Window", "Start / Stop Server", "Quit")
            };
            let show_i = MenuItem::with_id(app, "show", show_lbl, true, None::<&str>)?;
            let toggle_i = MenuItem::with_id(app, "toggle", toggle_lbl, true, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", quit_lbl, true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show_i, &toggle_i, &quit_i])?;

            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .menu(&menu)
                .tooltip("Universal OS MCP v3")
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => restore_main_window(app),
                    "toggle" => {
                        let app_handle = app.clone();
                        let runtime = Arc::clone(&app.state::<GuiState>().runtime);
                        tauri::async_runtime::spawn(async move {
                            if runtime.is_http_running() {
                                runtime.stop_stack().await;
                            } else if let Err(err) = runtime.start_stack(true, None).await {
                                let msg = if runtime.is_ru() {
                                    format!("Ошибка запуска: {err:#}")
                                } else {
                                    format!("Start failed: {err:#}")
                                };
                                emit_app_log(&app_handle, &runtime, "tray", msg);
                            }
                            let _ = app_handle.emit("status-updated", runtime.status_snapshot());
                        });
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

            // Optional auto-start of MCP server (and tunnel when mode is quick/custom).
            if runtime.config_snapshot().auto_start_server {
                let app_start = app.handle().clone();
                let rt_start = Arc::clone(&runtime);
                tauri::async_runtime::spawn(async move {
                    if let Err(err) = rt_start.start_stack(true, None).await {
                        let msg = if rt_start.is_ru() {
                            format!("Автозапуск сервера не удался: {err:#}")
                        } else {
                            format!("Auto-start server failed: {err:#}")
                        };
                        emit_app_log(&app_start, &rt_start, "app", msg);
                    }
                    let _ = app_start.emit("status-updated", rt_start.status_snapshot());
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
            set_auth_enabled,
            set_autostart_cmd,
            regenerate_auth_token,
            get_logs,
            get_audit_log,
            install_cloudflared_cmd,
            setup_custom_domain_cmd,
            open_data_dir,
            open_url,
            check_local_health,
            check_external_health,
            check_for_updates,
            quit_app,
        ])
        .run(tauri::generate_context!())
        .map_err(|e| anyhow::anyhow!("Tauri application error: {e}"))
}
