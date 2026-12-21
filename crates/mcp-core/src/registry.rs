//! Tool registry with typed JSON Schema generation and dynamic group filtering.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Instant;

use anyhow::Result;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::config::{AppConfig, AppPaths, ToolGroup, ToolGroupFlags};
use crate::state::StateDb;
use crate::tools::watchers::WatcherManager;
use crate::vision_store::VisionStore;

/// Shared context passed to every MCP tool invocation.
#[derive(Clone)]
pub struct ToolContext {
    pub paths: AppPaths,
    pub config: Arc<RwLock<AppConfig>>,
    pub db: Arc<StateDb>,
    pub vision: Arc<VisionStore>,
    pub watchers: Arc<WatcherManager>,
    pub started_at: Instant,
}

impl ToolContext {
    pub fn config_snapshot(&self) -> AppConfig {
        self.config.read().map(|g| g.clone()).unwrap_or_default()
    }
}

pub type BoxFutureResult = Pin<Box<dyn Future<Output = Result<CallToolResult>> + Send>>;
pub type ToolFn = Arc<dyn Fn(ToolContext, Value) -> BoxFutureResult + Send + Sync>;

pub struct RegisteredTool {
    pub group: ToolGroup,
    pub tool: Tool,
    pub handler: ToolFn,
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: Vec<RegisteredTool>,
    index: HashMap<String, usize>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Generate an MCP JSON Schema object (`{"type": "object", ...}`) from `P`.
    fn schema_for<P: JsonSchema>() -> Arc<JsonObject> {
        let schema = schemars::schema_for!(P);
        let value = serde_json::to_value(schema).unwrap_or_else(|_| serde_json::json!({}));
        let mut obj = match value {
            Value::Object(map) => map,
            _ => JsonObject::new(),
        };
        obj.remove("$schema");
        obj.entry("type".to_string())
            .or_insert_with(|| Value::String("object".to_string()));
        obj.entry("properties".to_string())
            .or_insert_with(|| Value::Object(JsonObject::new()));
        Arc::new(obj)
    }

    /// Register a strongly-typed async tool handler under a toggleable `ToolGroup`.
    pub fn register_async<P, F, Fut>(
        &mut self,
        group: ToolGroup,
        name: &'static str,
        description: &'static str,
        annotations: Option<ToolAnnotations>,
        func: F,
    ) where
        P: DeserializeOwned + JsonSchema + Send + 'static,
        F: Fn(ToolContext, P) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<CallToolResult>> + Send + 'static,
    {
        let mut tool = Tool::new(name, description, Self::schema_for::<P>());
        if let Some(ann) = annotations {
            tool = tool.with_annotations(ann);
        }
        let func = Arc::new(func);
        let handler: ToolFn = Arc::new(move |ctx, args| {
            let func = Arc::clone(&func);
            Box::pin(async move {
                let normalized = match args {
                    Value::Null => Value::Object(serde_json::Map::new()),
                    other => other,
                };
                let parsed: P = match serde_json::from_value(normalized) {
                    Ok(v) => v,
                    Err(err) => {
                        return Ok(text_error(format!("Invalid arguments for '{name}': {err}")));
                    }
                };
                func(ctx, parsed).await
            })
        });

        let idx = self.tools.len();
        self.tools.push(RegisteredTool {
            group,
            tool,
            handler,
        });
        self.index.insert(name.to_string(), idx);
    }

    /// Convenience helper for synchronous tools (runs directly inside `tokio::task::spawn_blocking`).
    pub fn register_sync<P, F>(
        &mut self,
        group: ToolGroup,
        name: &'static str,
        description: &'static str,
        annotations: Option<ToolAnnotations>,
        func: F,
    ) where
        P: DeserializeOwned + JsonSchema + Send + 'static,
        F: Fn(ToolContext, P) -> Result<CallToolResult> + Send + Sync + 'static,
    {
        let func = Arc::new(func);
        self.register_async(group, name, description, annotations, move |ctx, params| {
            let func = Arc::clone(&func);
            async move {
                tokio::task::spawn_blocking(move || func(ctx, params))
                    .await
                    .map_err(|e| anyhow::anyhow!("tool worker join error: {e}"))?
            }
        });
    }

    pub fn is_read_only_tool(entry: &RegisteredTool) -> bool {
        // `http_request` can send POST/PUT/DELETE requests, so exclude it in strict read-only mode.
        if entry.tool.name.as_ref() == "http_request" {
            return false;
        }
        entry
            .tool
            .annotations
            .as_ref()
            .and_then(|a| a.read_only_hint)
            == Some(true)
    }

    pub fn list_enabled(&self, flags: &ToolGroupFlags) -> Vec<Tool> {
        self.list_enabled_filtered(flags, false)
    }

    pub fn list_enabled_filtered(&self, flags: &ToolGroupFlags, read_only_only: bool) -> Vec<Tool> {
        self.tools
            .iter()
            .filter(|t| {
                t.group.is_enabled(flags) && (!read_only_only || Self::is_read_only_tool(t))
            })
            .map(|t| t.tool.clone())
            .collect()
    }

    pub fn get(&self, name: &str) -> Option<&RegisteredTool> {
        self.index.get(name).map(|&idx| &self.tools[idx])
    }

    pub fn total_count(&self) -> usize {
        self.tools.len()
    }

    pub fn counts_by_group(&self) -> HashMap<String, usize> {
        let mut counts = HashMap::new();
        for entry in &self.tools {
            *counts.entry(entry.group.as_str().to_string()).or_insert(0) += 1;
        }
        counts
    }
}

pub fn text_ok(text: impl Into<String>) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text.into())])
}

pub fn json_ok<T: serde::Serialize>(value: &T) -> Result<CallToolResult> {
    let text = serde_json::to_string_pretty(value)?;
    Ok(text_ok(text))
}

pub fn text_error(text: impl Into<String>) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(text.into())])
}

pub fn read_only_ann() -> Option<ToolAnnotations> {
    Some(ToolAnnotations::new().read_only(true).destructive(false))
}

pub fn destructive_ann() -> Option<ToolAnnotations> {
    Some(ToolAnnotations::new().read_only(false).destructive(true))
}
