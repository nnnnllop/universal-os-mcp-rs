//! Core MCP runtime for Universal OS MCP v3:
//! configuration, SQLite audit/state store, LRU vision store, Bearer auth,
//! dual `/mcp` + `/sse` + `--stdio` transports, and core file/git/archive/network/watcher tools.

pub mod auth;
pub mod config;
pub mod handler;
pub mod registry;
pub mod server;
pub mod sse_compat;
pub mod state;
pub mod tools;
pub mod vision_store;

use std::sync::{Arc, RwLock};
use std::time::Instant;

use anyhow::Result;

use crate::config::{APP_VERSION, AppConfig, AppPaths, load_config};
use crate::handler::UniversalMcpHandler;
use crate::registry::{ToolContext, ToolRegistry};
use crate::state::StateDb;
use crate::tools::watchers::WatcherManager;
use crate::vision_store::VisionStore;

/// Build a fully-initialized `ToolContext` + `ToolRegistry` containing all core tools.
pub fn build_core_server(
    paths: AppPaths,
    config_override: Option<AppConfig>,
    in_memory_db: bool,
) -> Result<(ToolContext, Arc<ToolRegistry>, UniversalMcpHandler)> {
    paths.ensure_dirs()?;
    let cfg = config_override.unwrap_or_else(|| load_config(&paths));
    let vision = Arc::new(VisionStore::from_mb(
        cfg.vision_max_memory_mb,
        cfg.vision_ttl_secs,
    ));
    let db = if in_memory_db {
        Arc::new(StateDb::open_in_memory()?)
    } else {
        Arc::new(StateDb::open(&paths.state_db)?)
    };
    let watchers = Arc::new(WatcherManager::new());

    let ctx = ToolContext {
        paths,
        config: Arc::new(RwLock::new(cfg)),
        db,
        vision,
        watchers,
        started_at: Instant::now(),
    };

    let mut registry = ToolRegistry::new();
    tools::register_all_core(&mut registry);

    let registry = Arc::new(registry);
    let handler = UniversalMcpHandler::new(ctx.clone(), Arc::clone(&registry));
    Ok((ctx, registry, handler))
}

pub fn version() -> &'static str {
    APP_VERSION
}
