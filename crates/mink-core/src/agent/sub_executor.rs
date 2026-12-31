use crate::agent::turn::{TurnDecision, TurnExecutor};
use crate::config::ResolvedConfig as Config;
use crate::context::AgentSharedContext;
use crate::runtime::context_build::{AgentContextBuild, build_agent_context};
use crate::session::metadata::SessionSeed;
use crate::session::paths::SessionLayout;
use crate::session::stats::Stats;
use crate::session::store::ConversationStore;
use crate::ui::{Display, SubAgentStreamKind, SubAgentStreamSink};
use anyhow::{Result, bail};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Why a sub-agent execution ended, independent of the tool-status vocabulary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubAgentStopReason {
    Completed,
    Aborted,
    Error,
    MaxTurns,
    Timeout,
}

impl SubAgentStopReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Aborted => "aborted",
            Self::Error => "error",
            Self::MaxTurns => "max_turns",
            Self::Timeout => "timeout",
        }
    }
}

/// Why this child session exists. Internal reviewers and replanners are not
/// model-visible delegations and must not enter the delegation catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubAgentOrigin {
    SubAgent,
    Replan,
    Custom(String),
}

impl SubAgentOrigin {
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::SubAgent => "sub_agent",
            Self::Replan => "replan",
            Self::Custom(tag) => tag.as_str(),
        }
    }
}

/// Terminal status of one sub-agent execution.
///
/// String conversion only happens at output boundaries (Display events,
/// EventLog, tool status); internal decisions never compare strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubAgentStatus {
    Succeeded,
    Failed,
    Interrupted,
    TimedOut,
}

impl SubAgentStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "ok",
            Self::Failed => "failed",
            Self::Interrupted => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }

    pub(crate) fn to_tool_status(self) -> crate::tools::metadata::ToolStatus {
        use crate::tools::metadata::{ToolFailureKind, ToolStatus};
        match self {
            Self::Succeeded => ToolStatus::Succeeded,
            Self::Failed => ToolStatus::Failed(ToolFailureKind::Unknown),
            Self::Interrupted => ToolStatus::Interrupted,
            Self::TimedOut => ToolStatus::Failed(ToolFailureKind::Timeout),
        }
    }
}

/// Result of a sub-agent execution.
#[derive(Debug, Clone)]
pub struct SubAgentResult {
    pub status: SubAgentStatus,
    pub stop_reason: SubAgentStopReason,
    pub thinking: String,
    pub text: String,
    /// Bounded, model-safe terminal detail (never reasoning or tool payloads).
    pub diagnostic: Option<String>,
    pub usage: Stats,
    pub elapsed_ms: u64,
    /// Whether usage came from a real child StatsTracker (false for
    /// pre-permit cancellation / an unavailable child context).
    pub usage_known: bool,
    /// Whether elapsed_ms is an observation rather than a placeholder zero.
    pub elapsed_known: bool,
}

impl SubAgentResult {
    pub(crate) fn terminal(
        status: SubAgentStatus,
        stop_reason: SubAgentStopReason,
        text: String,
        diagnostic: Option<String>,
    ) -> Self {
        Self {
            status,
            stop_reason,
            thinking: String::new(),
            text,
            diagnostic: diagnostic.map(|detail| bounded_diagnostic(&detail)),
            usage: Stats::default(),
            elapsed_ms: 0,
            usage_known: true,
            elapsed_known: true,
        }
    }

    /// Terminal result where no child measurement exists (pre-permit cancel,
    /// unavailable child stats, or an unexpected host error).
    pub(crate) fn terminal_unmeasured(
        status: SubAgentStatus,
        stop_reason: SubAgentStopReason,
        diagnostic: Option<String>,
    ) -> Self {
        let mut result = Self::terminal(status, stop_reason, String::new(), diagnostic);
        result.usage_known = false;
        result.elapsed_known = false;
        result
    }
}

/// CaptureDisplay silently buffers sub-agent output instead of forwarding to the parent TUI.
/// This prevents sub-agent thinking/text from polluting the main conversation view.
struct CaptureDisplay {
    stream_sink: Option<Arc<dyn SubAgentStreamSink>>,
    session_id: String,
    thinking: Mutex<String>,
    text: Mutex<String>,
}

