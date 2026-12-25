//! Unified in-process runtime wiring `mcp-core`, `win-sys`, `win-ui`,
//! `browser-cdp`, and `tunnel-mgr` together for GUI, `--stdio`, and `--headless`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use browser_cdp::BrowserState;
use chrono::Utc;
use mcp_core::auth::AuthState;
use mcp_core::config::{
    APP_VERSION, ApiKeyEntry, AppConfig, AppPaths, atomic_write, generate_api_key,
    generate_hex_token, get_or_create_token, load_config, regenerate_token,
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
    TunnelStatus, TunnelSupervisor, build_client_configs_with_auth, cf_dir, find_cloudflared,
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
    pub uptime_secs: u64,
    pub audit_total: i64,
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
        let auth = Arc::new(RwLock::new(AuthState::from_config(&cfg, token)));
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
        let mut effective_start_tunnel = start_tunnel;
        if let Some(m) = mode_override {
            let normalized = m.trim().to_ascii_lowercase();
            if normalized == "local" {
                effective_start_tunnel = false;
                cfg.mode = "local".to_string();
            } else if normalized == "quick" || normalized == "custom" {
                cfg.mode = normalized;
            }
        } else if cfg.mode == "local" {
            effective_start_tunnel = false;
        }

        let bound_port = self.start_http(Some(cfg.port)).await?;

        if effective_start_tunnel {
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

    /// Start the stack strictly honoring the persisted `config.mode` (`quick`, `custom`, or `local`).
    pub async fn start_from_config(&self) -> Result<()> {
        let cfg = self.config_snapshot();
        let start_tunnel = cfg.mode != "local";
        self.start_stack(start_tunnel, Some(&cfg.mode)).await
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
        let prev = self.config_snapshot();
        if next.mode != "quick" && next.mode != "custom" && next.mode != "local" {
            next.mode = "quick".to_string();
        }
        if next.language != "en" && next.language != "ru" {
            next.language = "en".to_string();
        }
        if next.theme != "dark" && next.theme != "light" {
            next.theme = "dark".to_string();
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

        if !matches!(
            next.auth_style.as_str(),
            "bearer" | "api_key" | "basic" | "query"
        ) {
            next.auth_style = "bearer".to_string();
        }
        next.custom_auth_header = next.custom_auth_header.trim().to_string();
        save_config(&self.paths, &next)?;
        if let Ok(mut g) = self.ctx.config.write() {
            *g = next.clone();
        }
        if let Ok(mut a) = self.auth.write() {
            a.sync_from_config(&next);
        }
        if prev.start_minimized_on_autostart != next.start_minimized_on_autostart
            && crate::autostart::is_autostart_enabled()
        {
            let _ =
                crate::autostart::set_autostart_enabled(true, next.start_minimized_on_autostart);
        }
        let msg = if next.language == "ru" {
            "Настройки сохранены и применены."
        } else {
            "Settings saved and applied."
        };
        self.push_app_log("app", msg);
        Ok(())
    }

    /// Persist connection mode (`quick`, `custom`, or `local`) immediately.
    pub fn set_mode(&self, mode: &str) -> Result<()> {
        let normalized = mode.trim().to_ascii_lowercase();
        if !matches!(normalized.as_str(), "quick" | "custom" | "local") {
            bail!("Invalid mode '{mode}'. Expected quick, custom, or local.");
        }
        let mut cfg = self.config_snapshot();
        cfg.mode = normalized;
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            g.mode = cfg.mode.clone();
        }
        Ok(())
    }

    /// Instantly toggle Read-Only safety mode and persist to `config.json`.
    pub fn set_read_only(&self, enabled: bool) -> Result<()> {
        let mut cfg = self.config_snapshot();
        cfg.read_only_mode = enabled;
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            g.read_only_mode = enabled;
        }
        let msg = match (cfg.language == "ru", enabled) {
            (true, true) => {
                "Режим «Только чтение» включён — опасные и изменяющие инструменты заблокированы."
            }
            (true, false) => "Полный доступ включён — все активные группы инструментов доступны.",
            (false, true) => "Read-Only mode enabled — mutating and exec tools are blocked.",
            (false, false) => "Full access enabled — all enabled tool groups are available.",
        };
        self.push_app_log("security", msg);
        Ok(())
    }

    /// Persist UI theme (`dark` or `light`) immediately.
    pub fn set_theme(&self, theme: &str) -> Result<()> {
        let normalized = if theme.eq_ignore_ascii_case("light") {
            "light"
        } else {
            "dark"
        };
        let mut cfg = self.config_snapshot();
        cfg.theme = normalized.to_string();
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            g.theme = cfg.theme.clone();
        }
        Ok(())
    }

    /// Export recent audit log entries (up to 2,000 rows) to `logs/audit_<ts>.{json|csv}`.
    pub fn export_audit_log(&self, format: &str) -> Result<PathBuf> {
        let entries = self.ctx.db.recent_audit(2_000)?;
        let ts = Utc::now().format("%Y%m%d_%H%M%S");
        let fmt_lower = format.trim().to_ascii_lowercase();
        let (ext, bytes) = match fmt_lower.as_str() {
            "json" => (
                "json",
                serde_json::to_vec_pretty(&entries).context("failed to serialize audit JSON")?,
            ),
            "csv" => {
                let mut out =
                    String::from("\u{FEFF}id,timestamp,tool,group,duration_ms,ok,summary\r\n");
                for row in &entries {
                    let esc = |s: &str| {
                        format!("\"{}\"", s.replace('"', "\"\"").replace(['\r', '\n'], " "))
                    };
                    out.push_str(&format!(
                        "{},{},{},{},{},{},{}\r\n",
                        row.id,
                        esc(&row.ts),
                        esc(&row.tool_name),
                        esc(&row.group_name),
                        row.duration_ms,
                        row.ok,
                        esc(&row.summary),
                    ));
                }
                ("csv", out.into_bytes())
            }
            other => bail!("Unsupported export format '{other}'. Expected 'json' or 'csv'."),
        };
        let path = self.paths.logs_dir.join(format!("audit_{ts}.{ext}"));
        atomic_write(&path, &bytes)?;
        let msg = if self.is_ru() {
            format!("Журнал аудита экспортирован: {}", path.display())
        } else {
            format!("Audit log exported: {}", path.display())
        };
        self.push_app_log("app", msg);
        Ok(path)
    }

    /// Persist preferred auth format used in generated client snippets (`bearer`, `api_key`, `basic`, `query`).
    pub fn set_auth_style(&self, style: &str) -> Result<()> {
        let normalized = style.trim().to_ascii_lowercase();
        if !matches!(
            normalized.as_str(),
            "bearer" | "api_key" | "basic" | "query"
        ) {
            bail!("Invalid auth_style '{style}'. Expected bearer, api_key, basic, or query.");
        }
        let mut cfg = self.config_snapshot();
        cfg.auth_style = normalized;
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            g.auth_style = cfg.auth_style.clone();
        }
        Ok(())
    }

    /// Update advanced authentication options (`allow_query_token`, `custom_auth_header`).
    pub fn set_auth_options(
        &self,
        allow_query_token: bool,
        custom_auth_header: &str,
    ) -> Result<()> {
        let mut cfg = self.config_snapshot();
        cfg.allow_query_token = allow_query_token;
        let cleaned = custom_auth_header.trim();
        if !cleaned.is_empty()
            && !cleaned
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("Custom header name may only contain letters, digits, '-' and '_'.");
        }
        cfg.custom_auth_header = cleaned.to_string();
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            *g = cfg.clone();
        }
        if let Ok(mut a) = self.auth.write() {
            a.sync_from_config(&cfg);
        }
        let msg = if cfg.language == "ru" {
            "Параметры авторизации сохранены и применены."
        } else {
            "Authentication options saved and applied."
        };
        self.push_app_log("security", msg);
        Ok(())
    }

    /// Create a new scoped API key (`uos_...`) and persist it in `config.json`.
    pub fn create_api_key(&self, name: &str, read_only: bool) -> Result<ApiKeyEntry> {
        let clean_name = name.trim();
        if clean_name.is_empty() {
            bail!("API key name cannot be empty.");
        }
        let entry = ApiKeyEntry {
            id: generate_hex_token(8),
            name: clean_name.chars().take(60).collect(),
            key: generate_api_key(),
            read_only,
            enabled: true,
            created_at: Utc::now().format("%Y-%m-%d %H:%M").to_string(),
        };
        let mut cfg = self.config_snapshot();
        cfg.api_keys.push(entry.clone());
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            *g = cfg.clone();
        }
        if let Ok(mut a) = self.auth.write() {
            a.sync_from_config(&cfg);
        }
        let msg = if cfg.language == "ru" {
            format!(
                "Создан API-ключ «{}» ({}).",
                entry.name,
                if read_only {
                    "только чтение"
                } else {
                    "полный доступ"
                }
            )
        } else {
            format!(
                "Created API key '{}' ({}).",
                entry.name,
                if read_only {
                    "read-only"
                } else {
                    "full access"
                }
            )
        };
        self.push_app_log("security", msg);
        Ok(entry)
    }

    /// Enable or disable an existing scoped API key by ID.
    pub fn toggle_api_key(&self, id: &str, enabled: bool) -> Result<()> {
        let mut cfg = self.config_snapshot();
        let Some(entry) = cfg.api_keys.iter_mut().find(|k| k.id == id) else {
            bail!("API key not found.");
        };
        entry.enabled = enabled;
        let name = entry.name.clone();
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            *g = cfg.clone();
        }
        if let Ok(mut a) = self.auth.write() {
            a.sync_from_config(&cfg);
        }
        let msg = match (cfg.language == "ru", enabled) {
            (true, true) => format!("API-ключ «{name}» включён."),
            (true, false) => format!("API-ключ «{name}» приостановлен."),
            (false, true) => format!("API key '{name}' enabled."),
            (false, false) => format!("API key '{name}' disabled."),
        };
        self.push_app_log("security", msg);
        Ok(())
    }

    /// Permanently delete/revoke a scoped API key by ID.
    pub fn delete_api_key(&self, id: &str) -> Result<()> {
        let mut cfg = self.config_snapshot();
        let before = cfg.api_keys.len();
        cfg.api_keys.retain(|k| k.id != id);
        if cfg.api_keys.len() == before {
            bail!("API key not found.");
        }
        save_config(&self.paths, &cfg)?;
        if let Ok(mut g) = self.ctx.config.write() {
            *g = cfg.clone();
        }
        if let Ok(mut a) = self.auth.write() {
            a.sync_from_config(&cfg);
        }
        let msg = if cfg.language == "ru" {
            "API-ключ отозван и удалён."
        } else {
            "API key revoked and removed."
        };
        self.push_app_log("security", msg);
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
        let snippets = build_client_configs_with_auth(
            snippet_base,
            &auth_token,
            auth_enabled,
            &cfg.auth_style,
            &cfg.custom_auth_header,
            exe_path.as_deref(),
        );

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
            uptime_secs: self.ctx.started_at.elapsed().as_secs(),
            audit_total: self.ctx.db.audit_count().unwrap_or(0),
            config: cfg,
            snippets,
            app_data_dir: self.paths.root.display().to_string(),
            autostart_enabled: crate::autostart::is_autostart_enabled(),
        }
    }
}
