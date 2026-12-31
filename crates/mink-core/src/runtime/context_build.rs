use crate::cancel::CancellationToken;
use crate::capabilities::{
    CapabilitySnapshot, RuntimeSkill, SkillDiscoveryPolicy, SkillProvider,
    skill_providers_for_policy_with_workspace,
};
use crate::config::ResolvedConfig as Config;
use crate::context::{
    AgentSharedContext, DelegationContext, EventIoContext, SessionPathsContext, SessionStores,
    ToolConfig, ToolRuntimeContext, TurnMediaState,
};
use crate::llm::client::LlmBackend;
use crate::resources::{ResourceHandler, ResourceRouter};
use crate::session::compaction::CompactionEngine;
use crate::session::paths::{self, SessionLayout};
use crate::session::todo::TodoStore;
use crate::session::usage::UsageJournal;
use crate::tools::snapshot::FileSnapshotStore;
use crate::tools::vfs::{ReadOnlyFileSystem, VfsScope};
use crate::ui::{Display, SubAgentStreamSink};
use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

pub struct AgentContextBuild {
    pub role_override: Option<crate::tools::surface::AgentRole>,
    pub session_lease: Option<Arc<crate::session::lease::SessionLease>>,
    pub config: Config,
    pub home: PathBuf,
    /// Value rendered as `home` in the model-visible `<environment>` block.
    ///
    /// Defaults to `home`. Sub-agents run in an isolated home of their own but
    /// mirror the parent session's value here, so a forked child's request head
    /// stays byte-identical to the parent's (provider prefix-cache reuse).
    pub environment_home: Option<PathBuf>,
    pub cwd: PathBuf,
    pub session_id: String,
    pub scope_path: Arc<str>,
    pub session_layout: SessionLayout,
    pub resolved_paths: Option<paths::Paths>,
    pub api_url: String,
    pub display: Arc<dyn Display>,
    pub session_event_sinks: Arc<crate::tools::rim_hooks::SessionEventSinkRegistry>,
    pub sub_stream_tx: Option<Arc<dyn SubAgentStreamSink>>,
    pub cancel: CancellationToken,
    pub interrupt: crate::cancel::InterruptSignal,
    pub is_sub_agent: bool,
    /// Depth of the agent being built (0 = primary).
    pub sub_agent_depth: u32,
    /// Root primary session ID (defaults to `session_id` when unset).
    pub root_session_id: Option<String>,
    pub usage_journal: Option<Arc<UsageJournal>>,
    pub read_only_fs: Option<Arc<dyn ReadOnlyFileSystem>>,
    pub resource_session_id: String,
    pub resource_handlers: Vec<Arc<dyn ResourceHandler>>,
    pub skill_providers: Vec<Arc<dyn SkillProvider>>,
    pub runtime_skills: Vec<RuntimeSkill>,
    pub skill_discovery_policy: SkillDiscoveryPolicy,
    pub llm_backend: Arc<dyn LlmBackend>,
    pub resource_router: Option<Arc<ResourceRouter>>,
    pub capability_snapshot: Option<Arc<CapabilitySnapshot>>,
    pub custom_tools: Vec<crate::runtime::RegisteredCustomTool>,
    pub turn_policies: Vec<Arc<dyn crate::tools::policy_hook::TurnPolicyProvider>>,
    pub checkpoint_providers:
        Vec<Arc<dyn crate::session::compaction::CompactionCheckpointProvider>>,
    pub prefix_source: Option<Arc<dyn crate::runtime::PrefixSource>>,
    pub ptc_runtime: Option<Arc<dyn crate::ptc::PtcRuntime>>,
    /// `Bash` 工具的执行后端（由宿主注入）。
    pub shell_backend: Option<Arc<dyn crate::tools::bash::ShellBackend>>,
    /// `Python` 工具的执行后端（由宿主注入）。
    pub python_backend: Option<Arc<dyn crate::tools::python::PythonBackend>>,
    /// 宿主级异步内置工具分发器（由宿主注入，子代理继承）。
    pub tool_dispatcher: Option<Arc<dyn crate::tools::extension::ToolDispatcher>>,
    /// 是否扫描 `cwd` 下的本地项目指令文件与项目 skills。
    pub local_workspace_discovery: bool,
    pub billing_turn_id_override: Option<String>,
    pub default_tool_mask: Option<crate::tools::policy_hook::ToolExecutionMask>,
    pub default_effect_journal: Option<Arc<dyn crate::tools::policy_hook::ToolEffectJournal>>,
    pub default_tool_observer: Option<Arc<dyn crate::tools::policy_hook::ToolCallObserver>>,
    pub tool_hooks: Arc<crate::tools::rim_hooks::ToolHookRegistry>,
    pub fork_excluded_entries: Vec<String>,
    pub lifecycle: Arc<crate::tools::rim_hooks::RuntimeLifecycle>,
    pub budget_check: Option<Arc<dyn Fn() -> anyhow::Result<()> + Send + Sync>>,
}

