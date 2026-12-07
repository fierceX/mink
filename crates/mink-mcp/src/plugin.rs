use crate::bridge::direct_tool::McpDirectTool;
use crate::bridge::hooks::{
    McpModelRequestHook, McpPostInitDiagnosticsHook, McpSessionDiagnostics, McpToolFilterReason,
};
use crate::bridge::meta_tools::{
    McpCallTool, McpGetPrompt, McpListResources, McpReadResource, McpSearchTools,
};
use crate::bridge::prompts::build_zero_arg_prompt_skills;
use crate::config::{LoadedMcpConfig, McpConfig};
use crate::manager::{McpHub, McpServerState, PluginSnapshot, ResolvedExposure};
use anyhow::Result;
use mink::runtime::tools::AgentTool;
use mink::runtime::tools::RuntimePlugin;
use mink::runtime::{AgentOptions, CancellationToken};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Per-session lightweight adapter binding an [`McpHub`] to an [`AgentOptions`].
///
/// - Single-session hosts (`mink-cli`) use [`McpPlugin::connect_owned`] so
///   session shutdown also closes the owned `McpHub`.
/// - Multi-session hosts (`mink-server`) hold a shared `Arc<McpHub>` in
///   process state and call [`McpPlugin::from_hub`]; closing one session only
///   cancels that session's in-flight MCP requests without tearing down the
///   shared `McpHub`.
#[derive(Clone)]
pub struct McpPlugin {
    hub: Arc<McpHub>,
    owns_hub: bool,
    session_cancel: CancellationToken,
    enabled_tools_hint: Option<Vec<String>>,
    ptc_exclusive_hint: bool,
    diagnostics: Arc<Mutex<McpSessionDiagnostics>>,
    snapshot: Arc<OnceLock<PluginSnapshot>>,
}

impl McpPlugin {
    pub async fn connect_owned(config: McpConfig) -> Result<Self> {
        let hub = McpHub::connect(config).await?;
        Ok(Self::new_inner(hub, true))
    }

    pub async fn connect_loaded_owned(loaded: LoadedMcpConfig) -> Result<Self> {
        let hub = McpHub::connect_loaded(loaded).await?;
        Ok(Self::new_inner(hub, true))
    }

    pub fn from_hub(hub: Arc<McpHub>) -> Self {
        Self::new_inner(hub, false)
    }

    fn new_inner(hub: Arc<McpHub>, owns_hub: bool) -> Self {
        let session_cancel = hub.child_cancel();
        Self {
            hub,
            owns_hub,
            session_cancel,
            enabled_tools_hint: None,
            ptc_exclusive_hint: false,
            diagnostics: Arc::new(Mutex::new(McpSessionDiagnostics::default())),
            snapshot: Arc::new(OnceLock::new()),
        }
    }

    fn snapshot(&self) -> &PluginSnapshot {
        self.snapshot.get_or_init(|| self.hub.plugin_snapshot())
    }

    /// Frozen list of MCP tool names that this plugin instance registers.
    /// Captures and reuses the same snapshot as `install_into`.
    pub fn registered_tool_names(&self) -> Vec<String> {
        self.snapshot().registered_tools.clone()
    }

    pub fn with_enabled_tools_hint(mut self, enabled_tools: Option<Vec<String>>) -> Self {
        self.enabled_tools_hint = enabled_tools;
        self
    }

    pub fn with_ptc_exclusive_hint(mut self, ptc_exclusive: bool) -> Self {
        self.ptc_exclusive_hint = ptc_exclusive;
        self
    }

    pub fn hub(&self) -> &Arc<McpHub> {
        &self.hub
    }

    pub fn owns_hub(&self) -> bool {
        self.owns_hub
    }

