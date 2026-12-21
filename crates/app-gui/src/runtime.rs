//! Unified in-process runtime wiring `mcp-core`, `win-sys`, `win-ui`,
//! `browser-cdp`, and `tunnel-mgr` together for GUI, `--stdio`, and `--headless`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use browser_cdp::BrowserState;
use chrono::Utc;
use mcp_core::auth::AuthState;
use mcp_core::config::{
    APP_VERSION, AppConfig, AppPaths, get_or_create_token, load_config, regenerate_token,
    resolve_public_base_url, save_config,
};
use mcp_core::handler::UniversalMcpHandler;
use mcp_core::registry::{ToolContext, ToolRegistry};
use mcp_core::server::{HttpServerState, bind_localhost, serve_http};
use mcp_core::state::{AuditEntry, StateDb};
use mcp_core::tools::watchers::WatcherManager;
use mcp_core::vision_store::VisionStore;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tunnel_mgr::{
    ClientConfigSnippets, DEFAULT_LOG_RING_CAP, LogRingBuffer, TunnelLaunchConfig, TunnelLogEntry,
    TunnelStatus, TunnelSupervisor, build_client_configs, cf_dir, find_cloudflared,
};
use win_sys::WinSysState;
use win_ui::WinUiState;

/// Full status payload rendered by the Tauri GUI dashboard, setup wizard, and settings views.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppStatusSnapshot {
    pub version: String,
    pub http_running: bool,
    pub http_port: u16,
    pub local_url: String,
    pub public_url: String,
    pub tunnel_status: TunnelStatus,
    pub auth_enabled: bool,
    pub auth_token: String,
    pub tools_total: usize,
    pub tools_enabled: usize,
    pub tool_counts_by_group: HashMap<String, usize>,
    pub cloudflared_installed: bool,
    pub cloudflared_path: Option<String>,
    pub cf_cert_exists: bool,
    pub cf_config_exists: bool,
    pub is_elevated: bool,
    pub vision_items: usize,
    pub vision_used_bytes: usize,
    pub config: AppConfig,
    pub snippets: ClientConfigSnippets,
    pub app_data_dir: String,
    pub autostart_enabled: bool,
}

struct HttpServerHandle {
    port: u16,
    cancel: CancellationToken,
    task: JoinHandle<()>,
}

/// Shared runtime coordinating all crates in a single Windows process.
pub struct AppRuntime {
    pub paths: AppPaths,
    pub ctx: ToolContext,
    pub registry: Arc<ToolRegistry>,
    pub handler: UniversalMcpHandler,
    pub auth: Arc<RwLock<AuthState>>,
    /// Kept alive for the process lifetime (owns shared `JobObjectGuard`, jobs, ConPTY).
    _win_sys: Arc<WinSysState>,
    /// Kept alive for the process lifetime (owns dedicated STA UIA thread).
    _win_ui: Arc<WinUiState>,
    pub browser: Arc<BrowserState>,
    pub tunnel: Arc<TunnelSupervisor>,
    http_server: tokio::sync::Mutex<Option<HttpServerHandle>>,
    app_logs: Mutex<LogRingBuffer>,
}

impl AppRuntime {
    /// Build and wire all 88 MCP tools and subsystems.
    ///
    /// MUST be called inside an active Tokio runtime context because
    /// `browser_cdp::BrowserManager::new` spawns the idle session reaper task.
    pub fn build(paths: AppPaths, config_override: Option<AppConfig>) -> Result<Arc<Self>> {
        paths.ensure_dirs()?;
        let cfg = config_override.unwrap_or_else(|| load_config(&paths));
        let token = get_or_create_token(&paths)?;
        let auth = Arc::new(RwLock::new(AuthState::new(cfg.auth_enabled, token)));
        let vision = Arc::new(VisionStore::from_mb(
            cfg.vision_max_memory_mb,
            cfg.vision_ttl_secs,
        ));
        let db = Arc::new(StateDb::open(&paths.state_db)?);
        let watchers = Arc::new(WatcherManager::new());

        let win_sys = WinSysState::new().context("failed to initialize win-sys")?;
        let win_ui = WinUiState::new();
        let browser = BrowserState::new(Arc::clone(&win_sys.job_object));

        let ctx = ToolContext {
            paths: paths.clone(),
            config: Arc::new(RwLock::new(cfg)),
            db,
            vision,
            watchers,
            started_at: Instant::now(),
        };

        let mut registry = ToolRegistry::new();
        mcp_core::tools::register_all_core(&mut registry);
        win_sys::register_all(&mut registry, Arc::clone(&win_sys));
        win_ui::register_all(&mut registry, Arc::clone(&win_ui));
        browser_cdp::register_all(&mut registry, Arc::clone(&browser));

        let registry = Arc::new(registry);
        let handler = UniversalMcpHandler::new(ctx.clone(), Arc::clone(&registry));
        let tunnel = Arc::new(TunnelSupervisor::new(
            paths.clone(),
            Arc::clone(&win_sys.job_object),
        ));

        Ok(Arc::new(Self {
            paths,
            ctx,
            registry,
            handler,
            auth,
            _win_sys: win_sys,
            _win_ui: win_ui,
            browser,
            tunnel,
            http_server: tokio::sync::Mutex::new(None),
            app_logs: Mutex::new(LogRingBuffer::new(DEFAULT_LOG_RING_CAP)),
        }))
    }

