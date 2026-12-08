use crate::bridge::result::{
    convert_call_tool_result_async, render_prompt_result_async, render_read_resource_result_async,
};
use crate::manager::{McpHub, MetaServerAvailability};
use async_trait::async_trait;
use mink::runtime::CancellationToken;
use mink::runtime::tools::{
    AgentTool, ApprovalTier, ToolDefinition, ToolError, ToolExecutionContext, ToolExecutionMode,
    ToolOutput, ToolRoleScope,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

const DEFAULT_SEARCH_LIMIT: usize = 20;

/// The compact meta-tool names this module registers.
///
/// Hosts that put MCP tools into an allow-list must use these constants: a
/// name in `enabled_tools` without a registered tool fails session creation
/// with `unknown tool`.
pub const META_TOOL_NAMES: [&str; 5] = [
    "McpSearchTools",
    "McpCallTool",
    "McpListResources",
    "McpReadResource",
    "McpGetPrompt",
];

pub struct McpSearchTools {
    hub: Arc<McpHub>,
    session_cancel: CancellationToken,
    role_scope: ToolRoleScope,
}

impl McpSearchTools {
    pub fn new(hub: Arc<McpHub>, session_cancel: CancellationToken) -> Self {
        Self {
            hub,
            session_cancel,
            role_scope: ToolRoleScope::PrimaryAndSubAgent,
        }
    }

    pub fn with_role_scope(mut self, role_scope: ToolRoleScope) -> Self {
        self.role_scope = role_scope;
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchToolsArgs {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    include_direct: Option<bool>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl AgentTool for McpSearchTools {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "McpSearchTools",
            "Search available MCP tools and inspect their input schemas before calling McpCallTool.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keyword to match against tool name, description, or server name" },
                    "server": { "type": "string", "description": "Optional MCP server name filter" },
                    "include_direct": { "type": "boolean", "description": "Include tools already exposed directly (default false)" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Maximum number of results (default 20)" }
                },
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Read)
        .with_execution(ToolExecutionMode::ParallelReadOnly)
        .with_mutating(false)
        .with_side_effect_exempt(true)
        .with_role_scope(self.role_scope)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.is_cancelled() || self.session_cancel.is_cancelled() {
            return Err(ToolError::new("McpSearchTools cancelled"));
        }
        let args: SearchToolsArgs = serde_json::from_value(input)
            .map_err(|e| ToolError::argument(format!("invalid arguments: {e}")))?;
        let limit = args.limit.unwrap_or(DEFAULT_SEARCH_LIMIT).clamp(1, 50);
        let meta_only = !args.include_direct.unwrap_or(false);
        let found = self
            .hub
            .search_tools(
                args.query.as_deref(),
                args.server.as_deref(),
                meta_only,
                limit,
            )
            .await
            .map_err(|e| ToolError::new(format!("{e:#}")))?;

        let items: Vec<Value> = found
            .iter()
            .map(|c| {
                json!({
                    "server": c.server,
                    "tool": c.tool.name,
                    "description": c.tool.description,
                    "input_schema": c.tool.schema_as_json_value(),
                })
            })
            .collect();
        let structured = json!({ "tools": items });
        let text = if items.is_empty() {
            "No matching MCP tools found.".to_string()
        } else {
            serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string())
        };
        Ok(ToolOutput::text(text).with_structured_value(structured))
    }
}

pub struct McpCallTool {
    hub: Arc<McpHub>,
    session_cancel: CancellationToken,
    role_scope: ToolRoleScope,
}

impl McpCallTool {
    pub fn new(hub: Arc<McpHub>, session_cancel: CancellationToken) -> Self {
        Self {
            hub,
            session_cancel,
            role_scope: ToolRoleScope::PrimaryOnly,
        }
    }

