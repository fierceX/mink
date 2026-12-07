use crate::manager::McpHub;
use async_trait::async_trait;
use mink::runtime::tools::{ModelRequestHook, ModelRequestHookContext, ModelRequestPatch};
use mink::runtime::{CancellationToken, PostInitContext, PostInitHook};
use serde::Serialize;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

const MAX_MCP_INSTRUCTIONS_CHARS: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolFilterReason {
    EnabledToolsWhitelist,
    ProgrammaticOnly,
    PolicyOrRole,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FilteredMcpTool {
    pub name: String,
    pub reason: McpToolFilterReason,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct McpSessionDiagnostics {
    pub post_init_ran: bool,
    pub registered_tools: Vec<String>,
    pub active_tools: Vec<String>,
    pub filtered_tools: Vec<FilteredMcpTool>,
}

pub struct McpPostInitDiagnosticsHook {
    registered_tools: Vec<String>,
    enabled_tools_hint: Option<BTreeSet<String>>,
    ptc_exclusive_hint: bool,
    diagnostics: Arc<Mutex<McpSessionDiagnostics>>,
}

impl McpPostInitDiagnosticsHook {
    pub fn new(
        registered_tools: Vec<String>,
        enabled_tools_hint: Option<Vec<String>>,
        ptc_exclusive_hint: bool,
        diagnostics: Arc<Mutex<McpSessionDiagnostics>>,
    ) -> Self {
        Self {
            registered_tools,
            enabled_tools_hint: enabled_tools_hint.map(|v| v.into_iter().collect()),
            ptc_exclusive_hint,
            diagnostics,
        }
    }
}

impl PostInitHook for McpPostInitDiagnosticsHook {
    fn run(&self, ctx: &PostInitContext<'_>) -> anyhow::Result<()> {
        let surface_names: BTreeSet<&str> = ctx
            .tools()
            .iter()
            .filter_map(|v| v.get("name").and_then(|n| n.as_str()))
            .collect();

        let mut active_tools = Vec::new();
        let mut filtered_tools = Vec::new();

        for name in &self.registered_tools {
            if surface_names.contains(name.as_str()) {
                active_tools.push(name.clone());
            } else {
                let reason = match &self.enabled_tools_hint {
                    Some(whitelist) if !whitelist.contains(name) => {
                        McpToolFilterReason::EnabledToolsWhitelist
                    }
                    _ if self.ptc_exclusive_hint && surface_names.contains("RunCode") => {
                        McpToolFilterReason::ProgrammaticOnly
                    }
                    _ => McpToolFilterReason::PolicyOrRole,
                };
                filtered_tools.push(FilteredMcpTool {
                    name: name.clone(),
                    reason,
                });
            }
        }

        let mut guard = self.diagnostics.lock().unwrap_or_else(|e| e.into_inner());
        guard.post_init_ran = true;
        guard.registered_tools = self.registered_tools.clone();
        guard.active_tools = active_tools;
        guard.filtered_tools = filtered_tools;
        Ok(())
    }
}

const MCP_DIRTY_REFRESH_BUDGET: std::time::Duration = std::time::Duration::from_millis(1500);

/// Ephemeral per-request context hook, installed ONLY when Meta-mode servers
/// or non-empty server `instructions` exist.
pub struct McpModelRequestHook {
    hub: Arc<McpHub>,
    allow_meta_hint: bool,
}

impl McpModelRequestHook {
    pub fn new(hub: Arc<McpHub>) -> Self {
        let allow_meta_hint = hub.has_meta_servers();
        Self {
            hub,
            allow_meta_hint,
        }
    }

    pub fn with_meta_hint(mut self, allow_meta_hint: bool) -> Self {
        self.allow_meta_hint = allow_meta_hint;
        self
    }

    pub fn should_install(hub: &McpHub) -> bool {
        hub.has_meta_servers() || !hub.server_instructions().is_empty()
    }
}

#[async_trait]
impl ModelRequestHook for McpModelRequestHook {
    fn id(&self) -> &str {
        "mink-mcp:context"
    }

    async fn before_request(
        &self,
        ctx: &ModelRequestHookContext<'_>,
        patch: &mut ModelRequestPatch,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        if ctx.is_sub_agent {
            return Ok(());
        }
        self.hub
            .refresh_tools_dirty_bounded(cancel, MCP_DIRTY_REFRESH_BUDGET)
            .await;
        let mut sections = Vec::new();

        if self.allow_meta_hint {
            let meta_servers = self.hub.meta_server_summaries();
            if !meta_servers.is_empty() {
                let list = meta_servers
                    .into_iter()
                    .map(|(name, count)| format!("- {name} ({count} tools)"))
                    .collect::<Vec<_>>()
                    .join("\n");
                sections.push(format!(
                    "Deferred MCP servers (use McpSearchTools then McpCallTool):\n{list}"
                ));
            }
        }

        let instructions = self.hub.server_instructions();
        if !instructions.is_empty() {
            let mut remaining = MAX_MCP_INSTRUCTIONS_CHARS;
            let mut inst_lines = Vec::new();
            for (server, text) in instructions {
                if remaining == 0 {
                    break;
                }
                let clipped: String = text.chars().take(remaining).collect();
                remaining = remaining.saturating_sub(clipped.chars().count());
                let suffix = if clipped.len() < text.len() {
                    "..."
                } else {
                    ""
                };
                inst_lines.push(format!("[{server}]\n{clipped}{suffix}"));
            }
            if !inst_lines.is_empty() {
                sections.push(format!(
                    "MCP server instructions:\n{}",
                    inst_lines.join("\n\n")
                ));
            }
        }

        if !sections.is_empty() {
            patch.push_ephemeral_block("mcp-context", sections.join("\n\n"));
        }
        Ok(())
    }
}