    pub fn is_ru(&self) -> bool {
        self.config_snapshot().language == "ru"
    }

    pub fn config_snapshot(&self) -> AppConfig {
        self.ctx.config_snapshot()
    }

    pub fn push_app_log(&self, source: &str, line: impl Into<String>) -> TunnelLogEntry {
        let entry = TunnelLogEntry {
            ts: Utc::now().format("%H:%M:%S").to_string(),
            source: source.to_string(),
            line: line.into(),
        };
        if let Ok(mut buf) = self.app_logs.lock() {
            buf.push(entry.clone());
        }
        entry
    }

    pub fn combined_logs(&self) -> Vec<TunnelLogEntry> {
        let mut out = self
            .app_logs
            .lock()
            .map(|b| b.snapshot())
            .unwrap_or_default();
        out.extend(self.tunnel.recent_logs());
        if out.len() > DEFAULT_LOG_RING_CAP {
            let drain = out.len() - DEFAULT_LOG_RING_CAP;
            out.drain(0..drain);
        }
        out
    }

    pub fn recent_audit(&self, limit: usize) -> Result<Vec<AuditEntry>> {
        self.ctx.db.recent_audit(limit)
    }

    pub fn is_http_running(&self) -> bool {
        self.http_server
            .try_lock()
            .map(|g| g.as_ref().is_some_and(|h| !h.task.is_finished()))
            .unwrap_or(false)
    }

    pub fn active_http_port(&self) -> u16 {
        self.http_server
            .try_lock()
            .ok()
            .and_then(|g| g.as_ref().map(|h| h.port))
            .unwrap_or_else(|| self.config_snapshot().port)
    }

