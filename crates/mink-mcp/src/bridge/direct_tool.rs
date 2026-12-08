use crate::bridge::result::convert_call_tool_result_async;
use crate::bridge::{map_role_scope, resolve_tool_policy};
use crate::config::McpServerConfig;
use crate::manager::{CachedMcpTool, McpHub};
use async_trait::async_trait;
use mink::runtime::CancellationToken;
use mink::runtime::tools::{
    AgentTool, ToolDefinition, ToolError, ToolExecutionContext, ToolOutput, ToolPtcExposure,
};
use serde_json::Value;
use std::sync::Arc;

pub struct McpDirectTool {
    exposed_name: String,
    cached: CachedMcpTool,
    server_config: McpServerConfig,
    hub: Arc<McpHub>,
    session_cancel: CancellationToken,
}

impl McpDirectTool {
    pub fn new(
        exposed_name: String,
        cached: CachedMcpTool,
        server_config: McpServerConfig,
        hub: Arc<McpHub>,
        session_cancel: CancellationToken,
    ) -> Self {
        Self {
            exposed_name,
            cached,
            server_config,
            hub,
            session_cancel,
        }
    }
}

#[async_trait]
impl AgentTool for McpDirectTool {
    fn definition(&self) -> ToolDefinition {
        let description = self
            .cached
            .tool
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| {
                format!(
                    "MCP tool '{}' from server '{}'.",
                    self.cached.tool.name, self.cached.server
                )
            });

        let (approval, execution, mutating, side_effect_exempt) =
            resolve_tool_policy(&self.server_config, self.cached.tool.annotations.as_ref());

        ToolDefinition::new(
            self.exposed_name.clone(),
            description,
            self.cached.normalized_schema.schema.clone(),
        )
        .with_approval(approval)
        .with_execution(execution)
        .with_mutating(mutating)
        .with_side_effect_exempt(side_effect_exempt)
        .with_role_scope(map_role_scope(self.server_config.role_scope))
        .with_ptc_exposure(ToolPtcExposure::Default)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.is_cancelled() || self.session_cancel.is_cancelled() {
            return Err(ToolError::new(format!(
                "MCP tool '{}' cancelled",
                self.exposed_name
            )));
        }

        let result = self
            .hub
            .call_tool(
                &self.cached.server,
                self.cached.tool.name.as_ref(),
                input,
                &self.session_cancel,
                None,
            )
            .await
            .map_err(|err| err.into_tool_error())?;

        convert_call_tool_result_async(result, ctx.cwd().to_path_buf()).await
    }
}
