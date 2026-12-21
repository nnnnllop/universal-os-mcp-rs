//! Tauri v2 desktop shell: single-instance guard, system tray, close-to-tray,
//! clean shutdown (HTTP + tunnel-mgr + browser-cdp), and IPC commands.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use mcp_core::config::{AppConfig, AppPaths};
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
            regenerate_auth_token,
            get_logs,
            get_audit_log,
            install_cloudflared_cmd,
            setup_custom_domain_cmd,
            open_data_dir,
            check_local_health,
            quit_app,
        ])
        .run(tauri::generate_context!())
        .map_err(|e| anyhow::anyhow!("Tauri application error: {e}"))
}