pub(crate) struct BuiltAgentContext {
    pub ctx: Arc<AgentSharedContext>,
    pub paths: paths::Paths,
    pub is_new: bool,
}

#[cfg(test)]
tokio::task_local! {
    /// Internal test injection: use this writer instead of opening the
    /// session's own events.jsonl (no production API change).
    pub(crate) static TEST_EVENT_LOG_WRITER: Option<crate::session::event_log::EventLogWriter>;
}

pub(crate) fn default_ptc_runtime(config: &Config) -> Option<Arc<dyn crate::ptc::PtcRuntime>> {
    if config.ptc.mode == crate::ptc::PtcMode::Off {
        return None;
    }
    match config.ptc.backend {
        crate::ptc::PtcBackendKind::SubprocessPython => Some(Arc::new(
            crate::ptc::subprocess_py::SubprocessPythonPtcRuntime::new(config.ptc.clone()),
        )),
        crate::ptc::PtcBackendKind::WasiPython => {
            #[cfg(feature = "python-sandbox")]
            {
                Some(Arc::new(crate::ptc::wasi_py::WasiPythonPtcRuntime::new(
                    config.ptc.clone(),
                    config.sandbox_python.clone(),
                )))
            }
            #[cfg(not(feature = "python-sandbox"))]
            {
                None
            }
        }
    }
}

