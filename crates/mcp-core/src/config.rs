//! Application configuration, paths, token management, and tool-group flags.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rand::RngCore;
use serde::{Deserialize, Serialize};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Logical groups of MCP tools that can be toggled on/off to save LLM context tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGroup {
    /// Always-on meta diagnostics (`ping`, `doctor`).
    Meta,
    /// Core file, patch, grep, find, disk usage, and batch tools.
    CoreFiles,
    /// Archive (zip/tar.gz) and git inspection tools.
    GitArchive,
    /// HTTP, DNS, TCP, TLS inspection, and route trace tools.
    Network,
    /// File/directory and port watcher tools.
    Watchers,
    /// Shell jobs, detached jobs, ConPTY terminals, and process diagnostics.
    SystemJobs,
    /// Windows Event Log, services, scheduled tasks, registry, and ETW.
    WinAdmin,
    /// Screen capture, OCR, mouse/keyboard input, windows, and UI Automation.
    WinUi,
    /// Direct CDP browser automation over system Edge/Chrome.
    Browser,
}

impl ToolGroup {
    pub const ALL: &'static [ToolGroup] = &[
        ToolGroup::Meta,
        ToolGroup::CoreFiles,
        ToolGroup::GitArchive,
        ToolGroup::Network,
        ToolGroup::Watchers,
        ToolGroup::SystemJobs,
        ToolGroup::WinAdmin,
        ToolGroup::WinUi,
        ToolGroup::Browser,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ToolGroup::Meta => "meta",
            ToolGroup::CoreFiles => "core_files",
            ToolGroup::GitArchive => "git_archive",
            ToolGroup::Network => "network",
            ToolGroup::Watchers => "watchers",
            ToolGroup::SystemJobs => "system_jobs",
            ToolGroup::WinAdmin => "win_admin",
            ToolGroup::WinUi => "win_ui",
            ToolGroup::Browser => "browser",
        }
    }

    pub fn is_enabled(self, flags: &ToolGroupFlags) -> bool {
        match self {
            ToolGroup::Meta => true,
            ToolGroup::CoreFiles => flags.core_files,
            ToolGroup::GitArchive => flags.git_archive,
            ToolGroup::Network => flags.network,
            ToolGroup::Watchers => flags.watchers,
            ToolGroup::SystemJobs => flags.system_jobs,
            ToolGroup::WinAdmin => flags.win_admin,
            ToolGroup::WinUi => flags.win_ui,
            ToolGroup::Browser => flags.browser,
        }
    }
}

fn default_true() -> bool {
    true
}

/// Persisted switches controlling which tool groups are exposed to MCP clients.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolGroupFlags {
    #[serde(default = "default_true")]
    pub core_files: bool,
    #[serde(default = "default_true")]
    pub git_archive: bool,
    #[serde(default = "default_true")]
    pub network: bool,
    #[serde(default = "default_true")]
    pub watchers: bool,
    #[serde(default = "default_true")]
    pub system_jobs: bool,
    #[serde(default = "default_true")]
    pub win_admin: bool,
    #[serde(default = "default_true")]
    pub win_ui: bool,
    #[serde(default = "default_true")]
    pub browser: bool,
}

impl Default for ToolGroupFlags {
    fn default() -> Self {
        Self {
            core_files: true,
            git_archive: true,
            network: true,
            watchers: true,
            system_jobs: true,
            win_admin: true,
            win_ui: true,
            browser: true,
        }
    }
}

/// Operational resource caps shared across tool crates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerLimits {
    pub max_running_jobs: usize,
    pub job_output_cap_mb: usize,
    pub git_timeout_secs: u64,
    pub client_safe_wait_secs: u64,
    pub grep_deadline_secs: u64,
    pub grep_max_files: usize,
    pub grep_max_matches: usize,
    pub list_dir_max_entries: usize,
    pub min_disk_free_mb: u64,
    pub kill_children_on_exit: bool,
}

impl Default for ServerLimits {
    fn default() -> Self {
        Self {
            max_running_jobs: 50,
            job_output_cap_mb: 200,
            git_timeout_secs: 12,
            client_safe_wait_secs: 12,
            grep_deadline_secs: 30,
            grep_max_files: 50_000,
            grep_max_matches: 1_000,
            list_dir_max_entries: 10_000,
            min_disk_free_mb: 2_048,
            kill_children_on_exit: true,
        }
    }
}