    /// Bind and start the local Axum MCP server strictly on `127.0.0.1:<port>`.
    pub async fn start_http(&self, port_override: Option<u16>) -> Result<u16> {
        self.stop_http().await;

        let port = port_override.unwrap_or_else(|| self.config_snapshot().port);
        if port == 0 {
            bail!("Port must be between 1 and 65535.");
        }

        let listener = bind_localhost(port).await?;
        let bound_port = listener.local_addr()?.port();
        let cancel = CancellationToken::new();
        let state = HttpServerState {
            handler: self.handler.clone(),
            auth: Arc::clone(&self.auth),
            vision: Arc::clone(&self.ctx.vision),
        };
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = serve_http(state, listener, task_cancel).await {
                tracing::error!("HTTP server terminated with error: {err:#}");
            }
        });

        let mut guard = self.http_server.lock().await;
        *guard = Some(HttpServerHandle {
            port: bound_port,
            cancel,
            task,
        });
        let msg = if self.is_ru() {
            format!("Локальный MCP-сервер запущен: http://127.0.0.1:{bound_port}")
        } else {
            format!("HTTP MCP server listening on http://127.0.0.1:{bound_port}")
        };
        self.push_app_log("server", msg);
        Ok(bound_port)
    }

    /// Gracefully stop the local HTTP server.
    pub async fn stop_http(&self) {
        let handle = {
            let mut guard = self.http_server.lock().await;
            guard.take()
        };
        if let Some(mut h) = handle {
            h.cancel.cancel();
            if tokio::time::timeout(Duration::from_secs(3), &mut h.task)
                .await
                .is_err()
            {
                h.task.abort();
            }
            let msg = if self.is_ru() {
                "Локальный MCP-сервер остановлен."
            } else {
                "HTTP MCP server stopped."
            };
            self.push_app_log("server", msg);
        }
    }

    /// Start HTTP server and optionally the Cloudflare Tunnel.
    pub async fn start_stack(&self, start_tunnel: bool, mode_override: Option<&str>) -> Result<()> {
        let mut cfg = self.config_snapshot();
        if let Some(m) = mode_override {
            let normalized = m.trim().to_ascii_lowercase();
            if normalized == "quick" || normalized == "custom" {
                cfg.mode = normalized;
            }
        }

        let bound_port = self.start_http(Some(cfg.port)).await?;

        if start_tunnel {
            let mut launch = TunnelLaunchConfig::from_app_config(&cfg);
            launch.port = bound_port;
            if let Err(err) = self.tunnel.start(launch).await {
                let msg = if self.is_ru() {
                    format!("Не удалось запустить туннель: {err:#}")
                } else {
                    format!("Failed to start tunnel: {err:#}")
                };
                self.push_app_log("tunnel", msg);
                self.stop_http().await;
                return Err(err);
            }
        } else {
            self.tunnel.stop().await;
        }
        Ok(())
    }

    /// Stop tunnel and HTTP server (keeps app alive in tray/GUI).
    pub async fn stop_stack(&self) {
        self.tunnel.stop().await;
        self.stop_http().await;
    }

    /// Full application teardown: stops tunnel (`public_url.txt` removed),
    /// stops HTTP server, and closes all `browser-cdp` sessions (temp Edge profiles removed).
    pub async fn shutdown_all(&self) {
        self.tunnel.stop().await;
        self.stop_http().await;
        #[cfg(feature = "browser")]
        {
            let closed = self.browser.manager.close_all().await;
            if closed > 0 {
                tracing::info!("Closed {closed} browser session(s) during shutdown");
            }
        }
    }

    /// Persist updated settings and apply them immediately to the live server.
    pub fn update_config(&self, mut next: AppConfig) -> Result<()> {
        if next.mode != "quick" && next.mode != "custom" {
            next.mode = "quick".to_string();
        }
        if next.language != "en" && next.language != "ru" {
            next.language = "en".to_string();
        }
        if next.port == 0 {
            bail!("Port must be between 1 and 65535.");
        }
        if next.vision_max_memory_mb == 0 {
            next.vision_max_memory_mb = 64;
        }
        if next.browser_ax_max_nodes == 0 {
            next.browser_ax_max_nodes = 300;
        }
        next.browser_jpeg_quality = next.browser_jpeg_quality.clamp(30, 100);

        save_config(&self.paths, &next)?;
        if let Ok(mut g) = self.ctx.config.write() {
            *g = next.clone();
        }
        if let Ok(mut a) = self.auth.write() {
            a.enabled = next.auth_enabled;
        }
        let msg = if next.language == "ru" {
            "Настройки сохранены и применены."
        } else {
            "Settings saved and applied."
        };
        self.push_app_log("app", msg);
        Ok(())
    }

    /// Instantly toggle Bearer token authentication on/off and persist to `config.json`.
    pub fn set_auth_enabled(&self, enabled: bool) -> Result<()> {
        let mut cfg = self.config_snapshot();
        cfg.auth_enabled = enabled;
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            g.auth_enabled = enabled;
        }
        if let Ok(mut a) = self.auth.write() {
            a.enabled = enabled;
        }
        let msg = match (cfg.language == "ru", enabled) {
            (true, true) => "Защита по Bearer-токену включена.",
            (true, false) => {
                "Режим без токена включён — клиенты могут подключаться по ссылке без заголовка Authorization."
            }
            (false, true) => "Bearer token authentication enabled.",
            (false, false) => {
                "No-token mode enabled — clients can connect using the URL without an Authorization header."
            }
        };
        self.push_app_log("security", msg);
        Ok(())
    }

    /// Generate and persist a new 256-bit Bearer token and apply it immediately.
    pub fn regenerate_auth_token(&self) -> Result<String> {
        let token = regenerate_token(&self.paths)?;
        if let Ok(mut a) = self.auth.write() {
            a.token = token.clone();
        }
        let msg = if self.is_ru() {
            "Bearer-токен обновлён. Не забудьте обновить его у подключённых клиентов."
        } else {
            "Bearer auth token regenerated."
        };
        self.push_app_log("security", msg);
        Ok(token)
    }

    pub fn status_snapshot(&self) -> AppStatusSnapshot {
        let cfg = self.config_snapshot();
        let http_running = self.is_http_running();
        let http_port = self.active_http_port();
        let local_url = format!("http://127.0.0.1:{http_port}");
        let tunnel_status = self.tunnel.status();

        let public_url = match &tunnel_status {
            TunnelStatus::Running { url } => url.clone(),
            _ => resolve_public_base_url(&self.paths, &cfg).unwrap_or_default(),
        };

        let (auth_enabled, auth_token) = self
            .auth
            .read()
            .map(|a| (a.enabled, a.token.clone()))
            .unwrap_or((cfg.auth_enabled, String::new()));

        let tools_total = self.registry.total_count();
        let tools_enabled = self
            .registry
            .list_enabled_filtered(&cfg.enabled_groups, cfg.read_only_mode)
            .len();
        let tool_counts_by_group = self.registry.counts_by_group();

        let cf_path = find_cloudflared(&self.paths);
        let cf_home = cf_dir();
        let cf_cert_exists = cf_home.join("cert.pem").is_file();
        let cf_config_exists = cf_home.join("config.yml").is_file();

        let vision_stats = self.ctx.vision.stats();
        let snippet_base = if public_url.is_empty() {
            &local_url
        } else {
            &public_url
        };
        let exe_path = std::env::current_exe().ok();
        let snippets =
            build_client_configs(snippet_base, &auth_token, auth_enabled, exe_path.as_deref());

        AppStatusSnapshot {
            version: APP_VERSION.to_string(),
            http_running,
            http_port,
            local_url,
            public_url,
            tunnel_status,
            auth_enabled,
            auth_token,
            tools_total,
            tools_enabled,
            tool_counts_by_group,
            cloudflared_installed: cf_path.is_some(),
            cloudflared_path: cf_path.map(|p| p.display().to_string()),
            cf_cert_exists,
            cf_config_exists,
            is_elevated: win_sys::is_elevated(),
            vision_items: vision_stats.items,
            vision_used_bytes: vision_stats.used_bytes,
            config: cfg,
            snippets,
            app_data_dir: self.paths.root.display().to_string(),
            autostart_enabled: crate::autostart::is_autostart_enabled(),
        }
    }
}