impl CaptureDisplay {
    fn new(stream_sink: Option<Arc<dyn SubAgentStreamSink>>, session_id: &str) -> Self {
        Self {
            stream_sink,
            session_id: session_id.to_string(),
            thinking: Mutex::new(String::new()),
            text: Mutex::new(String::new()),
        }
    }
    fn take_thinking(&self) -> String {
        std::mem::take(
            &mut *self
                .thinking
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }
    fn take_text(&self) -> String {
        std::mem::take(&mut *self.text.lock().unwrap_or_else(|error| error.into_inner()))
    }
}

impl Display for CaptureDisplay {
    fn render_thinking(&self, c: &str) {
        self.thinking
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_str(c);
        if let Some(sink) = &self.stream_sink {
            sink.render_sub_agent_stream(&self.session_id, SubAgentStreamKind::Thinking, c);
        }
    }
    fn render_text(&self, c: &str) {
        self.text
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push_str(c);
        if let Some(sink) = &self.stream_sink {
            sink.render_sub_agent_stream(&self.session_id, SubAgentStreamKind::Text, c);
        }
    }
    fn render_tool_call(&self, _call: &crate::ui::ToolCallDisplay<'_>) {}
    fn render_tool_result(&self, _result: &crate::ui::PresentedToolResultDisplay<'_>) {}
    fn render_stop(&self, _reason: &str) {}
    fn render_signal(&self, _kind: &str, _severity: f64, _message: &str) {}
    fn render_error(&self, _m: &str) {}
    fn render_retry(&self) {}
    fn render_info(&self, _m: &str) {}
    fn render_title_update(&self, _m: &str, _s: &crate::ui::StatsSnapshot) {}
    fn render_sub_agent_status(&self, _sid: &str, _st: &str, _it: u64, _ot: u64) {}
    fn render_sub_agent_output(
        &self,
        _sid: &str,
        _status: &str,
        _thinking: &str,
        _text: &str,
        _in_tokens: u64,
        _out_tokens: u64,
    ) {
    }
    fn render_prompt(&self) {}
    fn render_clear_line(&self) {}
}

/// SubAgentExecutor runs a child agent in an isolated context.
pub struct SubAgentExecutor {
    child_store: Arc<ConversationStore>,
    child_ctx: Arc<AgentSharedContext>,
    capture: Arc<CaptureDisplay>,
    parent_display: Arc<dyn Display>,
    session_id: String,
    label: Option<String>,
    silent_parent_display: bool,
}

impl Drop for SubAgentExecutor {
    fn drop(&mut self) {
        self.child_ctx.lifecycle.dispose();
    }
}

struct ExactParentPrefix(Arc<(String, Vec<serde_json::Value>)>);

impl crate::runtime::PrefixSource for ExactParentPrefix {
    fn prefix(&self, _events_path: &Path) -> Option<(String, Vec<serde_json::Value>)> {
        Some((self.0.0.clone(), self.0.1.clone()))
    }
}

fn validate_child_session_id(session_id: &str) -> Result<()> {
    let mut components = Path::new(session_id).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        bail!("invalid sub-agent session id: {session_id}");
    }
    Ok(())
}

fn child_scope_path(parent_ctx: &AgentSharedContext, session_id: &str) -> Arc<str> {
    if parent_ctx.scope_path.is_empty() || parent_ctx.scope_path.as_ref() == "primary" {
        Arc::from(format!("subagent/{session_id}"))
    } else {
        Arc::from(format!("{}/subagent/{session_id}", parent_ctx.scope_path))
    }
}

async fn prepare_child_home_and_lease(
    parent_ctx: &AgentSharedContext,
    session_id: &str,
    fork: bool,
    exclude_artifacts: bool,
    cancel: &crate::cancel::CancellationToken,
) -> Result<(
    std::path::PathBuf,
    std::path::PathBuf,
    Arc<crate::session::lease::SessionLease>,
    ChildHomeGuard,
)> {
    let parent_session_dir = parent_ctx
        .stores
        .store
        .path()
        .parent()
        .ok_or_else(|| anyhow::anyhow!("parent conversation has no session directory"))?
        .to_path_buf();
    let child_home = parent_session_dir.join("subagents").join(session_id);
    let home_created = Arc::new(AtomicBool::new(false));
    let clone_state = Arc::new(std::sync::atomic::AtomicU8::new(CLONE_IDLE));
    let home_guard = ChildHomeGuard {
        path: child_home.clone(),
        created: home_created.clone(),
        clone_state: clone_state.clone(),
        armed: true,
    };
    let extra_excluded = parent_ctx.delegation.fork_excluded_entries.clone();
    if let Err(error) = prepare_child_home_with_cancel(
        &parent_session_dir,
        &child_home,
        fork,
        exclude_artifacts,
        &extra_excluded,
        Some(cancel.clone()),
        Some(&home_created),
        Some(clone_state),
    )
    .await
    {
        home_guard.cleanup().await;
        return Err(error);
    }
    let parent_lease = parent_ctx.stores.writes.settlement()?;
    let lease_home = child_home.clone();
    let child_lease = match tokio::task::spawn_blocking(move || {
        crate::session::lease::SessionLease::acquire_directory(&lease_home)
    })
    .await
    {
        Ok(Ok(lease)) => Arc::new(lease.with_parent(parent_lease)),
        Ok(Err(error)) => {
            home_guard.cleanup().await;
            return Err(error);
        }
        Err(error) => {
            home_guard.cleanup().await;
            return Err(anyhow::anyhow!("child session lease task failed: {error}"));
        }
    };
    Ok((parent_session_dir, child_home, child_lease, home_guard))
}

#[allow(clippy::too_many_arguments)]
async fn finalize_child_executor(
    parent_ctx: &AgentSharedContext,
    built: crate::runtime::context_build::BuiltAgentContext,
    capture: Arc<CaptureDisplay>,
    session_id: String,
    fork: bool,
    origin: SubAgentOrigin,
    label: Option<String>,
    child_depth: u32,
    parent_turn_id: Option<String>,
    parent_tool_use_id: Option<String>,
    silent_parent_display: bool,
    mut home_guard: ChildHomeGuard,
) -> Result<SubAgentExecutor> {
    let parent_display = parent_ctx.io.display.clone();
    let child_ctx = built.ctx;
    let fork_start_seq = if fork {
        match child_ctx.stores.store.committed_len().await {
            Ok(seq) => Some(seq),
            Err(error) => {
                home_guard.cleanup().await;
                return Err(error);
            }
        }
    } else {
        None
    };
    let label =
        label.map(|label| crate::session::subagent_catalog::sanitize_label(&label, &session_id));
    let title = label
        .as_deref()
        .map(|label| format!("Sub-agent: {label}"))
        .unwrap_or_else(|| format!("Sub-agent: {session_id}"));
    if let Err(error) = crate::session::metadata::ensure_owned_metadata(
        &built.paths,
        &parent_ctx.paths.cwd,
        SessionSeed {
            alias: None,
            title: Some(title),
            first_prompt: None,
            parent: Some(parent_ctx.config.session_id.clone()),
            subagent: Some(crate::session::metadata::SubAgentMetadata {
                version: 1,
                origin: origin.as_str().to_string(),
                mode: if fork { "fork" } else { "fresh" }.to_string(),
                label: label.clone(),
                depth: child_depth,
                root_session_id: Some(parent_ctx.delegation.root_session_id.clone()),
                parent_turn_id,
                parent_tool_use_id,
                fork_start_seq,
            }),
            untitled: false,
        },
        child_ctx
            .stores
            .writes
            .settlement()?
            .ok_or_else(|| anyhow::anyhow!("child session has no lease"))?,
    )
    .await
    {
        home_guard.cleanup().await;
        return Err(error);
    }
    home_guard.disarm();
    let child_store = child_ctx.stores.store.clone();

    Ok(SubAgentExecutor {
        child_store,
        child_ctx,
        capture,
        parent_display,
        session_id,
        label,
        silent_parent_display,
    })
}

impl SubAgentExecutor {
    #[cfg_attr(not(test), allow(dead_code))]
    pub async fn new(
        parent_ctx: Arc<AgentSharedContext>,
        session_id: String,
        fork: bool,
        config: Config,
    ) -> Result<Self> {
        let cancel = parent_ctx.cancel.linked_child_token();
        Self::new_child(
            parent_ctx,
            session_id,
            fork,
            config,
            cancel,
            None,
            None,
            SubAgentOrigin::SubAgent,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new_child(
        parent_ctx: Arc<AgentSharedContext>,
        session_id: String,
        fork: bool,
        config: Config,
        cancel: crate::cancel::CancellationToken,
        label: Option<String>,
        model: Option<String>,
        origin: SubAgentOrigin,
    ) -> Result<Self> {
        Self::new_child_with_provenance(
            parent_ctx, session_id, fork, config, cancel, label, model, origin, None, None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new_child_with_provenance(
        parent_ctx: Arc<AgentSharedContext>,
        session_id: String,
        fork: bool,
        config: Config,
        cancel: crate::cancel::CancellationToken,
        label: Option<String>,
        model: Option<String>,
        origin: SubAgentOrigin,
        parent_turn_id: Option<String>,
        parent_tool_use_id: Option<String>,
    ) -> Result<Self> {
        Self::new_inner(
            parent_ctx,
            session_id,
            fork,
            config,
            cancel,
            origin,
            label,
            model,
            None,
            false,
            None,
            None,
            None,
            None,
            None,
            parent_turn_id,
            parent_tool_use_id,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn new_fork_curator(
        parent_ctx: Arc<AgentSharedContext>,
        session_id: String,
        cancel: crate::cancel::CancellationToken,
        parent_prefix: Arc<(String, Vec<serde_json::Value>)>,
        curator_gate: Arc<dyn crate::tools::rim_hooks::ToolExecutionGate>,
        initial_child_messages: Vec<serde_json::Value>,
        max_turns: i32,
        timeout_secs: i32,
        budget_check: Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>,
    ) -> Result<Self> {
        validate_child_session_id(&session_id)?;
        let child_depth = parent_ctx.delegation.sub_agent_depth.saturating_add(1);
        let mut config = parent_ctx.config.clone();
        let active = parent_ctx
            .active_model
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        config.model = active.alias.unwrap_or(active.actual);
        config.max_context_tokens = 0;
        config.max_turns = max_turns.max(1);
        config.signal_policy = crate::config::SignalPolicy::Off;
        config.sub_agent_timeout_secs = timeout_secs.max(1);
        config.web =
            crate::llm::deepseek_web::sync_web_options_from_tools(config.web, &parent_prefix.1);

        let (parent_session_dir, child_home, child_lease, home_guard) =
            prepare_child_home_and_lease(&parent_ctx, &session_id, true, true, &cancel).await?;

        if !initial_child_messages.is_empty() {
            let pre_store = crate::session::store::ConversationStore::new(
                child_home.join("conversation.jsonl"),
            );
            for message in initial_child_messages {
                if let Err(error) = pre_store.append_runtime_message(message).await {
                    home_guard.cleanup().await;
                    return Err(error);
                }
            }
        }

        let scope_path = child_scope_path(&parent_ctx, &session_id);
        let tool_hooks = Arc::new(
            parent_ctx
                .tools
                .tool_hooks
                .clone_for_child_with_gate(&scope_path, curator_gate),
        );
        let resource_router = Arc::new(
            parent_ctx
                .tools
                .resource_router
                .clone_with_session_dir(parent_session_dir),
        );
        let mask = crate::tools::policy_hook::ToolExecutionMask::allow_only(["Read", "Grep"])
            .with_disable_replan(true)
            .with_block_reason(crate::agent::curator::CURATOR_READ_ONLY_REASON);
        let billing_turn_id = parent_ctx.current_billing_turn_id();
        let capture = Arc::new(CaptureDisplay::new(
            parent_ctx.delegation.sub_stream_tx.clone(),
            &session_id,
        ));

        let built = match build_agent_context(AgentContextBuild {
            role_override: None,
            session_lease: Some(child_lease),
            config,
            home: child_home,
            environment_home: Some(parent_ctx.paths.environment_home.clone()),
            cwd: parent_ctx.paths.cwd.clone(),
            session_id: session_id.clone(),
            scope_path,
            session_layout: SessionLayout::Isolated,
            resolved_paths: None,
            api_url: parent_ctx.paths.api_url.clone(),
            display: capture.clone(),
            session_event_sinks: parent_ctx.io.session_event_sinks.clone(),
            sub_stream_tx: None,
            cancel,
            interrupt: parent_ctx.interrupt.clone(),
            is_sub_agent: true,
            sub_agent_depth: child_depth,
            root_session_id: Some(parent_ctx.delegation.root_session_id.clone()),
            usage_journal: Some(parent_ctx.stores.usage.clone()),
            read_only_fs: parent_ctx.tools.read_only_fs.clone(),
            resource_session_id: parent_ctx.tools.vfs_scope.resource_session_id.clone(),
            resource_handlers: Vec::new(),
            skill_providers: Vec::new(),
            runtime_skills: Vec::new(),
            skill_discovery_policy: crate::capabilities::SkillDiscoveryPolicy::Defaults,
            llm_backend: parent_ctx.llm_backend.clone(),
            resource_router: Some(resource_router),
            capability_snapshot: Some(parent_ctx.tools.capability_snapshot.clone()),
            custom_tools: parent_ctx.tools.custom_tools.as_ref().clone(),
            turn_policies: Vec::new(),
            checkpoint_providers: parent_ctx.stores.compaction.checkpoint_providers(),
            prefix_source: Some(Arc::new(ExactParentPrefix(parent_prefix))),
            ptc_runtime: parent_ctx.tools.ptc_runtime.clone(),
            shell_backend: parent_ctx.shell_backend.clone(),
            python_backend: parent_ctx.python_backend.clone(),
            tool_dispatcher: parent_ctx.tool_dispatcher.clone(),
            local_workspace_discovery: false,
            billing_turn_id_override: billing_turn_id.clone(),
            default_tool_mask: Some(mask),
            default_effect_journal: None,
            default_tool_observer: None,
            tool_hooks,
            fork_excluded_entries: parent_ctx.delegation.fork_excluded_entries.as_ref().clone(),
            lifecycle: Arc::new(crate::tools::rim_hooks::RuntimeLifecycle::child_of(
                &parent_ctx.lifecycle,
            )),
            budget_check,
        })
        .await
        {
            Ok(built) => built,
            Err(error) => {
                home_guard.cleanup().await;
                return Err(error);
            }
        };

        finalize_child_executor(
            &parent_ctx,
            built,
            capture,
            session_id,
            true,
            SubAgentOrigin::Custom("context_curator".into()),
            Some("context_curator".into()),
            child_depth,
            billing_turn_id,
            None,
            true,
            home_guard,
        )
        .await
    }

    pub(crate) async fn new_ephemeral(
        parent_ctx: Arc<AgentSharedContext>,
        session_id: String,
        cancel: crate::cancel::CancellationToken,
        opts: crate::runtime::ext::EphemeralChildOptions,
    ) -> Result<Self> {
        let mut config = parent_ctx.config.clone();
        let active = parent_ctx
            .active_model
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        config.model = active.alias.unwrap_or(active.actual);
        let extra_custom = crate::tools::extension::freeze_custom_tools(opts.extra_tools);
        let extra_names: std::collections::HashSet<&str> = extra_custom
            .iter()
            .map(|t| t.definition.name.as_str())
            .collect();
        let allowed: Vec<String> = opts
            .allowed_tools
            .iter()
            .filter(|name| {
                parent_ctx.tools.tool_surface.has_any_reachable(name)
                    || extra_names.contains(name.as_str())
            })
            .cloned()
            .collect();
        config
            .tool_approval
            .retain(|name, _| allowed.contains(name));
        config.enabled_tools = Some(allowed);
        if let Some(timeout_secs) = opts.timeout_secs {
            config.sub_agent_timeout_secs = i32::try_from(timeout_secs).unwrap_or(i32::MAX);
        }
        let custom_tools_override = if opts.isolate_extensions {
            Some(extra_custom)
        } else {
            let mut merged = parent_ctx.tools.custom_tools.as_ref().clone();
            merged.extend(extra_custom);
            Some(merged)
        };
        let label = opts.label.clone();
        let origin = SubAgentOrigin::Custom(opts.origin_tag.clone());
        let parent_turn_id = opts
            .billing_turn_id
            .clone()
            .or_else(|| parent_ctx.current_billing_turn_id());
        Self::new_inner(
            parent_ctx,
            session_id,
            opts.fork_parent_session,
            config,
            cancel,
            origin,
            label,
            None,
            Some(crate::tools::surface::AgentRole::ScopedChild),
            opts.isolate_extensions,
            custom_tools_override,
            opts.billing_turn_id,
            opts.tool_mask,
            opts.tool_observer,
            opts.budget_check,
            parent_turn_id,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn new_inner(
        parent_ctx: Arc<AgentSharedContext>,
        session_id: String,
        fork: bool,
        mut config: Config,
        cancel: crate::cancel::CancellationToken,
        origin: SubAgentOrigin,
        label: Option<String>,
        model: Option<String>,
        role_override: Option<crate::tools::surface::AgentRole>,
        isolate_extensions: bool,
        custom_tools_override: Option<Vec<crate::tools::extension::RegisteredCustomTool>>,
        billing_turn_id_override: Option<String>,
        default_tool_mask: Option<crate::tools::policy_hook::ToolExecutionMask>,
        default_tool_observer: Option<Arc<dyn crate::tools::policy_hook::ToolCallObserver>>,
        budget_check: Option<Arc<dyn Fn() -> anyhow::Result<()> + Send + Sync>>,
        parent_turn_id: Option<String>,
        parent_tool_use_id: Option<String>,
    ) -> Result<Self> {
        if let Some(model) = model {
            config.model = model;
        }
        let child_depth = parent_ctx.delegation.sub_agent_depth.saturating_add(1);
        let max_depth = parent_ctx.tools.tool_config.sub_agent_max_depth;
        if origin == SubAgentOrigin::SubAgent && child_depth > max_depth {
            bail!("sub-agent depth {child_depth} exceeds sub_agent_max_depth {max_depth}");
        }
        validate_child_session_id(&session_id)?;
        let capture = Arc::new(CaptureDisplay::new(
            parent_ctx.delegation.sub_stream_tx.clone(),
            &session_id,
        ));
        let (_parent_session_dir, child_home, child_lease, home_guard) =
            prepare_child_home_and_lease(&parent_ctx, &session_id, fork, false, &cancel).await?;

        let scope_path = child_scope_path(&parent_ctx, &session_id);
        let effective_billing_turn_id = billing_turn_id_override.or_else(|| parent_turn_id.clone());
        let inherit_sub_agent_policy = !isolate_extensions && origin == SubAgentOrigin::SubAgent;
        let turn_policies = if inherit_sub_agent_policy {
            parent_ctx.tools.turn_policies.as_ref().clone()
        } else {
            Vec::new()
        };
        let default_tool_mask = default_tool_mask.or_else(|| {
            inherit_sub_agent_policy
                .then(|| parent_ctx.tools.default_tool_mask.clone())
                .flatten()
        });
        let default_effect_journal = inherit_sub_agent_policy
            .then(|| parent_ctx.tools.default_effect_journal.clone())
            .flatten();
        let default_tool_observer = default_tool_observer.or_else(|| {
            inherit_sub_agent_policy
                .then(|| parent_ctx.tools.default_tool_observer.clone())
                .flatten()
        });

        let built = match build_agent_context(AgentContextBuild {
            role_override,
            session_lease: Some(child_lease),
            config,
            home: child_home,
            // Mirror the parent session's `<environment>` heading: the child's
            // own home would otherwise split the request head and stop a forked
            // child from reusing the parent's cached prefix.
            environment_home: Some(parent_ctx.paths.environment_home.clone()),
            cwd: parent_ctx.paths.cwd.clone(),
            session_id: session_id.clone(),
            scope_path,
            session_layout: SessionLayout::Isolated,
            resolved_paths: None,
            api_url: parent_ctx.paths.api_url.clone(),
            display: capture.clone(),
            session_event_sinks: parent_ctx.io.session_event_sinks.clone(),
            sub_stream_tx: None,
            cancel,
            interrupt: parent_ctx.interrupt.clone(),
            is_sub_agent: true,
            sub_agent_depth: child_depth,
            root_session_id: Some(parent_ctx.delegation.root_session_id.clone()),
            usage_journal: Some(parent_ctx.stores.usage.clone()),
            read_only_fs: parent_ctx.tools.read_only_fs.clone(),
            resource_session_id: parent_ctx.tools.vfs_scope.resource_session_id.clone(),
            resource_handlers: Vec::new(),
            skill_providers: Vec::new(),
            runtime_skills: Vec::new(),
            skill_discovery_policy: crate::capabilities::SkillDiscoveryPolicy::Defaults,
            llm_backend: parent_ctx.llm_backend.clone(),
            resource_router: if isolate_extensions {
                None
            } else {
                Some(parent_ctx.tools.resource_router.clone())
            },
            capability_snapshot: Some(parent_ctx.tools.capability_snapshot.clone()),
            custom_tools: custom_tools_override.unwrap_or_else(|| {
                if isolate_extensions {
                    Vec::new()
                } else {
                    parent_ctx.tools.custom_tools.as_ref().clone()
                }
            }),
            turn_policies,
            checkpoint_providers: Vec::new(),
            prefix_source: if isolate_extensions {
                None
            } else {
                parent_ctx.tools.prefix_source.clone()
            },
            ptc_runtime: if isolate_extensions {
                None
            } else {
                parent_ctx.tools.ptc_runtime.clone()
            },
            // 子代理继承父会话的执行后端：同一台设备上只有一套真实 shell。
            shell_backend: parent_ctx.shell_backend.clone(),
            python_backend: parent_ctx.python_backend.clone(),
            tool_dispatcher: parent_ctx.tool_dispatcher.clone(),
            local_workspace_discovery: false,
            billing_turn_id_override: effective_billing_turn_id,
            default_tool_mask,
            default_effect_journal,
            default_tool_observer,
            tool_hooks: parent_ctx.tools.tool_hooks.clone(),
            fork_excluded_entries: parent_ctx.delegation.fork_excluded_entries.as_ref().clone(),
            lifecycle: Arc::new(crate::tools::rim_hooks::RuntimeLifecycle::child_of(
                &parent_ctx.lifecycle,
            )),
            budget_check,
        })
        .await
        {
            Ok(built) => built,
            Err(error) => {
                home_guard.cleanup().await;
                return Err(error);
            }
        };

        finalize_child_executor(
            &parent_ctx,
            built,
            capture,
            session_id,
            fork,
            origin,
            label,
            child_depth,
            parent_turn_id,
            parent_tool_use_id,
            false,
            home_guard,
        )
        .await
    }

    /// Shared child context, exposed to crate tests and internal callers that
    /// need to inspect the built surface/provenance.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn context(&self) -> &Arc<AgentSharedContext> {
        &self.child_ctx
    }

    /// Execute the sub-agent with the given prompt.
    pub async fn execute(self, prompt: String) -> SubAgentResult {
        self.execute_turn(prompt, None).await
    }

    pub(crate) async fn execute_with_deadline(
        self,
        prompt: String,
        deadline: Option<tokio::time::Instant>,
    ) -> SubAgentResult {
        self.execute_turn(prompt, deadline).await
    }

    pub(crate) async fn execute_curator_turn(
        self,
        prompt: String,
        deadline: Option<tokio::time::Instant>,
    ) -> SubAgentResult {
        self.execute_turn_with_scope(
            prompt,
            deadline,
            Some(crate::agent::turn::TurnExecutionScope {
                curator: true,
                enable_belief: false,
                count_as_user_turn: false,
                ..Default::default()
            }),
        )
        .await
    }

    async fn execute_turn(
        &self,
        prompt: String,
        deadline: Option<tokio::time::Instant>,
    ) -> SubAgentResult {
        self.execute_turn_with_scope(prompt, deadline, None).await
    }

    async fn execute_turn_with_scope(
        &self,
        prompt: String,
        deadline: Option<tokio::time::Instant>,
        scope: Option<crate::agent::turn::TurnExecutionScope>,
    ) -> SubAgentResult {
        // 在 self 被 move 进 run_impl 之前，提取所有权字段
        let started = Instant::now();
        let started_at_rfc3339 = crate::session::stats::chrono_now_rfc3339();
        let capture = self.capture.clone();
        let parent_display = self.parent_display.clone();
        let session_id = self.session_id.clone();
        let child_ctx = self.child_ctx.clone();
        let start_seq = child_ctx.stores.store.committed_len().await.unwrap_or(0);

        let timeout_secs = child_ctx.tools.tool_config.sub_agent_timeout_secs.max(1) as u64;
        let deadline = deadline.unwrap_or_else(|| {
            tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs)
        });
        let cancel = child_ctx.cancel.clone();
        enum RunOutcome {
            Done(Result<(TurnDecision, String, String)>),
            TimedOut,
        }
        let outcome = tokio::select! {
            result = self.run_impl(&prompt, scope) => RunOutcome::Done(result),
            _ = tokio::time::sleep_until(deadline) => {
                cancel.cancel();
                RunOutcome::TimedOut
            }
        };

        let captured_thinking = capture.take_thinking();
        let captured_text = capture.take_text();
        let stats = child_ctx.stores.stats.snapshot().await;
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let (status, stop_reason, thinking, text, diagnostic) = match outcome {
            RunOutcome::Done(Ok((TurnDecision::Stop, thinking, text))) => {
                let text = resolve_success_text(text, captured_text.clone());
                (
                    SubAgentStatus::Succeeded,
                    SubAgentStopReason::Completed,
                    if thinking.is_empty() {
                        captured_thinking.clone()
                    } else {
                        thinking
                    },
                    text,
                    None,
                )
            }
            RunOutcome::Done(Ok((TurnDecision::Interrupted, _, _))) => (
                SubAgentStatus::Interrupted,
                SubAgentStopReason::Aborted,
                captured_thinking.clone(),
                captured_text.clone(),
                Some("sub_agent_interrupted".to_string()),
            ),
            RunOutcome::Done(Ok((decision, _, _))) => {
                let (reason, diagnostic) = match decision {
                    TurnDecision::MaxTurnsExceeded => (
                        SubAgentStopReason::MaxTurns,
                        "sub_agent_max_turns: child exhausted max_turns before end_turn"
                            .to_string(),
                    ),
                    TurnDecision::Failed { detail, .. } => (
                        SubAgentStopReason::Error,
                        format!("sub_agent_error: {detail}"),
                    ),
                    TurnDecision::Stop | TurnDecision::Interrupted => unreachable!(),
                };
                (
                    SubAgentStatus::Failed,
                    reason,
                    captured_thinking.clone(),
                    captured_text.clone(),
                    Some(diagnostic),
                )
            }
            RunOutcome::Done(Err(error)) => (
                SubAgentStatus::Failed,
                SubAgentStopReason::Error,
                captured_thinking.clone(),
                captured_text.clone(),
                Some(format!("sub_agent_error: {error:#}")),
            ),
            RunOutcome::TimedOut => (
                SubAgentStatus::TimedOut,
                SubAgentStopReason::Timeout,
                captured_thinking.clone(),
                captured_text.clone(),
                Some(format!("sub_agent_timeout phase=run after {timeout_secs}s")),
            ),
        };

        // 向父 Display 发送展示侧有界的输出（完整内容仍保留在子会话）
        let display_thinking = bounded_display(&captured_thinking);
        let display_text = bounded_display(&captured_text);
        let end_seq = child_ctx
            .stores
            .store
            .committed_len()
            .await
            .unwrap_or(start_seq);
        let turn_status = match (status, stop_reason) {
            (SubAgentStatus::Succeeded, _) => crate::agent::orchestrator::TurnStatus::Ok,
            (SubAgentStatus::Interrupted, _) => crate::agent::orchestrator::TurnStatus::Interrupted,
            (SubAgentStatus::Failed, SubAgentStopReason::MaxTurns) => {
                crate::agent::orchestrator::TurnStatus::MaxTurnsExceeded
            }
            (SubAgentStatus::Failed | SubAgentStatus::TimedOut, _) => {
                crate::agent::orchestrator::TurnStatus::Failed
            }
        };
        let billing_turn_id = child_ctx
            .usage_scope(crate::session::usage::UsageKind::SubAgent)
            .billing_turn_id;
        crate::session::turns::append_turn_projection(
            &child_ctx,
            crate::session::turns::TurnProjectionSpec {
                billing_turn_id,
                started_at: started_at_rfc3339,
                completed_at: crate::session::stats::chrono_now_rfc3339(),
                elapsed_ms,
                internal: false,
                status: turn_status,
                fallback_user: prompt,
                fallback_assistant: text.clone(),
                tool_call_count: None,
                tool_error_count: None,
                start_seq,
                end_seq,
            },
        )
        .await;

        if !self.silent_parent_display {
            parent_display.render_sub_agent_output_meta(
                &session_id,
                status.as_str(),
                self.label.as_deref(),
                Some(stop_reason.as_str()),
                &display_thinking,
                &display_text,
                stats.total_input_tokens,
                stats.total_output_tokens,
            );
        }

        let _ = child_ctx.stores.stats.flush().await;
        let _ = child_ctx.flush_event_log().await;

        SubAgentResult {
            status,
            stop_reason,
            thinking,
            text,
            diagnostic: diagnostic.map(|detail| bounded_diagnostic(&detail)),
            usage: stats,
            elapsed_ms,
            usage_known: true,
            elapsed_known: true,
        }
    }

    /// Run one child turn without consuming the executor, so callers can
    /// classify the decision into a terminal status themselves.
    async fn run_impl(
        &self,
        prompt: &str,
        scope: Option<crate::agent::turn::TurnExecutionScope>,
    ) -> Result<(TurnDecision, String, String)> {
        let mut executor = match scope {
            Some(scope) => {
                let resolved = crate::config::model_resolver(&self.child_ctx.config)
                    .resolve(&self.child_ctx.config.model);
                TurnExecutor::for_scope(self.child_ctx.clone(), resolved, scope)
            }
            None => TurnExecutor::new(self.child_ctx.clone()),
        };
        let (decision, _effects) = Box::pin(executor.execute(prompt, None)).await?;

        match decision {
            TurnDecision::Stop => {
                // Read back the last assistant message from the CHILD store.
                // The whole text of that message is the result; a child may
                // split its final answer across multiple text blocks.
                let mut result_thinking = String::new();
                let mut result_text = String::new();
                if let Some(line) = self.child_store.last_assistant_message_with_text().await?
                    && let Some(content) = line.get("content")
                {
                    (result_thinking, result_text) = extract_assistant_content(content);
                }
                Ok((TurnDecision::Stop, result_thinking, result_text))
            }
            other => Ok((other, String::new(), String::new())),
        }
    }
}

/// Reuses only a successful scoped child session; keeps deadline and usability state.
pub struct EphemeralChildSession {
    executor: SubAgentExecutor,
    usable: bool,
    deadline: Option<std::time::Instant>,
}

impl Drop for EphemeralChildSession {
    fn drop(&mut self) {
        self.executor.child_ctx.cancel.cancel();
    }
}

impl EphemeralChildSession {
    pub(crate) fn new(executor: SubAgentExecutor, deadline: Option<std::time::Instant>) -> Self {
        Self {
            executor,
            usable: true,
            deadline,
        }
    }

    pub fn session_dir(&self) -> std::path::PathBuf {
        self.executor.child_ctx.paths.home.clone()
    }

    pub async fn run_turn(&mut self, prompt: String) -> crate::runtime::ext::EphemeralChildOutcome {
        use crate::runtime::ext::{EphemeralChildOutcome, EphemeralChildStatus};
        if !self.usable {
            return EphemeralChildOutcome {
                status: EphemeralChildStatus::Failed,
                stop_reason: SubAgentStopReason::Error.as_str().to_string(),
                text: String::new(),
                thinking: String::new(),
                diagnostic: Some(
                    "a failed child session cannot be restarted as a new turn".to_string(),
                ),
                elapsed_ms: 0,
            };
        }
        let deadline = self.deadline.map(tokio::time::Instant::from_std);
        let result = self.executor.execute_turn(prompt, deadline).await;
        self.usable = result.status == SubAgentStatus::Succeeded;
        EphemeralChildOutcome {
            status: match result.status {
                SubAgentStatus::Succeeded => EphemeralChildStatus::Succeeded,
                SubAgentStatus::Failed => EphemeralChildStatus::Failed,
                SubAgentStatus::Interrupted => EphemeralChildStatus::Interrupted,
                SubAgentStatus::TimedOut => EphemeralChildStatus::TimedOut,
            },
            stop_reason: result.stop_reason.as_str().to_string(),
            text: result.text,
            thinking: result.thinking,
            diagnostic: result.diagnostic,
            elapsed_ms: result.elapsed_ms,
        }
    }
}

/// Concatenate every non-empty text block from the last assistant message and
/// keep the first thinking block for TUI display only. String content is the
/// legacy assistant shape and is treated as plain text.
fn extract_assistant_content(content: &serde_json::Value) -> (String, String) {
    match content {
        serde_json::Value::Array(blocks) => extract_assistant_text(blocks),
        serde_json::Value::String(text) => (String::new(), text.clone()),
        _ => (String::new(), String::new()),
    }
}

fn extract_assistant_text(content: &[serde_json::Value]) -> (String, String) {
    let mut thinking = String::new();
    let mut text = String::new();
    for block in content {
        match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "thinking" => {
                if thinking.is_empty()
                    && let Some(t) = block.get("thinking").and_then(|v| v.as_str())
                {
                    thinking = t.to_string();
                }
            }
            "text" => {
                if let Some(t) = block.get("text").and_then(|v| v.as_str())
                    && !t.is_empty()
                {
                    text.push_str(t);
                }
            }
            _ => {}
        }
    }
    (thinking, text)
}

/// Prefer the last assistant text; fall back to streamed text when compaction or
/// cancellation removed it, and never return a blank success payload.
fn resolve_success_text(text: String, captured: String) -> String {
    let text = if text.is_empty() { captured } else { text };
    if text.trim().is_empty() {
        "(no output)".to_string()
    } else {
        text
    }
}

/// Strip control characters (except newline/tab) and truncate to 4096 bytes on
/// a UTF-8 boundary. The diagnostic is model-visible, so it must stay bounded
/// and must never carry raw protocol payloads.
fn bounded_diagnostic(detail: &str) -> String {
    const LIMIT: usize = 4096;
    const MARKER: &str = "\n… [truncated]";
    let mut cleaned = String::with_capacity(detail.len().min(LIMIT));
    for ch in detail.chars() {
        if ch == '\n' || ch == '\t' || !ch.is_control() {
            cleaned.push(ch);
        }
    }
    if cleaned.len() <= LIMIT {
        return cleaned;
    }
    // Reserve room for the marker so the whole diagnostic (text + marker)
    // stays within the model-visible 4096-byte contract.
    let mut end = LIMIT - MARKER.len();
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = cleaned[..end].to_string();
    out.push_str(MARKER);
    debug_assert!(out.len() <= LIMIT);
    out
}

fn bounded_display(text: &str) -> String {
    const LIMIT: usize = 32 * 1024;
    const MARKER: &str = "\n… [truncated]\n";
    if text.len() <= LIMIT {
        return text.to_string();
    }
    let budget = LIMIT - MARKER.len();
    let mut head = budget / 2;
    while head > 0 && !text.is_char_boundary(head) {
        head -= 1;
    }
    let desired_tail = text.len() - (budget - head);
    let mut tail = desired_tail;
    while tail < text.len() && !text.is_char_boundary(tail) {
        tail += 1;
    }
    // The ceil-boundary may add up to 3 bytes; trim the head by the same
    // amount so the result still fits the limit.
    let overflow = tail - desired_tail;
    head = head.saturating_sub(overflow);
    while head > 0 && !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut out = String::with_capacity(LIMIT);
    out.push_str(&text[..head]);
    out.push_str(MARKER);
    out.push_str(&text[tail..]);
    debug_assert!(out.len() <= LIMIT);
    out
}

#[cfg(test)]
async fn prepare_child_home(parent: &Path, child: &Path, fork: bool) -> Result<()> {
    prepare_child_home_with_cancel(parent, child, fork, false, &[], None, None, None).await
}

const CLONE_IDLE: u8 = 0;
const CLONE_RUNNING: u8 = 1;
const CLONE_ABANDONED: u8 = 2;

#[allow(clippy::too_many_arguments)]
async fn prepare_child_home_with_cancel(
    parent: &Path,
    child: &Path,
    fork: bool,
    exclude_artifacts: bool,
    extra_excluded: &[String],
    cancel: Option<crate::cancel::CancellationToken>,
    created: Option<&AtomicBool>,
    clone_state: Option<Arc<std::sync::atomic::AtomicU8>>,
) -> Result<()> {
    if tokio::fs::try_exists(child).await? {
        bail!("sub-agent home already exists: {}", child.display());
    }
    let child_parent = child
        .parent()
        .ok_or_else(|| anyhow::anyhow!("sub-agent home has no parent"))?;
    ensure_real_directory(child_parent).await?;
    if fork {
        if let Some(created) = created {
            created.store(true, Ordering::SeqCst);
        }
        if let Some(state) = &clone_state {
            state.store(CLONE_RUNNING, Ordering::Release);
        }
        let parent = parent.to_path_buf();
        let destination = child.to_path_buf();
        let copy_destination = destination.clone();
        let copy_cancel = cancel.clone();
        let state_flag = clone_state.clone();
        let extra_excluded = extra_excluded.to_vec();
        tokio::task::spawn_blocking(move || {
            let mut result = clone_session_dir_with_options(
                &parent,
                &copy_destination,
                copy_cancel.as_ref(),
                exclude_artifacts,
                &extra_excluded,
            );
            // Single-atomic handshake with `ChildHomeGuard::drop`:
            // - Running -> Idle: guard has not abandoned yet; guard owns future cleanup.
            // - Running -> Abandoned (already switched by Drop): blocking thread owns
            //   cleanup and removes the copied directory before returning.
            if let Some(state) = state_flag
                && state
                    .compare_exchange(
                        CLONE_RUNNING,
                        CLONE_IDLE,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                && result.is_ok()
            {
                let _ = std::fs::remove_dir_all(&copy_destination);
                result = Err(anyhow::anyhow!("sub-agent fork setup abandoned"));
            }
            result
        })
        .await??;
    } else {
        tokio::fs::create_dir(child).await?;
        if let Some(created) = created {
            created.store(true, Ordering::SeqCst);
        }
    }
    #[cfg(test)]
    if child
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("slow_setup_"))
    {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }
    Ok(())
}

/// Removes a partially created child home when setup is cancelled or fails.
/// Disarmed only after the fully constructed `SubAgentExecutor` is returned.
struct ChildHomeGuard {
    path: std::path::PathBuf,
    created: Arc<AtomicBool>,
    /// Single atomic ownership state shared with the blocking fork copy:
    /// `CLONE_RUNNING` hands off deletion to the copy closure via CAS to
    /// `CLONE_ABANDONED`; otherwise `cleanup().await` or `Drop` cleans up.
    clone_state: Arc<std::sync::atomic::AtomicU8>,
    armed: bool,
}

impl ChildHomeGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn take_cleanup_path(&mut self) -> Option<std::path::PathBuf> {
        if !self.armed {
            return None;
        }
        self.armed = false;
        if !self.created.load(Ordering::SeqCst) {
            return None;
        }
        if self
            .clone_state
            .compare_exchange(
                CLONE_RUNNING,
                CLONE_ABANDONED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            return None;
        }
        Some(self.path.clone())
    }

    async fn cleanup(mut self) {
        if let Some(path) = self.take_cleanup_path() {
            let _ = tokio::fs::remove_dir_all(&path).await;
        }
    }
}

impl Drop for ChildHomeGuard {
    fn drop(&mut self) {
        let Some(path) = self.take_cleanup_path() else {
            return;
        };
        // Explicit Err paths call `cleanup().await`; `Drop` runs only when a
        // future is cancelled/dropped mid-setup and must leave the directory
        // removed before returning. Use `block_in_place` on multi-thread Tokio
        // runtimes so other async tasks on this worker are not starved.
        if let Ok(handle) = tokio::runtime::Handle::try_current()
            && handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(|| {
                let _ = std::fs::remove_dir_all(&path);
            });
            return;
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Owns a partially copied fork destination inside the blocking clone.
/// It only cleans up while the copy has not committed; once the copy succeeds,
/// the outer `ChildHomeGuard` owns the directory.
struct CloneDirGuard {
    path: std::path::PathBuf,
    armed: bool,
}

impl Drop for CloneDirGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

async fn ensure_real_directory(path: &Path) -> Result<()> {
    match tokio::fs::create_dir(path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }

    let metadata = tokio::fs::symlink_metadata(path).await?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        bail!(
            "sub-agent directory is not a real directory: {}",
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
fn clone_session_dir(
    source: &Path,
    destination: &Path,
    cancel: Option<&crate::cancel::CancellationToken>,
) -> Result<()> {
    clone_session_dir_with_options(source, destination, cancel, false, &[])
}

fn clone_session_dir_with_options(
    source: &Path,
    destination: &Path,
    cancel: Option<&crate::cancel::CancellationToken>,
    exclude_artifacts: bool,
    extra_excluded: &[String],
) -> Result<()> {
    std::fs::create_dir(destination)?;
    let mut guard = CloneDirGuard {
        path: destination.to_path_buf(),
        armed: true,
    };
    #[cfg(test)]
    if destination
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("slow_clone_"))
    {
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    copy_session_entries(
        source,
        destination,
        true,
        exclude_artifacts,
        extra_excluded,
        cancel,
    )?;
    #[cfg(test)]
    if destination
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with("slow_commit_"))
    {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if cancel.is_some_and(crate::cancel::CancellationToken::is_cancelled) {
        bail!("sub-agent fork cancelled");
    }
    guard.armed = false;
    Ok(())
}

fn copy_session_entries(
    source: &Path,
    destination: &Path,
    root: bool,
    exclude_artifacts: bool,
    extra_excluded: &[String],
    cancel: Option<&crate::cancel::CancellationToken>,
) -> Result<()> {
    for entry in std::fs::read_dir(source)? {
        if cancel.is_some_and(crate::cancel::CancellationToken::is_cancelled) {
            bail!("sub-agent fork cancelled");
        }
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        if root
            && (matches!(
                name.as_ref(),
                "subagents"
                    | "session.lock"
                    | "inputs.json"
                    | "events.jsonl"
                    | "stats.json"
                    | "usage.jsonl"
                    | "session.json"
                    | "turns.jsonl"
                    | "plan-transaction.json"
            ) || extra_excluded
                .iter()
                .any(|excluded| excluded == name.as_ref()))
        {
            continue;
        }
        if root && exclude_artifacts && name.as_ref() == "artifacts" {
            continue;
        }
        // Exclude the image cache tree: child agents own an isolated cache
        // and must never inherit parent objects (v7 §5.1).
        if name.as_ref() == "cache" {
            continue;
        }
        let file_type = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            std::fs::create_dir(&target)?;
            copy_session_entries(
                &entry.path(),
                &target,
                false,
                exclude_artifacts,
                extra_excluded,
                cancel,
            )?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), target)?;
        } else {
            bail!(
                "unsupported entry in session fork: {}",
                entry.path().display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "sub_executor_tests.rs"]
mod tests;
