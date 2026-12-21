//! Compact Accessibility Tree snapshotter mapping visible interactive/semantic
//! nodes to short LLM-friendly refs (`@e1, @e2, ...`) backed by CDP `BackendNodeId`.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::accessibility::{AxNode, AxValue, GetFullAxTreeParams};

#[derive(Debug, Clone)]
pub struct AxNodeRef {
    pub id: String,
    pub backend_node_id: i64,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub depth: usize,
}

#[derive(Debug, Default, Clone)]
pub struct AxIndex {
    pub refs: HashMap<String, AxNodeRef>,
    pub order: Vec<String>,
}

impl AxIndex {
    pub fn get(&self, id: &str) -> Option<&AxNodeRef> {
        self.refs.get(id)
    }

    pub fn len(&self) -> usize {
        self.refs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.refs.is_empty()
    }
}

fn ax_value_to_string(v: Option<&AxValue>) -> Option<String> {
    let val = v?.value.as_ref()?;
    match val {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        serde_json::Value::Bool(b) => Some(b.to_string()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn is_interesting_role(role: &str, name: &str, value: Option<&str>) -> bool {
    matches!(
        role,
        "button"
            | "link"
            | "textbox"
            | "searchbox"
            | "combobox"
            | "listbox"
            | "option"
            | "checkbox"
            | "radio"
            | "switch"
            | "slider"
            | "spinbutton"
            | "tab"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "treeitem"
            | "heading"
            | "summary"
            | "disclosuretriangle"
    ) || (!name.is_empty() && matches!(role, "img" | "alert" | "status" | "dialog" | "navigation"))
        || (value.is_some() && matches!(role, "input" | "select"))
}

fn ax_prop_bool(node: &AxNode, prop_name: &str) -> Option<bool> {
    let props = node.properties.as_ref()?;
    for prop in props {
        if format!("{:?}", prop.name).eq_ignore_ascii_case(prop_name) {
            return prop.value.value.as_ref().and_then(|v| v.as_bool());
        }
    }
    None
}

/// Capture the active page's Accessibility Tree, assigning `@e1..@eN` refs capped at `max_nodes`.
///
/// Returns `(AxIndex, formatted_tree_text, node_count, truncated)`.
pub async fn capture_ax_tree(
    page: &Page,
    max_nodes: usize,
) -> Result<(AxIndex, String, usize, bool)> {
    let cap = max_nodes.clamp(20, 1_000);
    let resp = page
        .execute(GetFullAxTreeParams::default())
        .await
        .context("CDP Accessibility.getFullAXTree failed")?;
    let nodes = &resp.result.nodes;

    let mut by_id: HashMap<&str, &AxNode> = HashMap::with_capacity(nodes.len());
    let mut has_parent: HashSet<&str> = HashSet::new();
    for node in nodes {
        by_id.insert(node.node_id.inner().as_str(), node);
        if let Some(ref child_ids) = node.child_ids {
            for cid in child_ids {
                has_parent.insert(cid.inner().as_str());
            }
        }
    }

    let roots: Vec<&AxNode> = nodes
        .iter()
        .filter(|n| !has_parent.contains(n.node_id.inner().as_str()))
        .collect();

    let mut index = AxIndex::default();
    let mut lines = Vec::new();
    let mut truncated = false;
    let mut counter = 1usize;

    // DFS stack: (node, logical_depth)
    let mut stack: Vec<(&AxNode, usize)> = roots.into_iter().rev().map(|n| (n, 0)).collect();

    while let Some((node, depth)) = stack.pop() {
        let ignored = node.ignored;
        let role = ax_value_to_string(node.role.as_ref())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let name = ax_value_to_string(node.name.as_ref()).unwrap_or_default();
        let value = ax_value_to_string(node.value.as_ref());

        let mut next_depth = depth;
        if !ignored
            && is_interesting_role(&role, &name, value.as_deref())
            && let Some(ref backend_id) = node.backend_dom_node_id
        {
            if index.len() >= cap {
                truncated = true;
                break;
            }
            let id = format!("@e{counter}");
            counter += 1;

            let indent = "  ".repeat(depth.min(8));
            let clean_name: String = name.chars().take(80).collect();
            let mut extras = Vec::new();
            if let Some(ref v) = value {
                let clean_v: String = v.chars().take(50).collect();
                extras.push(format!("value=\"{clean_v}\""));
            }
            if ax_prop_bool(node, "Disabled") == Some(true) {
                extras.push("disabled".to_string());
            }
            if let Some(checked) = ax_prop_bool(node, "Checked") {
                extras.push(format!("checked={checked}"));
            }
            if let Some(selected) = ax_prop_bool(node, "Selected") {
                extras.push(format!("selected={selected}"));
            }
            let extra_str = if extras.is_empty() {
                String::new()
            } else {
                format!(" {}", extras.join(" "))
            };
            lines.push(format!("{indent}{id} [{role}] \"{clean_name}\"{extra_str}"));

            index.order.push(id.clone());
            index.refs.insert(
                id.clone(),
                AxNodeRef {
                    id,
                    backend_node_id: *backend_id.inner(),
                    role,
                    name,
                    value,
                    depth,
                },
            );
            next_depth = depth + 1;
        }

        if let Some(ref child_ids) = node.child_ids {
            for cid in child_ids.iter().rev() {
                if let Some(child) = by_id.get(cid.inner().as_str()) {
                    stack.push((child, next_depth));
                }
            }
        }
    }

    let count = index.len();
    if truncated {
        lines.push(format!("... (truncated at max_nodes={cap})"));
    }
    let formatted = if lines.is_empty() {
        "(no interactive accessibility nodes found)".to_string()
    } else {
        lines.join("\n")
    };
    Ok((index, formatted, count, truncated))
}
