//! `rmcp::ServerHandler` implementation backed by `ToolRegistry` with dynamic
//! tool-group filtering and SQLite audit logging.

use std::sync::Arc;
use std::time::Instant;

use rmcp::ErrorData as McpError;
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use serde_json::Value;

use crate::config::APP_VERSION;
use crate::registry::{ToolContext, ToolRegistry, text_error};

#[derive(Clone)]
pub struct UniversalMcpHandler {
    pub ctx: ToolContext,
    pub registry: Arc<ToolRegistry>,
}

impl UniversalMcpHandler {
    pub fn new(ctx: ToolContext, registry: Arc<ToolRegistry>) -> Self {
        Self { ctx, registry }
    }

    pub fn enabled_tool_count(&self) -> usize {
        let cfg = self.ctx.config_snapshot();
        self.registry
            .list_enabled_filtered(&cfg.enabled_groups, cfg.read_only_mode)
            .len()
    }
}

fn summarize_result(res: &CallToolResult) -> String {
    for block in &res.content {
        if let Some(text) = block.as_text() {
            let line = text.text.lines().next().unwrap_or("").trim();
            if !line.is_empty() {
                return line.chars().take(180).collect();
            }
        }
    }
    if res.is_error == Some(true) {
        "error".to_string()
    } else {
        "ok".to_string()
    }
}

impl ServerHandler for UniversalMcpHandler {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("universal-os-mcp", APP_VERSION))
            .with_instructions(
                "Universal OS MCP v3 (Rust): Windows automation, files, git, archives, network, and watchers.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let cfg = self.ctx.config_snapshot();
        let tools = self
            .registry
            .list_enabled_filtered(&cfg.enabled_groups, cfg.read_only_mode);
        Ok(ListToolsResult::with_all_items(tools))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        let cfg = self.ctx.config_snapshot();
        let entry = self.registry.get(name)?;
        if entry.group.is_enabled(&cfg.enabled_groups)
            && (!cfg.read_only_mode || ToolRegistry::is_read_only_tool(entry))
        {
            Some(entry.tool.clone())
        } else {
            None
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.as_ref().to_string();
        let started = Instant::now();

        let Some(entry) = self.registry.get(&name) else {
            let _ = self
                .ctx
                .db
                .record_audit(&name, "unknown", 0, false, "unknown tool");
            return Err(McpError::invalid_params(
                format!("Unknown tool: {name}"),
                None,
            ));
        };

        let group = entry.group;
        let cfg = self.ctx.config_snapshot();
        if !group.is_enabled(&cfg.enabled_groups) {
            let msg = format!(
                "Tool '{name}' belongs to group '{}' which is disabled in configuration.",
                group.as_str()
            );
            let _ = self
                .ctx
                .db
                .record_audit(&name, group.as_str(), 0, false, &msg);
            return Ok(CallToolResult::error(vec![ContentBlock::text(msg)]).into());
        }
        if cfg.read_only_mode && !ToolRegistry::is_read_only_tool(entry) {
            let msg = format!(
                "Tool '{name}' is blocked because Read-Only mode is enabled in configuration."
            );
            let _ = self
                .ctx
                .db
                .record_audit(&name, group.as_str(), 0, false, &msg);
            return Ok(CallToolResult::error(vec![ContentBlock::text(msg)]).into());
        }

        let args_value = match request.arguments {
            Some(map) => Value::Object(map),
            None => Value::Object(serde_json::Map::new()),
        };

        let outcome = (entry.handler)(self.ctx.clone(), args_value).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let result = match outcome {
            Ok(res) => res,
            Err(err) => text_error(format!("Tool '{name}' failed: {err:#}")),
        };

        let ok = result.is_error != Some(true);
        let summary = summarize_result(&result);
        if let Err(err) = self
            .ctx
            .db
            .record_audit(&name, group.as_str(), elapsed_ms, ok, &summary)
        {
            tracing::warn!("failed to write audit log for {name}: {err}");
        }

        Ok(result.into())
    }
}
