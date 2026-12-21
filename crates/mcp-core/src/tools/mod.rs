//! Core tool modules registered by `mcp-core`.

pub mod archive_git;
pub mod files;
pub mod network;
pub mod watchers;

use std::collections::BTreeMap;

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use sysinfo::Disks;

use crate::config::{APP_VERSION, ToolGroup};
use crate::registry::{ToolContext, ToolRegistry, json_ok, read_only_ann};

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct EmptyParams {}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct PingParams {}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct DoctorParams {
    /// Optional number of recent audit entries to include (default 10).
    pub audit_limit: Option<usize>,
}

pub fn register_all_core(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::Meta,
        "ping",
        "Check server health, version, uptime, enabled tool groups, free disk, and audit count.",
        read_only_ann(),
        |ctx: ToolContext, _p: PingParams| {
            let cfg = ctx.config_snapshot();
            let free_mb: u64 = Disks::new_with_refreshed_list()
                .ok()
                .map(|disks| {
                    disks
                        .iter()
                        .map(|d| d.available_space() / (1024 * 1024))
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0);
            let audit_count = ctx.db.audit_count().unwrap_or(0);
            let vision = ctx.vision.stats();
            let resp = json!({
                "ok": true,
                "name": "universal-os-mcp",
                "version": APP_VERSION,
                "uptime_secs": ctx.started_at.elapsed().as_secs(),
                "mode": cfg.mode,
                "port": cfg.port,
                "auth_enabled": cfg.auth_enabled,
                "enabled_groups": cfg.enabled_groups,
                "free_disk_max_volume_mb": free_mb,
                "audit_entries": audit_count,
                "vision_items": vision.items,
                "vision_used_bytes": vision.used_bytes,
                "vision_max_bytes": vision.max_bytes,
            });
            json_ok(&resp)
        },
    );

    registry.register_sync(
        ToolGroup::Meta,
        "doctor",
        "Inspect runtime diagnostics: data paths, SQLite health, Vision LRU store, watchers, and recent audit log.",
        read_only_ann(),
        |ctx: ToolContext, p: DoctorParams| -> Result<_> {
            let cfg = ctx.config_snapshot();
            let recent = ctx.db.recent_audit(p.audit_limit.unwrap_or(10).min(100))?;
            let vision = ctx.vision.stats();
            let mut groups = BTreeMap::new();
            for g in ToolGroup::ALL {
                groups.insert(g.as_str(), g.is_enabled(&cfg.enabled_groups));
            }
            let resp = json!({
                "version": APP_VERSION,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "app_dir": ctx.paths.root.display().to_string(),
                "state_db": ctx.paths.state_db.display().to_string(),
                "sqlite_ok": true,
                "watchers_active": ctx.watchers.count(),
                "vision_store": {
                    "items": vision.items,
                    "used_bytes": vision.used_bytes,
                    "max_bytes": vision.max_bytes,
                },
                "browser_ax_max_nodes": cfg.browser_ax_max_nodes,
                "groups": groups,
                "recent_audit": recent,
            });
            json_ok(&resp)
        },
    );

    files::register(registry);
    archive_git::register(registry);
    network::register(registry);
    watchers::register(registry);
}
