//! Dedicated STA-threaded Windows UI Automation (`uiautomation 0.26`).
//!
//! All COM `UIElement` pointers live strictly on the single STA worker thread;
//! only plain JSON/strings cross threads. `uia_index` enforces `max_depth`,
//! `max_nodes` (~250–300 default), and `exclude_offscreen` filtering so heavy
//! Chrome/Electron windows stay fast and token-efficient.

use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use mcp_core::config::ToolGroup;
use mcp_core::registry::{ToolRegistry, destructive_ann, json_ok, read_only_ann};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::windows_mgmt::resolve_target_window;

enum UiaCommand {
    Index {
        hwnd: Option<isize>,
        max_depth: usize,
        max_nodes: usize,
        exclude_offscreen: bool,
        reply: oneshot::Sender<Result<Value>>,
    },
    Find {
        hwnd: Option<isize>,
        name_contains: Option<String>,
        control_type: Option<String>,
        automation_id: Option<String>,
        max_depth: usize,
        max_results: usize,
        exclude_offscreen: bool,
        reply: oneshot::Sender<Result<Value>>,
    },
    ElementInfo {
        id: String,
        reply: oneshot::Sender<Result<Value>>,
    },
    ElementAction {
        id: String,
        action: String,
        value: Option<String>,
        reply: oneshot::Sender<Result<Value>>,
    },
    Wait {
        hwnd: Option<isize>,
        name_contains: Option<String>,
        control_type: Option<String>,
        automation_id: Option<String>,
        state: String,
        timeout_ms: u64,
        reply: oneshot::Sender<Result<Value>>,
    },
}

/// Thread-safe handle communicating with the single STA UI Automation thread.
#[derive(Clone)]
pub struct UiaWorker {
    tx: mpsc::Sender<UiaCommand>,
}

impl UiaWorker {
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel::<UiaCommand>();
        std::thread::Builder::new()
            .name("uia-sta-worker".to_string())
            .spawn(move || sta_loop(rx))
            .expect("failed to spawn UIA STA worker thread");
        Self { tx }
    }

    async fn send<F>(&self, build: F) -> Result<Value>
    where
        F: FnOnce(oneshot::Sender<Result<Value>>) -> UiaCommand,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(build(reply_tx))
            .map_err(|_| anyhow::anyhow!("UIA STA worker thread stopped"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("UIA STA worker dropped reply"))?
    }
}