    pub fn diagnostics(&self) -> McpSessionDiagnostics {
        self.diagnostics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub async fn shutdown(&self, grace: Duration) {
        self.session_cancel.cancel();
        if self.owns_hub {
            self.hub.shutdown(grace).await;
        }
    }

    /// Format a human-readable status report for CLI `/mcp` or startup hints.
    pub fn format_status_report(&self) -> String {
        let statuses = self.hub.statuses();
        let untrusted = self.hub.untrusted_servers();
        let warnings = self.hub.warnings();
        let diag = self.diagnostics();

        if statuses.is_empty() && untrusted.is_empty() && warnings.is_empty() {
            return "No MCP servers configured.".to_string();
        }

        let mut out = String::new();
        writeln!(out, "MCP SERVERS").ok();
        writeln!(out, "{}", "-".repeat(60)).ok();

        for status in &statuses {
            let state_label = match &status.state {
                McpServerState::Connected => "connected".to_string(),
                McpServerState::Disconnected => "disconnected".to_string(),
                McpServerState::Failed { error } => format!("failed ({error})"),
            };
            let mode = match status.exposure {
                ResolvedExposure::Direct => "direct",
                ResolvedExposure::Meta => "meta",
            };
            writeln!(
                out,
                "  {} [{} / {}] - {} (tools: {}, resources: {}, prompts: {})",
                status.name,
                status.transport,
                mode,
                state_label,
                status.tool_count,
                status.resource_count + status.resource_template_count,
                status.prompt_count,
            )
            .ok();
        }

        if !warnings.is_empty() {
            writeln!(out, "\nWarnings:").ok();
            for warning in warnings {
                writeln!(out, "  {warning}").ok();
            }
        }

        if !untrusted.is_empty() {
            writeln!(out, "\nUntrusted project MCP servers (skipped):").ok();
            for item in untrusted {
                writeln!(
                    out,
                    "  {} [{}] from {} (sha256: {}...) — pass --trust-project-mcp to enable",
                    item.name,
                    item.transport_kind,
                    item.source_path.display(),
                    &item.config_sha256[..item.config_sha256.len().min(12)]
                )
                .ok();
            }
        }

        if diag.post_init_ran {
            writeln!(
                out,
                "\nSession MCP tools: {} active / {} registered",
                diag.active_tools.len(),
                diag.registered_tools.len()
            )
            .ok();
            if !diag.filtered_tools.is_empty() {
                writeln!(out, "Filtered MCP tools:").ok();
                for filtered in &diag.filtered_tools {
                    let reason = match filtered.reason {
                        McpToolFilterReason::EnabledToolsWhitelist => {
                            "excluded by enabled_tools whitelist"
                        }
                        McpToolFilterReason::ProgrammaticOnly => {
                            "exposed via RunCode (PTC exclusive mode)"
                        }
                        McpToolFilterReason::PolicyOrRole => "hidden by approval or role policy",
                    };
                    writeln!(out, "  {} ({reason})", filtered.name).ok();
                }
            }
        }

        out.trim_end().to_string()
    }
}

impl RuntimePlugin for McpPlugin {
    fn install_into(&self, options: &mut AgentOptions) -> Result<()> {
        let snapshot = self.snapshot();
        let registered_tools = snapshot.registered_tools.clone();
        let has_meta = snapshot.has_meta;
        let has_resources = snapshot.has_resources;
        let has_prompts = snapshot.has_prompts;

        let mut tools_to_add: Vec<Arc<dyn AgentTool>> = Vec::new();

        for (exposed_name, cached, server_cfg) in &snapshot.direct_tools {
            tools_to_add.push(Arc::new(McpDirectTool::new(
                exposed_name.clone(),
                cached.clone(),
                server_cfg.clone(),
                Arc::clone(&self.hub),
                self.session_cancel.clone(),
            )));
        }

        if has_meta {
            tools_to_add.push(Arc::new(
                McpSearchTools::new(Arc::clone(&self.hub), self.session_cancel.clone())
                    .with_role_scope(snapshot.meta_role_scope),
            ));
            tools_to_add.push(Arc::new(
                McpCallTool::new(Arc::clone(&self.hub), self.session_cancel.clone())
                    .with_role_scope(snapshot.meta_role_scope),
            ));
        }

        if has_resources {
            tools_to_add.push(Arc::new(
                McpListResources::new(Arc::clone(&self.hub), self.session_cancel.clone())
                    .with_role_scope(snapshot.resources_role_scope),
            ));
            tools_to_add.push(Arc::new(
                McpReadResource::new(Arc::clone(&self.hub), self.session_cancel.clone())
                    .with_role_scope(snapshot.resources_role_scope),
            ));
        }

        if has_prompts {
            tools_to_add.push(Arc::new(
                McpGetPrompt::new(Arc::clone(&self.hub), self.session_cancel.clone())
                    .with_role_scope(snapshot.prompts_role_scope),
            ));
        }

        for tool in tools_to_add {
            options.add_tool(tool);
        }

        let skills = build_zero_arg_prompt_skills(&self.hub);
        if !skills.is_empty() {
            let mut owned = std::mem::replace(options, AgentOptions::new("", ""));
            for skill in skills {
                owned = owned.with_runtime_skill(skill);
            }
            *options = owned;
        }

        options.add_post_init_hook(Arc::new(McpPostInitDiagnosticsHook::new(
            registered_tools,
            self.enabled_tools_hint.clone(),
            self.ptc_exclusive_hint,
            Arc::clone(&self.diagnostics),
        )));

        if snapshot.should_install_model_hook {
            options.add_model_request_hook(Arc::new(
                McpModelRequestHook::new(Arc::clone(&self.hub)).with_meta_hint(has_meta),
            ));
        }

        let cancel_on_close = self.session_cancel.clone();
        options.add_on_closing("mink-mcp:session-cancel", move || {
            cancel_on_close.cancel();
        });

        if self.owns_hub {
            let hub_for_teardown = Arc::clone(&self.hub);
            options.add_teardown("mink-mcp:hub-shutdown", move || {
                hub_for_teardown.begin_shutdown();
            });
        }

        Ok(())
    }
}