fn default_theme() -> String {
    "dark".to_string()
}

fn default_auth_style() -> String {
    "bearer".to_string()
}

/// Scoped API key entry stored in `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApiKeyEntry {
    pub id: String,
    pub name: String,
    pub key: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub created_at: String,
}

/// Root persistent configuration saved in `%LOCALAPPDATA%\UniversalOSMCP\config.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AppConfig {
    pub language: String,
    #[serde(default = "default_theme")]
    pub theme: String,
    pub mode: String,
    pub port: u16,
    pub auth_enabled: bool,
    #[serde(default = "default_auth_style")]
    pub auth_style: String,
    #[serde(default = "default_true")]
    pub allow_query_token: bool,
    #[serde(default)]
    pub custom_auth_header: String,
    #[serde(default)]
    pub api_keys: Vec<ApiKeyEntry>,
    pub hostname: String,
    pub tunnel_name: String,
    pub cf_protocol: String,
    pub cf_region: String,
    pub auto_restart: bool,
    pub auto_start_server: bool,
    #[serde(default = "default_true")]
    pub start_minimized_on_autostart: bool,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    pub read_only_mode: bool,
    pub vision_max_memory_mb: usize,
    pub vision_ttl_secs: u64,
    pub browser_ax_max_nodes: usize,
    pub browser_jpeg_quality: u8,
    pub browser_idle_timeout_secs: u64,
    pub minimize_to_tray: bool,
    pub enabled_groups: ToolGroupFlags,
    pub limits: ServerLimits,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            language: detect_default_language(),
            theme: default_theme(),
            mode: "quick".to_string(),
            port: 8000,
            auth_enabled: true,
            auth_style: default_auth_style(),
            allow_query_token: true,
            custom_auth_header: String::new(),
            api_keys: Vec::new(),
            hostname: String::new(),
            tunnel_name: "universal-os-mcp".to_string(),
            cf_protocol: "http2".to_string(),
            cf_region: "us".to_string(),
            auto_restart: true,
            auto_start_server: false,
            start_minimized_on_autostart: true,
            auto_check_updates: true,
            read_only_mode: false,
            vision_max_memory_mb: 64,
            vision_ttl_secs: 300,
            browser_ax_max_nodes: 300,
            browser_jpeg_quality: 82,
            browser_idle_timeout_secs: 300,
            minimize_to_tray: true,
            enabled_groups: ToolGroupFlags::default(),
            limits: ServerLimits::default(),
        }
    }
}

pub fn detect_default_language() -> String {
    #[cfg(windows)]
    {
        // SAFETY: Win32 GetUserDefaultUILanguage takes no arguments and has no preconditions.
        let lang_id = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
        if (lang_id & 0x3FF) == 0x19 {
            return "ru".to_string();
        }
    }
    "en".to_string()
}

/// Filesystem paths owned by the application.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub root: PathBuf,
    pub config_json: PathBuf,
    pub auth_token_txt: PathBuf,
    pub public_url_txt: PathBuf,
    pub state_db: PathBuf,
    pub logs_dir: PathBuf,
    pub jobs_dir: PathBuf,
    pub captures_dir: PathBuf,
    pub bin_dir: PathBuf,
}

impl AppPaths {
    /// Resolve paths from `MCP_APP_DIR` or `%LOCALAPPDATA%\UniversalOSMCP`.
    pub fn default_app_paths() -> Self {
        if let Ok(custom) = std::env::var("MCP_APP_DIR") {
            let trimmed = custom.trim();
            if !trimmed.is_empty() {
                return Self::from_root(PathBuf::from(trimmed));
            }
        }
        let base = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self::from_root(base.join("UniversalOSMCP"))
    }