#[cfg(windows)]
fn sta_loop(rx: mpsc::Receiver<UiaCommand>) {
    use uiautomation::patterns::{UIInvokePattern, UITogglePattern, UIValuePattern};
    use uiautomation::{UIAutomation, UIElement};

    let auto = match UIAutomation::new() {
        Ok(a) => a,
        Err(e) => {
            tracing::error!("UIAutomation::new failed on STA thread: {e}");
            while let Ok(cmd) = rx.recv() {
                let err = || Err(anyhow::anyhow!("UIAutomation initialization failed: {e}"));
                match cmd {
                    UiaCommand::Index { reply, .. }
                    | UiaCommand::Find { reply, .. }
                    | UiaCommand::ElementInfo { reply, .. }
                    | UiaCommand::ElementAction { reply, .. }
                    | UiaCommand::Wait { reply, .. } => {
                        let _ = reply.send(err());
                    }
                }
            }
            return;
        }
    };

    let mut index: HashMap<String, UIElement> = HashMap::new();
    let mut next_id = 1usize;

    let get_root = |hwnd: Option<isize>| -> Result<UIElement> {
        if let Some(h) = hwnd {
            auto.element_from_handle(uiautomation::types::Handle::from(h))
                .context("element_from_handle failed")
        } else {
            auto.get_focused_element()
                .or_else(|_| auto.get_root_element())
                .context("failed to acquire foreground/root UIA element")
        }
    };

    let elem_summary = |el: &UIElement| -> Value {
        let name = el.get_name().unwrap_or_default();
        let ctype = el
            .get_control_type()
            .map(|c| format!("{c:?}"))
            .unwrap_or_default();
        let aid = el.get_automation_id().unwrap_or_default();
        let cls = el.get_classname().unwrap_or_default();
        let enabled = el.is_enabled().unwrap_or(true);
        let offscreen = el.is_offscreen().unwrap_or(false);
        let rect = el.get_bounding_rectangle().ok().map(|r| {
            json!({
                "x": r.get_left(),
                "y": r.get_top(),
                "w": (r.get_right() - r.get_left()).max(0),
                "h": (r.get_bottom() - r.get_top()).max(0),
            })
        });
        let value = el
            .get_pattern::<UIValuePattern>()
            .ok()
            .and_then(|vp| vp.get_value().ok());
        json!({
            "name": name,
            "control_type": ctype,
            "automation_id": aid,
            "class_name": cls,
            "enabled": enabled,
            "offscreen": offscreen,
            "rect": rect,
            "value": value,
        })
    };

    let is_offscreen_or_empty = |el: &UIElement| -> bool {
        if el.is_offscreen().unwrap_or(false) {
            return true;
        }
        if let Ok(r) = el.get_bounding_rectangle() {
            let w = r.get_right() - r.get_left();
            let h = r.get_bottom() - r.get_top();
            if w <= 0 || h <= 0 {
                return true;
            }
        }
        false
    };

    let matches_query = |el: &UIElement,
                         name_contains: &Option<String>,
                         control_type: &Option<String>,
                         automation_id: &Option<String>|
     -> bool {
        if let Some(nc) = name_contains {
            let n = el.get_name().unwrap_or_default().to_lowercase();
            if !n.contains(&nc.to_lowercase()) {
                return false;
            }
        }
        if let Some(ct) = control_type {
            let c = el
                .get_control_type()
                .map(|c| format!("{c:?}").to_lowercase())
                .unwrap_or_default();
            if !c.contains(&ct.to_lowercase()) {
                return false;
            }
        }
        if let Some(aid) = automation_id {
            let a = el.get_automation_id().unwrap_or_default().to_lowercase();
            if !a.contains(&aid.to_lowercase()) {
                return false;
            }
        }
        true
    };

    let walk_tree = |root: UIElement,
                     max_depth: usize,
                     max_nodes: usize,
                     exclude_offscreen: bool|
     -> (Vec<(usize, UIElement)>, usize, bool) {
        let mut results = Vec::new();
        let mut skipped_offscreen = 0usize;
        let mut truncated = false;
        let mut stack: Vec<(usize, UIElement)> = vec![(0, root)];

        while let Some((depth, el)) = stack.pop() {
            if results.len() >= max_nodes {
                truncated = true;
                break;
            }
            if depth > 0 && exclude_offscreen && is_offscreen_or_empty(&el) {
                skipped_offscreen += 1;
                continue;
            }
            let clone_for_store = el.clone();
            results.push((depth, clone_for_store));

            if depth >= max_depth {
                continue;
            }
            if let Ok(walker) = auto.get_control_view_walker()
                && let Ok(mut child) = walker.get_first_child(&el)
            {
                let mut children = Vec::new();
                loop {
                    children.push(child.clone());
                    if children.len() >= 256 {
                        break;
                    }
                    match walker.get_next_sibling(&child) {
                        Ok(sib) => child = sib,
                        Err(_) => break,
                    }
                }
                for ch in children.into_iter().rev() {
                    stack.push((depth + 1, ch));
                }
            }
        }
        (results, skipped_offscreen, truncated)
    };

    while let Ok(cmd) = rx.recv() {
        match cmd {
            UiaCommand::Index {
                hwnd,
                max_depth,
                max_nodes,
                exclude_offscreen,
                reply,
            } => {
                let res = (|| -> Result<Value> {
                    let root = get_root(hwnd)?;
                    let (nodes, skipped_offscreen, truncated) =
                        walk_tree(root, max_depth, max_nodes, exclude_offscreen);
                    index.clear();
                    next_id = 1;
                    let mut tree_lines = Vec::with_capacity(nodes.len());
                    let mut entries = Vec::with_capacity(nodes.len());
                    for (depth, el) in nodes {
                        let id = format!("@u{next_id}");
                        next_id += 1;
                        let name = el.get_name().unwrap_or_default();
                        let ctype = el
                            .get_control_type()
                            .map(|c| format!("{c:?}"))
                            .unwrap_or_default();
                        let indent = "  ".repeat(depth.min(12));
                        let clean_name: String = name.chars().take(80).collect();
                        tree_lines.push(format!("{indent}{id} [{ctype}] \"{clean_name}\""));
                        let mut info = elem_summary(&el);
                        info["id"] = json!(id);
                        info["depth"] = json!(depth);
                        entries.push(info);
                        index.insert(id, el);
                    }
                    Ok(json!({
                        "indexed_count": entries.len(),
                        "skipped_offscreen": skipped_offscreen,
                        "truncated": truncated,
                        "max_depth": max_depth,
                        "max_nodes": max_nodes,
                        "exclude_offscreen": exclude_offscreen,
                        "tree": tree_lines.join("\n"),
                    }))
                })();
                let _ = reply.send(res);
            }
            UiaCommand::Find {
                hwnd,
                name_contains,
                control_type,
                automation_id,
                max_depth,
                max_results,
                exclude_offscreen,
                reply,
            } => {
                let res = (|| -> Result<Value> {
                    let root = get_root(hwnd)?;
                    let (nodes, _, _) = walk_tree(root, max_depth, 600, exclude_offscreen);
                    let mut found = Vec::new();
                    for (_depth, el) in nodes {
                        if matches_query(&el, &name_contains, &control_type, &automation_id) {
                            let id = format!("@u{next_id}");
                            next_id += 1;
                            let mut info = elem_summary(&el);
                            info["id"] = json!(id);
                            index.insert(id, el);
                            found.push(info);
                            if found.len() >= max_results {
                                break;
                            }
                        }
                    }
                    Ok(json!({ "count": found.len(), "matches": found }))
                })();
                let _ = reply.send(res);
            }
            UiaCommand::ElementInfo { id, reply } => {
                let res = index
                    .get(&id)
                    .map(|el| {
                        let mut info = elem_summary(el);
                        info["id"] = json!(id);
                        info
                    })
                    .with_context(|| {
                        format!("Unknown UIA element id '{id}'. Run uia_index or uia_find first.")
                    });
                let _ = reply.send(res);
            }
            UiaCommand::ElementAction {
                id,
                action,
                value,
                reply,
            } => {
                let res = (|| -> Result<Value> {
                    let el = index.get(&id).with_context(|| {
                        format!("Unknown UIA element id '{id}'. Run uia_index or uia_find first.")
                    })?;
                    match action.to_ascii_lowercase().as_str() {
                        "invoke" => {
                            let pat = el
                                .get_pattern::<UIInvokePattern>()
                                .context("Element does not support InvokePattern")?;
                            pat.invoke().context("Invoke failed")?;
                            Ok(json!({ "id": id, "action": "invoke", "ok": true }))
                        }
                        "click" => {
                            el.click().context("UIElement::click failed")?;
                            Ok(json!({ "id": id, "action": "click", "ok": true }))
                        }
                        "focus" => {
                            el.set_focus().context("UIElement::set_focus failed")?;
                            Ok(json!({ "id": id, "action": "focus", "ok": true }))
                        }
                        "get_value" => {
                            let pat = el
                                .get_pattern::<UIValuePattern>()
                                .context("Element does not support ValuePattern")?;
                            let v = pat.get_value().context("get_value failed")?;
                            Ok(json!({ "id": id, "action": "get_value", "value": v }))
                        }
                        "set_value" => {
                            let text = value.context("set_value requires 'value'")?;
                            let pat = el
                                .get_pattern::<UIValuePattern>()
                                .context("Element does not support ValuePattern")?;
                            pat.set_value(&text).context("set_value failed")?;
                            Ok(json!({ "id": id, "action": "set_value", "ok": true }))
                        }
                        "toggle" => {
                            let pat = el
                                .get_pattern::<UITogglePattern>()
                                .context("Element does not support TogglePattern")?;
                            pat.toggle().context("toggle failed")?;
                            Ok(json!({ "id": id, "action": "toggle", "ok": true }))
                        }
                        other => bail!("Unsupported UIA action '{other}'"),
                    }
                })();
                let _ = reply.send(res);
            }
            UiaCommand::Wait {
                hwnd,
                name_contains,
                control_type,
                automation_id,
                state,
                timeout_ms,
                reply,
            } => {
                let res = (|| -> Result<Value> {
                    let deadline = Instant::now() + Duration::from_millis(timeout_ms.min(30_000));
                    let want_present = !state.eq_ignore_ascii_case("gone");
                    loop {
                        let found_any = if let Ok(root) = get_root(hwnd) {
                            let (nodes, _, _) = walk_tree(root, 6, 300, true);
                            nodes.into_iter().any(|(_, el)| {
                                matches_query(&el, &name_contains, &control_type, &automation_id)
                            })
                        } else {
                            false
                        };
                        if found_any == want_present {
                            return Ok(json!({
                                "matched": true,
                                "state": state,
                            }));
                        }
                        if Instant::now() >= deadline {
                            return Ok(json!({
                                "matched": false,
                                "state": state,
                                "timed_out": true,
                            }));
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                })();
                let _ = reply.send(res);
            }
        }
    }
}

#[cfg(not(windows))]
fn sta_loop(rx: mpsc::Receiver<UiaCommand>) {
    while let Ok(cmd) = rx.recv() {
        let err = || Err(anyhow::anyhow!("UI Automation is Windows-only"));
        match cmd {
            UiaCommand::Index { reply, .. }
            | UiaCommand::Find { reply, .. }
            | UiaCommand::ElementInfo { reply, .. }
            | UiaCommand::ElementAction { reply, .. }
            | UiaCommand::Wait { reply, .. } => {
                let _ = reply.send(err());
            }
        }
    }
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct UiaIndexParams {
    pub hwnd: Option<String>,
    pub title_contains: Option<String>,
    /// Max traversal depth (default 8, max 20).
    pub max_depth: Option<usize>,
    /// Max indexed nodes (default 280, max 1000).
    pub max_nodes: Option<usize>,
    /// Skip offscreen and zero-area elements (default true).
    #[serde(default = "default_true")]
    pub exclude_offscreen: bool,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct UiaFindParams {
    pub hwnd: Option<String>,
    pub title_contains: Option<String>,
    pub name_contains: Option<String>,
    pub control_type: Option<String>,
    pub automation_id: Option<String>,
    pub max_depth: Option<usize>,
    pub max_results: Option<usize>,
    #[serde(default = "default_true")]
    pub exclude_offscreen: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UiaElementInfoParams {
    /// Element ID returned by `uia_index` or `uia_find` (e.g. `@u3`).
    pub id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct UiaElementActionParams {
    pub id: String,
    /// `invoke`, `click`, `focus`, `get_value`, `set_value`, or `toggle`.
    pub action: String,
    pub value: Option<String>,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct UiaWaitParams {
    pub hwnd: Option<String>,
    pub title_contains: Option<String>,
    pub name_contains: Option<String>,
    pub control_type: Option<String>,
    pub automation_id: Option<String>,
    /// `present` (default) or `gone`.
    pub state: Option<String>,
    pub timeout_ms: Option<u64>,
}

fn default_true() -> bool {
    true
}

pub fn register(registry: &mut ToolRegistry, worker: UiaWorker) {
    let w = worker.clone();
    registry.register_async(
        ToolGroup::WinUi,
        "uia_index",
        "Index a window's UI Automation tree into compact @u1..@uN IDs (with max_depth, max_nodes, and offscreen filtering).",
        read_only_ann(),
        move |_ctx, p: UiaIndexParams| {
            let w = w.clone();
            async move {
                let target_hwnd = if p.hwnd.is_some() || p.title_contains.is_some() {
                    Some(
                        resolve_target_window(p.hwnd.as_deref(), p.title_contains.as_deref())
                            .context("Target window not found")?
                            .hwnd,
                    )
                } else {
                    None
                };
                let out = w
                    .send(|reply| UiaCommand::Index {
                        hwnd: target_hwnd,
                        max_depth: p.max_depth.unwrap_or(8).clamp(1, 20),
                        max_nodes: p.max_nodes.unwrap_or(280).clamp(1, 1_000),
                        exclude_offscreen: p.exclude_offscreen,
                        reply,
                    })
                    .await?;
                json_ok(&out)
            }
        },
    );

    let w = worker.clone();
    registry.register_async(
        ToolGroup::WinUi,
        "uia_find",
        "Search UI Automation elements in a window and assign @uN IDs to matching elements.",
        read_only_ann(),
        move |_ctx, p: UiaFindParams| {
            let w = w.clone();
            async move {
                let target_hwnd = if p.hwnd.is_some() || p.title_contains.is_some() {
                    Some(
                        resolve_target_window(p.hwnd.as_deref(), p.title_contains.as_deref())
                            .context("Target window not found")?
                            .hwnd,
                    )
                } else {
                    None
                };
                let out = w
                    .send(|reply| UiaCommand::Find {
                        hwnd: target_hwnd,
                        name_contains: p.name_contains,
                        control_type: p.control_type,
                        automation_id: p.automation_id,
                        max_depth: p.max_depth.unwrap_or(8).clamp(1, 20),
                        max_results: p.max_results.unwrap_or(30).clamp(1, 200),
                        exclude_offscreen: p.exclude_offscreen,
                        reply,
                    })
                    .await?;
                json_ok(&out)
            }
        },
    );

    let w = worker.clone();
    registry.register_async(
        ToolGroup::WinUi,
        "uia_element_info",
        "Inspect properties of an indexed UI Automation element (@uN).",
        read_only_ann(),
        move |_ctx, p: UiaElementInfoParams| {
            let w = w.clone();
            async move {
                let out = w
                    .send(|reply| UiaCommand::ElementInfo { id: p.id, reply })
                    .await?;
                json_ok(&out)
            }
        },
    );

    let w = worker.clone();
    registry.register_async(
        ToolGroup::WinUi,
        "uia_element_action",
        "Run an action (`invoke`, `click`, `focus`, `get_value`, `set_value`, `toggle`) on an indexed @uN element.",
        destructive_ann(),
        move |_ctx, p: UiaElementActionParams| {
            let w = w.clone();
            async move {
                let out = w
                    .send(|reply| UiaCommand::ElementAction {
                        id: p.id,
                        action: p.action,
                        value: p.value,
                        reply,
                    })
                    .await?;
                json_ok(&out)
            }
        },
    );

    let w = worker;
    registry.register_async(
        ToolGroup::WinUi,
        "uia_wait",
        "Wait for a UI Automation element matching criteria to become present or gone.",
        read_only_ann(),
        move |_ctx, p: UiaWaitParams| {
            let w = w.clone();
            async move {
                let target_hwnd = if p.hwnd.is_some() || p.title_contains.is_some() {
                    Some(
                        resolve_target_window(p.hwnd.as_deref(), p.title_contains.as_deref())
                            .context("Target window not found")?
                            .hwnd,
                    )
                } else {
                    None
                };
                let out = w
                    .send(|reply| UiaCommand::Wait {
                        hwnd: target_hwnd,
                        name_contains: p.name_contains,
                        control_type: p.control_type,
                        automation_id: p.automation_id,
                        state: p.state.unwrap_or_else(|| "present".to_string()),
                        timeout_ms: p.timeout_ms.unwrap_or(5_000).clamp(100, 30_000),
                        reply,
                    })
                    .await?;
                json_ok(&out)
            }
        },
    );
}