pub(crate) async fn build_agent_context(params: AgentContextBuild) -> Result<BuiltAgentContext> {
    let mut config = params.config.clone();
    config.session_id = params.session_id.clone();
    let tool_config = ToolConfig::from_config(&config);
    let role = params.role_override.unwrap_or(if params.is_sub_agent {
        crate::tools::surface::AgentRole::SubAgent
    } else {
        crate::tools::surface::AgentRole::Primary
    });
    let (tool_resolution_context, tool_surface, tool_capabilities) =
        crate::context::resolve_tool_runtime(
            &tool_config,
            role,
            params.read_only_fs.is_some(),
            params.sub_agent_depth,
            &params.custom_tools,
        )?;
    let _ = crate::tools::policy_hook::compose_turn_policies(
        &params.turn_policies,
        params.default_tool_mask.clone(),
        params.default_effect_journal.clone(),
        params.default_tool_observer.clone(),
    )?;
    let paths = params.resolved_paths.unwrap_or_else(|| {
        paths::paths_for_layout(
            &params.home,
            &params.cwd,
            &params.session_id,
            params.session_layout,
        )
    });
    let is_new = !paths.events.exists();

    let writes = crate::session::lease::SessionWrites::new(params.session_lease);
    let mut persistence_fault = crate::session::persistence::PersistenceFault::default();
    persistence_fault.writes = writes.clone();
    let (store, stats, artifacts) =
        crate::session::init::init_session_base_at(&paths, persistence_fault.clone()).await?;
    let usage = params
        .usage_journal
        .unwrap_or_else(|| UsageJournal::new(paths.usage.clone()));
    if let Some(provider) = &config.provider_name {
        if let Some(scope) = config.replay_scope() {
            let _ = store.provider.set(scope);
        }
        let _ = usage.provider.set(provider.clone());
    }
    let turns = crate::session::turns::TurnsJournal::new(paths.turns.clone());
    let plan_store = Arc::new(
        crate::session::plan::PlanStore::new(paths.plan.clone(), paths.plan_draft.clone())
            .with_fault(persistence_fault.clone()),
    );
    let todo_store =
        Arc::new(TodoStore::load(paths.todos.clone())?.with_fault(persistence_fault.clone()));
    let input_inbox = Arc::new(crate::session::input::InputInbox::load(
        paths
            .conversation
            .parent()
            .expect("session directory")
            .join("inputs.json"),
        persistence_fault.clone(),
    )?);
    input_inbox.recover(&store).await?;
    let vfs_scope = VfsScope {
        resource_session_id: params.resource_session_id,
        agent_session_id: params.session_id.clone(),
    };
    let capability_snapshot = if let Some(snapshot) = params.capability_snapshot {
        snapshot
    } else {
        let providers = skill_providers_for_policy_with_workspace(
            params.skill_discovery_policy,
            &params.runtime_skills,
            &params.skill_providers,
            params.local_workspace_discovery,
        );
        Arc::new(
            CapabilitySnapshot::load_from_skill_providers_with_workspace(
                &providers,
                &params.cwd,
                &params.home,
                &config.skills,
                params.local_workspace_discovery,
            )?,
        )
    };
    let resource_router = if let Some(router) = params.resource_router {
        router
    } else {
        let mut router = ResourceRouter::with_builtin_handlers();
        for handler in params.resource_handlers {
            router.register(handler, false)?;
        }
        Arc::new(router)
    };
    let event_log_writer = config.log_events.then(|| {
        #[cfg(test)]
        if let Ok(Some(writer)) = TEST_EVENT_LOG_WRITER.try_with(|writer| writer.clone()) {
            return writer;
        }
        crate::session::event_log::EventLogWriter::start_session(
            paths.events.clone(),
            writes.clone(),
        )
    });
    let compaction = Arc::new(
        CompactionEngine::new(
            store.clone(),
            paths.summary.clone(),
            params.api_url.clone(),
            &config,
            stats.clone(),
            usage.clone(),
            params.session_id.clone(),
            params.display.clone(),
            params.cancel.clone(),
            params.interrupt.clone(),
            params.llm_backend.clone(),
            event_log_writer.clone(),
            params.session_event_sinks.clone(),
        )?
        .with_scope_path(params.scope_path.clone())
        .with_fault(persistence_fault.clone())
        .with_checkpoint_providers(params.checkpoint_providers)
        .with_budget_check(params.budget_check.clone()),
    );

    use crate::capabilities::model_capabilities::{
        SessionModelCapabilities, capabilities_path, load_capabilities, save_capabilities,
    };
    use crate::runtime::RuntimeWarningCode as Warning;
    let mut resolved =
        SessionModelCapabilities::resolve(&config.model, &config, params.llm_backend.as_ref());
    use sha2::{Digest, Sha256};
    let dependencies = format!(
        "{}\0{}\0{}\0{}\0{}",
        capability_snapshot.dependency_fingerprint,
        tool_surface.fingerprint(),
        tool_capabilities.fingerprint(),
        config.web.native_search,
        config.web.native_read_url
    );
    resolved.environment_fingerprint = Some(crate::capabilities::fingerprint::hex_lower(
        Sha256::digest(dependencies),
    ));
    let model_capabilities = Arc::new(resolved);
    let path = capabilities_path(&paths.session_dir);
    let mut warnings = Vec::new();
    if tool_config.retrieval_unavailable {
        warnings.push(Warning::RetrievalUnavailable);
    }
    let previous = match load_capabilities(&path) {
        Ok(old) => old,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() != std::io::ErrorKind::InvalidData) =>
        {
            return Err(e);
        }
        Err(_) => {
            warnings.push(Warning::DerivedSnapshotRebuilt);
            None
        }
    };
    if previous.as_ref() != Some(&model_capabilities) {
        if let Some(old) = previous {
            warnings.push(Warning::PrefixChanged);
            if old
                .max_context_tokens
                .is_some_and(|window| window > config.max_context_tokens)
            {
                warnings.push(Warning::ContextBudgetReduced);
            }
            if old.image_input != model_capabilities.image_input {
                warnings.push(Warning::ModelCapabilitiesChanged);
            }
            if old.image_input.supported() && !model_capabilities.image_input.supported() {
                warnings.push(Warning::ImageInputUnavailable);
            }
        }
        save_capabilities(&path, &model_capabilities)?;
    }
    let image_cache = Arc::new(crate::session::image_cache::ImageCache::new(&params.home));
    let this_turn_image_ids = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let warned_image_ids = Arc::new(Mutex::new(std::collections::HashSet::new()));
    let environment_home = params
        .environment_home
        .clone()
        .unwrap_or_else(|| params.home.clone());
    let memo_epoch = compaction.memo_epoch();
    let root_session_id = params
        .root_session_id
        .unwrap_or_else(|| params.session_id.clone());

    let ctx = Arc::new(AgentSharedContext {
        config: config.clone(),
        warnings: Default::default(),
        switched_caps: Default::default(),
        active_model: Mutex::new(crate::config::model_resolver(&config).resolve(&config.model)),
        llm_backend: params.llm_backend,
        cancel: params.cancel,
        interrupt: params.interrupt,
        paths: SessionPathsContext {
            cwd: params.cwd,
            home: params.home,
            environment_home,
            session_layout: params.session_layout,
            api_url: params.api_url,
            events_path: paths.events.clone(),
        },
        stores: SessionStores {
            store,
            artifacts,
            todo_store,
            plan_store: plan_store.clone(),
            input_inbox,
            stats,
            usage,
            turns,
            compaction,
            persistence_fault,
            writes,
            billing_turn_id_override: params.billing_turn_id_override,
            budget_check: params.budget_check,
        },
        tools: ToolRuntimeContext {
            read_memo: Arc::new(Mutex::new(crate::tools::read_memo::ReadMemo::new())),
            memo_epoch,
            memo_mutation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            snapshots: Arc::new(Mutex::new(FileSnapshotStore::default())),
            read_only_fs: params.read_only_fs,
            vfs_scope,
            resource_router,
            capability_snapshot,
            tool_config,
            tool_resolution_context,
            tool_surface,
            tool_capabilities,
            custom_tools: Arc::new(params.custom_tools),
            turn_policies: Arc::new(params.turn_policies),
            default_tool_mask: params.default_tool_mask,
            default_effect_journal: params.default_effect_journal,
            default_tool_observer: params.default_tool_observer,
            tool_hooks: params.tool_hooks,
            prefix_source: params.prefix_source,
            model_capabilities,
            ptc_runtime: params.ptc_runtime.or_else(|| default_ptc_runtime(&config)),
        },
        media: TurnMediaState {
            image_cache,
            this_turn_image_ids,
            warned_image_ids,
        },
        delegation: DelegationContext {
            is_sub_agent: params.is_sub_agent,
            sub_agent_depth: params.sub_agent_depth,
            root_session_id,
            sub_stream_tx: params.sub_stream_tx,
            fork_excluded_entries: Arc::new(params.fork_excluded_entries),
        },
        io: EventIoContext {
            display: params.display,
            session_event_sinks: params.session_event_sinks,
            immutable_prefix: Mutex::new(None),
            event_log_warned: AtomicBool::new(false),
            event_log_writer,
            prefix_build_lock: tokio::sync::Mutex::new(()),
            stream_flush_last: Mutex::new(None),
        },
        scope_path: params.scope_path,
        lifecycle: params.lifecycle,
        shell_backend: params.shell_backend,
        python_backend: params.python_backend,
        tool_dispatcher: params.tool_dispatcher,
    });
    ctx.log_event(crate::events::EventLog::ToolSurface {
        role: format!("{:?}", ctx.tools.tool_resolution_context.role()),
        filesystem_backend: format!(
            "{:?}",
            ctx.tools.tool_resolution_context.filesystem_backend()
        ),
        active: ctx
            .tools
            .tool_surface
            .names()
            .map(str::to_string)
            .collect::<Vec<_>>(),
        hidden: ctx
            .tools
            .tool_surface
            .hidden()
            .iter()
            .map(
                |(name, reason)| serde_json::json!({"name": name, "reason": format!("{reason:?}")}),
            )
            .collect::<Vec<_>>(),
        surface_fingerprint: ctx.tools.tool_surface.fingerprint().to_string(),
    });
    ctx.log_event(crate::events::EventLog::ToolCapabilityResolution {
        bindings: ctx
            .tools
            .tool_capabilities
            .iter()
            .map(|(capability, binding)| {
                serde_json::json!({
                    "capability": format!("{capability:?}"),
                    "primary": binding.primary.tool,
                    "tier": format!("{:?}", binding.primary.tier),
                    "alternatives": binding.alternatives.iter().map(|provider| provider.tool.clone()).collect::<Vec<_>>(),
                    "use_scope": format!("{:?}", binding.primary.use_scope),
                })
            })
            .collect::<Vec<_>>(),
        capability_fingerprint: ctx.tools.tool_capabilities.fingerprint().to_string(),
    });

    // One-time UI hint for text-only sessions (v7 §3.4): never part of the
    // system prompt or conversation. Sub-agents stay silent (the parent
    // already explained the session).
    if !ctx.delegation.is_sub_agent && ctx.tools.model_capabilities.image_input.limits().is_none() {
        ctx.io.display.render_info(
            "This session's model does not declare image input: Read treats image files as text. Use a vision model (e.g. deepseek-v4-flash-vision-exp) or set [provider] image_input = \"on\" in .minkrc.",
        );
    }

    for code in warnings {
        ctx.warn(code);
    }
    Ok(BuiltAgentContext { ctx, paths, is_new })
}