    pub fn with_role_scope(mut self, role_scope: ToolRoleScope) -> Self {
        self.role_scope = role_scope;
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallToolArgs {
    server: String,
    tool: String,
    #[serde(default)]
    arguments: Value,
}

#[async_trait]
impl AgentTool for McpCallTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "McpCallTool",
            "Invoke an MCP tool discovered via McpSearchTools.",
            json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP server name" },
                    "tool": { "type": "string", "description": "MCP tool name on that server" },
                    "arguments": { "type": "object", "description": "JSON arguments object for the MCP tool" }
                },
                "required": ["server", "tool"],
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Exec)
        .with_execution(ToolExecutionMode::Sequential)
        .with_mutating(true)
        .with_side_effect_exempt(false)
        .with_role_scope(self.role_scope)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.is_cancelled() || self.session_cancel.is_cancelled() {
            return Err(ToolError::new("McpCallTool cancelled"));
        }
        let args: CallToolArgs = serde_json::from_value(input)
            .map_err(|e| ToolError::argument(format!("invalid arguments: {e}")))?;
        let arguments = if args.arguments.is_null() {
            Value::Object(Default::default())
        } else {
            args.arguments
        };
        match self.hub.meta_server_availability(&args.server) {
            MetaServerAvailability::Connected => {}
            MetaServerAvailability::Unavailable(msg) => {
                return Err(ToolError::new(msg));
            }
            MetaServerAvailability::NotMeta => {
                return Err(ToolError::argument(format!(
                    "MCP server '{}' is not exposed via Meta mode",
                    args.server
                )));
            }
        }
        let result = self
            .hub
            .call_tool(
                &args.server,
                &args.tool,
                arguments,
                &self.session_cancel,
                None,
            )
            .await
            .map_err(|e| e.into_tool_error())?;
        convert_call_tool_result_async(result, ctx.cwd().to_path_buf()).await
    }
}

pub struct McpListResources {
    hub: Arc<McpHub>,
    session_cancel: CancellationToken,
    role_scope: ToolRoleScope,
}

impl McpListResources {
    pub fn new(hub: Arc<McpHub>, session_cancel: CancellationToken) -> Self {
        Self {
            hub,
            session_cancel,
            role_scope: ToolRoleScope::PrimaryAndSubAgent,
        }
    }

    pub fn with_role_scope(mut self, role_scope: ToolRoleScope) -> Self {
        self.role_scope = role_scope;
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ServerFilterArgs {
    #[serde(default)]
    server: Option<String>,
}

#[async_trait]
impl AgentTool for McpListResources {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "McpListResources",
            "List MCP resources and resource templates exposed by connected MCP servers.",
            json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "Optional MCP server name filter" }
                },
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Read)
        .with_execution(ToolExecutionMode::ParallelReadOnly)
        .with_mutating(false)
        .with_side_effect_exempt(true)
        .with_role_scope(self.role_scope)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.is_cancelled() || self.session_cancel.is_cancelled() {
            return Err(ToolError::new("McpListResources cancelled"));
        }
        let args: ServerFilterArgs = serde_json::from_value(input)
            .map_err(|e| ToolError::argument(format!("invalid arguments: {e}")))?;
        let resources = self
            .hub
            .list_resources(args.server.as_deref(), &self.session_cancel)
            .await
            .map_err(|e| ToolError::new(format!("{e:#}")))?;
        let templates = self
            .hub
            .list_resource_templates(args.server.as_deref(), &self.session_cancel)
            .await
            .map_err(|e| ToolError::new(format!("{e:#}")))?;

        let structured = json!({
            "resources": resources.iter().map(|r| json!({
                "server": r.server,
                "uri": r.resource.uri,
                "name": r.resource.name,
                "description": r.resource.description,
                "mime_type": r.resource.mime_type,
            })).collect::<Vec<_>>(),
            "resource_templates": templates.iter().map(|t| json!({
                "server": t.server,
                "uri_template": t.template.uri_template,
                "name": t.template.name,
                "description": t.template.description,
                "mime_type": t.template.mime_type,
            })).collect::<Vec<_>>(),
        });
        let text =
            serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string());
        Ok(ToolOutput::text(text).with_structured_value(structured))
    }
}

