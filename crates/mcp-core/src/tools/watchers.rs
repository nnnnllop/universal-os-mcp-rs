//! Lightweight file/directory (`notify 9`) and TCP port watchers with ring-buffered events.

use std::collections::{HashMap, VecDeque};
use std::net::TcpStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, bail};
use chrono::Utc;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::config::ToolGroup;
use crate::registry::{ToolContext, ToolRegistry, json_ok, read_only_ann};

const MAX_EVENTS_PER_WATCHER: usize = 500;

#[derive(Debug, Clone, Serialize)]
pub struct WatchEvent {
    pub ts: String,
    pub kind: String,
    pub detail: String,
}

struct WatcherEntry {
    kind: String,
    target: String,
    events: Arc<Mutex<VecDeque<WatchEvent>>>,
    _fs_watcher: Option<RecommendedWatcher>,
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Default)]
pub struct WatcherManager {
    watchers: Mutex<HashMap<String, WatcherEntry>>,
}

impl WatcherManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn count(&self) -> usize {
        self.watchers.lock().map(|m| m.len()).unwrap_or(0)
    }

    pub fn create_fs(&self, target: &str, recursive: bool) -> Result<String> {
        let path = Path::new(target);
        if !path.exists() {
            bail!("Watch target does not exist: {target}");
        }
        let id = Uuid::new_v4().simple().to_string()[..12].to_string();
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let events_cb = Arc::clone(&events);

        let mut watcher =
            notify::recommended_watcher(move |res: std::result::Result<Event, notify::Error>| {
                if let Ok(evt) = res
                    && let Ok(mut q) = events_cb.lock()
                {
                    let paths = evt
                        .paths
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    q.push_back(WatchEvent {
                        ts: Utc::now().to_rfc3339(),
                        kind: format!("{:?}", evt.kind),
                        detail: paths,
                    });
                    while q.len() > MAX_EVENTS_PER_WATCHER {
                        q.pop_front();
                    }
                }
            })?;

        let mode = if recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        watcher.watch(path, mode)?;

        let mut guard = self
            .watchers
            .lock()
            .map_err(|_| anyhow::anyhow!("watcher lock poisoned"))?;
        guard.insert(
            id.clone(),
            WatcherEntry {
                kind: "fs".to_string(),
                target: target.to_string(),
                events,
                _fs_watcher: Some(watcher),
                stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        );
        Ok(id)
    }

    pub fn create_port(&self, target: &str, interval_ms: u64) -> Result<String> {
        let port: u16 = target
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("Port watcher target must be a valid TCP port"))?;
        let id = Uuid::new_v4().simple().to_string()[..12].to_string();
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let events_bg = Arc::clone(&events);
        let stop_bg = Arc::clone(&stop_flag);
        let sleep_dur = Duration::from_millis(interval_ms.clamp(250, 10_000));

        std::thread::spawn(move || {
            let mut last_open: Option<bool> = None;
            while !stop_bg.load(std::sync::atomic::Ordering::Relaxed) {
                let open = TcpStream::connect_timeout(
                    &([127, 0, 0, 1], port).into(),
                    Duration::from_millis(300),
                )
                .is_ok();
                if last_open != Some(open) {
                    last_open = Some(open);
                    if let Ok(mut q) = events_bg.lock() {
                        q.push_back(WatchEvent {
                            ts: Utc::now().to_rfc3339(),
                            kind: if open { "port_open" } else { "port_closed" }.to_string(),
                            detail: format!("127.0.0.1:{port}"),
                        });
                        while q.len() > MAX_EVENTS_PER_WATCHER {
                            q.pop_front();
                        }
                    }
                }
                std::thread::sleep(sleep_dur);
            }
        });

        let mut guard = self
            .watchers
            .lock()
            .map_err(|_| anyhow::anyhow!("watcher lock poisoned"))?;
        guard.insert(
            id.clone(),
            WatcherEntry {
                kind: "port".to_string(),
                target: target.to_string(),
                events,
                _fs_watcher: None,
                stop_flag,
            },
        );
        Ok(id)
    }

    pub fn list(&self) -> Vec<serde_json::Value> {
        let Ok(guard) = self.watchers.lock() else {
            return Vec::new();
        };
        guard
            .iter()
            .map(|(id, w)| {
                let buffered = w.events.lock().map(|q| q.len()).unwrap_or(0);
                json!({
                    "id": id,
                    "kind": w.kind,
                    "target": w.target,
                    "buffered_events": buffered,
                })
            })
            .collect()
    }

    pub fn events(&self, id: &str, drain: bool, stop: bool) -> Result<Vec<WatchEvent>> {
        let mut guard = self
            .watchers
            .lock()
            .map_err(|_| anyhow::anyhow!("watcher lock poisoned"))?;
        let Some(entry) = guard.get(id) else {
            bail!("Unknown watcher id: {id}");
        };
        let items: Vec<WatchEvent> = {
            let mut q = entry
                .events
                .lock()
                .map_err(|_| anyhow::anyhow!("event lock poisoned"))?;
            if drain {
                q.drain(..).collect()
            } else {
                q.iter().cloned().collect()
            }
        };
        if stop {
            entry
                .stop_flag
                .store(true, std::sync::atomic::Ordering::Relaxed);
            guard.remove(id);
        }
        Ok(items)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WatchCreateParams {
    /// Watcher kind: `fs` (file/directory) or `port` (localhost TCP port).
    pub kind: String,
    /// File/dir path (for `fs`) or TCP port number (for `port`).
    pub target: String,
    #[serde(default = "default_true")]
    pub recursive: bool,
    pub interval_ms: Option<u64>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct WatchListParams {}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WatchEventsParams {
    pub id: String,
    /// Remove returned events from the buffer (default true).
    #[serde(default = "default_true")]
    pub drain: bool,
    /// Stop and remove the watcher after reading events (default false).
    #[serde(default)]
    pub stop: bool,
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_sync(
        ToolGroup::Watchers,
        "watch_create",
        "Create a file/directory (`fs`) or localhost TCP port (`port`) watcher.",
        read_only_ann(),
        |ctx: ToolContext, p: WatchCreateParams| {
            let id = match p.kind.as_str() {
                "fs" | "file" | "directory" => ctx.watchers.create_fs(&p.target, p.recursive)?,
                "port" => ctx
                    .watchers
                    .create_port(&p.target, p.interval_ms.unwrap_or(1000))?,
                other => bail!("Unsupported watcher kind '{other}'. Use 'fs' or 'port'."),
            };
            json_ok(&json!({ "id": id, "kind": p.kind, "target": p.target }))
        },
    );

    registry.register_sync(
        ToolGroup::Watchers,
        "watch_list",
        "List all active watchers and their buffered event counts.",
        read_only_ann(),
        |ctx: ToolContext, _p: WatchListParams| {
            let items = ctx.watchers.list();
            json_ok(&json!({ "count": items.len(), "watchers": items }))
        },
    );

    registry.register_sync(
        ToolGroup::Watchers,
        "watch_events",
        "Read buffered events from a watcher; optionally drain or stop it.",
        read_only_ann(),
        |ctx: ToolContext, p: WatchEventsParams| {
            let items = ctx.watchers.events(&p.id, p.drain, p.stop)?;
            json_ok(&json!({
                "id": p.id,
                "stopped": p.stop,
                "count": items.len(),
                "events": items,
            }))
        },
    );
}