    /// Construct isolated paths rooted under `root` (ideal for tests and multi-instance runs).
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            config_json: root.join("config.json"),
            auth_token_txt: root.join("auth_token.txt"),
            public_url_txt: root.join("public_url.txt"),
            state_db: root.join("state.sqlite3"),
            logs_dir: root.join("logs"),
            jobs_dir: root.join("jobs"),
            captures_dir: root.join("captures"),
            bin_dir: root.join("bin"),
            root,
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.root,
            &self.logs_dir,
            &self.jobs_dir,
            &self.captures_dir,
            &self.bin_dir,
        ] {
            fs::create_dir_all(dir)
                .with_context(|| format!("failed to create directory {}", dir.display()))?;
        }
        Ok(())
    }
}

pub fn atomic_write(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create parent dir {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!(
        "{}.tmp",
        path.extension().and_then(|e| e.to_str()).unwrap_or("tmp")
    ));
    fs::write(&tmp, content).with_context(|| format!("failed to write temp {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("failed to rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

pub fn load_config(paths: &AppPaths) -> AppConfig {
    let Ok(raw) = fs::read_to_string(&paths.config_json) else {
        return AppConfig::default();
    };
    let mut cfg: AppConfig = serde_json::from_str(&raw).unwrap_or_default();
    if cfg.mode != "quick" && cfg.mode != "custom" && cfg.mode != "local" {
        cfg.mode = "quick".to_string();
    }
    if cfg.language != "en" && cfg.language != "ru" {
        cfg.language = "en".to_string();
    }
    if cfg.theme != "dark" && cfg.theme != "light" {
        cfg.theme = "dark".to_string();
    }
    if !matches!(
        cfg.auth_style.as_str(),
        "bearer" | "api_key" | "basic" | "query"
    ) {
        cfg.auth_style = "bearer".to_string();
    }
    if cfg.vision_max_memory_mb == 0 {
        cfg.vision_max_memory_mb = 64;
    }
    if cfg.browser_ax_max_nodes == 0 {
        cfg.browser_ax_max_nodes = 300;
    }
    cfg
}

pub fn save_config(paths: &AppPaths, cfg: &AppConfig) -> Result<()> {
    let json = serde_json::to_vec_pretty(cfg).context("failed to serialize config")?;
    atomic_write(&paths.config_json, &json)
}

pub fn generate_hex_token(byte_len: usize) -> String {
    let mut buf = vec![0u8; byte_len];
    rand::rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// Generate a prefixed 192-bit API key (`uos_<48 hex chars>`).
pub fn generate_api_key() -> String {
    format!("uos_{}", generate_hex_token(24))
}

pub fn get_or_create_token(paths: &AppPaths) -> Result<String> {
    if let Ok(existing) = fs::read_to_string(&paths.auth_token_txt) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    regenerate_token(paths)
}

pub fn regenerate_token(paths: &AppPaths) -> Result<String> {
    let token = generate_hex_token(32); // 256-bit (64 hex chars)
    atomic_write(&paths.auth_token_txt, format!("{token}\n").as_bytes())?;
    Ok(token)
}

/// Resolve the active public HTTPS base URL (without trailing slash) for vision links.
pub fn resolve_public_base_url(paths: &AppPaths, cfg: &AppConfig) -> Option<String> {
    if let Ok(explicit) = std::env::var("MCP_VISION_PUBLIC_BASE_URL") {
        let trimmed = explicit.trim().trim_end_matches('/');
        if trimmed.to_ascii_lowercase().starts_with("https://") {
            let base = trimmed.strip_suffix("/_vision").unwrap_or(trimmed);
            return Some(base.to_string());
        }
    }
    if let Ok(file_val) = fs::read_to_string(&paths.public_url_txt) {
        for line in file_val.lines() {
            let candidate = line.trim().trim_end_matches('/');
            if candidate.to_ascii_lowercase().starts_with("https://") {
                return Some(candidate.to_string());
            }
        }
    }
    if let Ok(host) = std::env::var("MCP_TUNNEL_HOSTNAME") {
        let cleaned = host
            .trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        if !cleaned.is_empty() {
            return Some(format!("https://{cleaned}"));
        }
    }
    if cfg.mode == "custom" {
        let cleaned = cfg
            .hostname
            .trim()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        if !cleaned.is_empty() && cleaned.contains('.') {
            return Some(format!("https://{cleaned}"));
        }
    }
    None
}