pub struct McpReadResource {
    hub: Arc<McpHub>,
    session_cancel: CancellationToken,
    role_scope: ToolRoleScope,
}

impl McpReadResource {
    pub fn new(hub: Arc<McpHub>, session_cancel: CancellationToken) -> Self {
        Self {
            hub,
            session_cancel,
            role_scope: ToolRoleScope::PrimaryAndSubAgent,
        }
    }

    pub fn with_role_scope(mut self, role_scope: ToolRoleScope) -> Self {
        self.role_scope = role_scope;
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadResourceArgs {
    server: String,
    uri: String,
}

#[async_trait]
impl AgentTool for McpReadResource {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "McpReadResource",
            "Read a specific MCP resource by server name and URI.",
            json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP server name" },
                    "uri": { "type": "string", "description": "Resource URI to read" }
                },
                "required": ["server", "uri"],
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Read)
        .with_execution(ToolExecutionMode::ParallelReadOnly)
        .with_mutating(false)
        .with_side_effect_exempt(true)
        .with_role_scope(self.role_scope)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.is_cancelled() || self.session_cancel.is_cancelled() {
            return Err(ToolError::new("McpReadResource cancelled"));
        }
        let args: ReadResourceArgs = serde_json::from_value(input)
            .map_err(|e| ToolError::argument(format!("invalid arguments: {e}")))?;
        let result = self
            .hub
            .read_resource(&args.server, &args.uri, &self.session_cancel)
            .await
            .map_err(|e| e.into_tool_error())?;
        Ok(ToolOutput::text(
            render_read_resource_result_async(args.uri, result, ctx.cwd().to_path_buf()).await?,
        ))
    }
}

pub struct McpGetPrompt {
    hub: Arc<McpHub>,
    session_cancel: CancellationToken,
    role_scope: ToolRoleScope,
}

impl McpGetPrompt {
    pub fn new(hub: Arc<McpHub>, session_cancel: CancellationToken) -> Self {
        Self {
            hub,
            session_cancel,
            role_scope: ToolRoleScope::PrimaryAndSubAgent,
        }
    }

    pub fn with_role_scope(mut self, role_scope: ToolRoleScope) -> Self {
        self.role_scope = role_scope;
        self
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetPromptArgs {
    server: String,
    prompt: String,
    #[serde(default)]
    arguments: Option<BTreeMap<String, String>>,
}

#[async_trait]
impl AgentTool for McpGetPrompt {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "McpGetPrompt",
            "Fetch an MCP prompt template (optionally with arguments) from a connected server.",
            json!({
                "type": "object",
                "properties": {
                    "server": { "type": "string", "description": "MCP server name" },
                    "prompt": { "type": "string", "description": "Prompt name on that server" },
                    "arguments": {
                        "type": "object",
                        "additionalProperties": { "type": "string" },
                        "description": "Optional string arguments for the prompt"
                    }
                },
                "required": ["server", "prompt"],
                "additionalProperties": false
            }),
        )
        .with_approval(ApprovalTier::Read)
        .with_execution(ToolExecutionMode::ParallelReadOnly)
        .with_mutating(false)
        .with_side_effect_exempt(true)
        .with_role_scope(self.role_scope)
    }

    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        if ctx.is_cancelled() || self.session_cancel.is_cancelled() {
            return Err(ToolError::new("McpGetPrompt cancelled"));
        }
        let args: GetPromptArgs = serde_json::from_value(input)
            .map_err(|e| ToolError::argument(format!("invalid arguments: {e}")))?;
        let result = self
            .hub
            .get_prompt(
                &args.server,
                &args.prompt,
                args.arguments,
                &self.session_cancel,
            )
            .await
            .map_err(|e| e.into_tool_error())?;

        let rendered = render_prompt_result_async(result, ctx.cwd().to_path_buf()).await?;
        Ok(ToolOutput::text(rendered))
    }
}
