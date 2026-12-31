use crate::capabilities::{CapabilityExposure, RuntimeSkill, SkillDiscoveryPolicy, SkillProvider};
use crate::config::{
    ContextStrategy, EditMode, OutputFormat, ResolvedConfig as Config, SandboxConfig,
    SandboxPythonConfig, ToolApprovalMode, ToolApprovalPolicy,
};
use crate::llm::client::{LlmBackend, TokenParamKind};
use crate::resources::ResourceHandler;
use crate::runtime::config::{
    AgentRuntimeConfig, first_prompt_from_config, session_policy_from_config,
};
use crate::runtime::extensions::{PostInitHook, PrefixSource};
use crate::runtime::{EventSink, SessionPolicy};
use crate::session::paths::SessionLayout;
use crate::tools::vfs::ReadOnlyFileSystem;
use crate::ui::SubAgentStreamSink;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

impl std::fmt::Debug for ProviderOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderOptions")
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}
#[derive(Clone)]
pub struct ProviderOptions {
    pub model: String,
    pub model_aliases: BTreeMap<String, String>,
    pub api_key: String,
    pub base_url: String,
    pub reasoning_effort: Option<String>,
    pub include_usage: bool,
    pub token_param: TokenParamKind,
    pub tool_choice: Option<serde_json::Value>,
    pub extra_body: BTreeMap<String, serde_json::Value>,
    /// provider HTTP 请求总超时（秒，`0` = 不设总超时）。
    pub http_timeout_secs: u64,
}

#[derive(Debug, Clone)]
pub struct GenerationOptions {
    pub max_tokens: i32,
    pub max_turns: i32,
    pub first_event_timeout_secs: i32,
    pub idle_timeout_secs: i32,
    pub wait_heartbeat_secs: i32,
}

#[derive(Debug, Clone)]
pub struct ContextPolicy {
    pub max_context_tokens: usize,
    pub compact_pct: u8,
    pub reserve_tokens: usize,
    pub compact_tail_tokens: usize,
    pub compact_max_output_tokens: i32,
    pub compact_input_reduction: bool,
    pub strategy: ContextStrategy,
}

#[derive(Debug, Clone)]
pub struct ToolOptions {
    pub timeout_secs: i32,
    /// 单次 Bash/Python/自定义工具调用的超时上限（默认 7200 秒）。
    pub timeout_max_secs: i32,
    pub sub_agent_timeout_secs: i32,
    pub sub_agent_max_depth: u32,
    pub result_max_bytes: usize,
    pub file_write_max_bytes: usize,
    pub edit_mode: EditMode,
    pub edit_fuzzy_match: bool,
    pub edit_fuzzy_threshold: f64,
    pub edit_enforce_seen_lines: bool,
    pub max_search_files: usize,
    pub max_search_results: usize,
    pub enabled_tools: Option<Vec<String>>,
    pub approval_mode: ToolApprovalMode,
    pub approval: BTreeMap<String, ToolApprovalPolicy>,
}

impl Default for ProviderOptions {
    fn default() -> Self {
        let config = Config::default();
        Self {
            model: config.model,
            model_aliases: config.model_aliases,
            api_key: config.api_key,
            base_url: config.base_url,
            reasoning_effort: config.openai_reasoning_effort,
            include_usage: config.openai_include_usage,
            token_param: config.openai_token_param,
            tool_choice: config.openai_tool_choice,
            extra_body: config.openai_extra_body,
            http_timeout_secs: config.provider_http_timeout_secs,
        }
    }
}

impl Default for GenerationOptions {
    fn default() -> Self {
        let config = Config::default();
        Self {
            max_tokens: config.max_tokens,
            max_turns: config.max_turns,
            first_event_timeout_secs: config.llm_first_event_timeout_secs,
            idle_timeout_secs: config.llm_idle_timeout_secs,
            wait_heartbeat_secs: config.llm_wait_heartbeat_secs,
        }
    }
}

impl Default for ContextPolicy {
    fn default() -> Self {
        let config = Config::default();
        Self {
            max_context_tokens: config.max_context_tokens,
            compact_pct: config.context_compact_pct,
            reserve_tokens: config.context_reserve_tokens,
            compact_tail_tokens: config.context_compact_tail_tokens,
            compact_max_output_tokens: config.context_compact_max_output_tokens,
            compact_input_reduction: config.context_compact_input_reduction,
            strategy: config.context_strategy,
        }
    }
}

impl Default for ToolOptions {
    fn default() -> Self {
        let config = Config::default();
        Self {
            timeout_secs: config.tool_timeout_secs,
            timeout_max_secs: config.tool_timeout_max_secs,
            sub_agent_timeout_secs: config.sub_agent_timeout_secs,
            sub_agent_max_depth: config.sub_agent_max_depth,
            result_max_bytes: config.tool_result_max_bytes,
            file_write_max_bytes: config.file_write_max_bytes,
            edit_mode: config.edit_mode,
            edit_fuzzy_match: config.edit_fuzzy_match,
            edit_fuzzy_threshold: config.edit_fuzzy_threshold,
            edit_enforce_seen_lines: config.edit_enforce_seen_lines,
            max_search_files: config.max_search_files,
            max_search_results: config.max_search_results,
            enabled_tools: config.enabled_tools,
            approval_mode: config.tool_approval_mode,
            approval: config.tool_approval,
        }
    }
}

/// Ergonomic builder for embedding mink from Rust.
///
/// This is the single public configuration entry point for [`AgentRuntime`](crate::runtime::AgentRuntime).
/// Runtime policy is applied through grouped option values and typed extension methods.
pub struct AgentOptions {
    config: Config,
    home: PathBuf,
    cwd: PathBuf,
    session: SessionPolicy,
    session_layout: SessionLayout,
    session_overridden: bool,
    first_prompt: Option<String>,
    first_prompt_overridden: bool,
    event_sink: Option<Arc<dyn EventSink>>,
    session_event_sinks: Vec<Arc<dyn crate::runtime::SessionEventSink>>,
    sub_stream_tx: Option<Arc<dyn SubAgentStreamSink>>,
    read_only_fs: Option<Arc<dyn ReadOnlyFileSystem>>,
    resource_handlers: Vec<Arc<dyn ResourceHandler>>,
    skill_providers: Vec<Arc<dyn SkillProvider>>,
    runtime_skills: Vec<RuntimeSkill>,
    skill_discovery_policy: SkillDiscoveryPolicy,
    llm_backend: Option<Arc<dyn LlmBackend>>,
    resource_session_id: Option<String>,
    custom_tools: crate::runtime::config::ToolRegistrations,
    turn_policies: Vec<Arc<dyn crate::tools::policy_hook::TurnPolicyProvider>>,
    checkpoint_providers: Vec<Arc<dyn crate::session::compaction::CompactionCheckpointProvider>>,
    prefix_source: Option<Arc<dyn PrefixSource>>,
    post_init_hooks: Vec<Arc<dyn PostInitHook>>,
    tool_execution_gates: Vec<Arc<dyn crate::tools::rim_hooks::ToolExecutionGate>>,
    tool_output_filters: Vec<Arc<dyn crate::tools::rim_hooks::ToolOutputFilter>>,
    model_request_hooks: Vec<Arc<dyn crate::tools::rim_hooks::ModelRequestHook>>,
    fork_excluded_entries: Vec<String>,
    on_closing: Vec<(String, Box<dyn FnOnce() + Send>)>,
    teardowns: Vec<(String, Box<dyn FnOnce() + Send>)>,
    ptc_runtime: Option<Arc<dyn crate::ptc::PtcRuntime>>,
    shell_backend: Option<Arc<dyn crate::tools::bash::ShellBackend>>,
    python_backend: Option<Arc<dyn crate::tools::python::PythonBackend>>,
    tool_dispatcher: Option<Arc<dyn crate::tools::extension::ToolDispatcher>>,
    local_workspace_discovery: bool,
}

impl AgentOptions {
    /// Create options from default mink configuration and explicit home/cwd.
    ///
    /// `AgentOptions` defaults to [`SessionLayout::Isolated`]: the supplied
    /// `home` is treated as the concrete session directory. Use
    /// [`AgentOptions::with_direct_sessions`] when `home` is a shared root that
    /// should contain one child directory per `session_id`, or
    /// [`AgentOptions::with_home_scoped_sessions`] /
    /// [`AgentOptions::with_project_scoped_sessions`] for SDK/CLI-compatible
    /// layouts.
    ///
    /// Provider defaults, config files, and environment merging are not applied here.
    pub fn new(home: impl Into<PathBuf>, cwd: impl Into<PathBuf>) -> Self {
        let config = Config::default();
        let first_prompt = first_prompt_from_config(&config);
        let session = session_policy_from_config(&config);
        Self {
            config,
            home: home.into(),
            cwd: cwd.into(),
            session,
            session_layout: SessionLayout::Isolated,
            session_overridden: false,
            first_prompt,
            first_prompt_overridden: false,
            event_sink: None,
            session_event_sinks: Vec::new(),
            sub_stream_tx: None,
            read_only_fs: None,
            resource_handlers: Vec::new(),
            skill_providers: Vec::new(),
            runtime_skills: Vec::new(),
            skill_discovery_policy: SkillDiscoveryPolicy::Defaults,
            llm_backend: None,
            resource_session_id: None,
            custom_tools: Default::default(),
            turn_policies: Vec::new(),
            checkpoint_providers: Vec::new(),
            prefix_source: None,
            post_init_hooks: Vec::new(),
            tool_execution_gates: Vec::new(),
            tool_output_filters: Vec::new(),
            model_request_hooks: Vec::new(),
            fork_excluded_entries: Vec::new(),
            on_closing: Vec::new(),
            teardowns: Vec::new(),
            ptc_runtime: None,
            shell_backend: None,
            python_backend: None,
            tool_dispatcher: None,
            local_workspace_discovery: true,
        }
    }

    pub fn with_provider_options(mut self, options: ProviderOptions) -> Self {
        self.config.model = options.model;
        self.config.model_aliases = options.model_aliases;
        self.config.api_key = options.api_key;
        self.config.base_url = options.base_url;
        self.config.openai_reasoning_effort = options.reasoning_effort;
        self.config.openai_include_usage = options.include_usage;
        self.config.openai_token_param = options.token_param;
        self.config.openai_tool_choice = options.tool_choice;
        self.config.openai_extra_body = options.extra_body;
        self.config.provider_http_timeout_secs = options.http_timeout_secs;
        self
    }

    pub fn with_generation_options(mut self, options: GenerationOptions) -> Self {
        self.config.max_tokens = options.max_tokens;
        self.config.max_turns = options.max_turns;
        self.config.llm_first_event_timeout_secs = options.first_event_timeout_secs;
        self.config.llm_idle_timeout_secs = options.idle_timeout_secs;
        self.config.llm_wait_heartbeat_secs = options.wait_heartbeat_secs;
        self
    }

    pub fn with_context_policy(mut self, policy: ContextPolicy) -> Self {
        self.config.max_context_tokens = policy.max_context_tokens;
        self.config.context_compact_pct = policy.compact_pct;
        self.config.context_reserve_tokens = policy.reserve_tokens;
        self.config.context_compact_tail_tokens = policy.compact_tail_tokens;
        self.config.context_compact_max_output_tokens = policy.compact_max_output_tokens;
        self.config.context_compact_input_reduction = policy.compact_input_reduction;
        self.config.context_strategy = policy.strategy;
        self
    }

    pub fn with_tool_options(mut self, options: ToolOptions) -> Self {
        self.config.tool_timeout_secs = options.timeout_secs;
        self.config.tool_timeout_max_secs = options.timeout_max_secs;
        self.config.sub_agent_timeout_secs = options.sub_agent_timeout_secs;
        self.config.sub_agent_max_depth = options.sub_agent_max_depth;
        self.config.tool_result_max_bytes = options.result_max_bytes;
        self.config.file_write_max_bytes = options.file_write_max_bytes;
        self.config.edit_mode = options.edit_mode;
        self.config.edit_fuzzy_match = options.edit_fuzzy_match;
        self.config.edit_fuzzy_threshold = options.edit_fuzzy_threshold;
        self.config.edit_enforce_seen_lines = options.edit_enforce_seen_lines;
        self.config.max_search_files = options.max_search_files;
        self.config.max_search_results = options.max_search_results;
        self.config.enabled_tools = options.enabled_tools;
        self.config.tool_approval_mode = options.approval_mode;
        self.config.tool_approval = options.approval;
        self
    }

    pub fn with_signal_policy(mut self, policy: crate::config::SignalPolicy) -> Self {
        self.config.signal_policy = policy;
        self
    }

    /// Bounded LLM recovery policy (format window + request retries).
    pub fn with_llm_recovery(mut self, policy: crate::config::LlmRecoveryPolicy) -> Self {
        self.config.llm_recovery = policy;
        self
    }

    pub fn with_interactive(mut self, interactive: bool) -> Self {
        self.config.interactive = interactive;
        self
    }

    pub fn with_model_alias(mut self, alias: impl Into<String>, model: impl Into<String>) -> Self {
        self.config.model_aliases.insert(alias.into(), model.into());
        self
    }

    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.home = home.into();
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = cwd.into();
        self
    }

    fn has_external_ptc_executor(&self) -> bool {
        self.ptc_runtime.is_some()
            || self
                .tool_dispatcher
                .as_ref()
                .is_some_and(|dispatcher| dispatcher.handles("RunCode"))
    }

    /// Validate the resolved runtime configuration before creating a session.
    /// This is the same check used by the runtime builder, exposed for hosts
    /// that need to reject layered config before handing it to the runtime.
    pub fn validate_runtime_config(&self) -> anyhow::Result<()> {
        crate::config::validate_runtime_config_with_options(
            &self.config,
            self.has_external_ptc_executor(),
        )?;
        crate::runtime::config::validate_surface(
            &self.config,
            self.read_only_fs.is_some(),
            self.custom_tools.snapshot(),
        )?;
        Ok(())
    }

    pub fn with_session(mut self, session: SessionPolicy) -> Self {
        self.session = session;
        self.session_overridden = true;
        self
    }

    pub fn with_session_layout(mut self, layout: SessionLayout) -> Self {
        self.session_layout = layout;
        self
    }

    pub fn with_project_scoped_sessions(self) -> Self {
        self.with_session_layout(SessionLayout::ProjectScoped)
    }

    /// Store sessions under `home/.mink/sessions/<session_id>`.
    pub fn with_home_scoped_sessions(self) -> Self {
        self.with_session_layout(SessionLayout::HomeScoped)
    }

    /// Store sessions under `home/<session_id>`.
    pub fn with_direct_sessions(self) -> Self {
        self.with_session_layout(SessionLayout::Direct)
    }

    /// Treat `home` itself as the current session directory.
    pub fn with_isolated_sessions(self) -> Self {
        self.with_session_layout(SessionLayout::Isolated)
    }

    pub fn with_event_sink(mut self, event_sink: Arc<dyn EventSink>) -> Self {
        self.event_sink = Some(event_sink);
        self
    }

    /// Observe the typed durable event stream (`events.jsonl` vocabulary).
    ///
    /// The sink runs synchronously on the logging thread and must not block.
    /// Use [`crate::runtime::SessionEventSink::wants`] to filter high-volume
    /// or sensitive events. Delivery is independent of `log_events`.
    pub fn with_session_event_sink(
        mut self,
        sink: Arc<dyn crate::runtime::SessionEventSink>,
    ) -> Self {
        self.add_session_event_sink(sink);
        self
    }

    pub fn add_session_event_sink(&mut self, sink: Arc<dyn crate::runtime::SessionEventSink>) {
        self.session_event_sinks.push(sink);
    }

    pub fn with_sub_stream_tx(mut self, sub_stream_tx: Arc<dyn SubAgentStreamSink>) -> Self {
        self.sub_stream_tx = Some(sub_stream_tx);
        self
    }

    pub fn with_llm_backend(mut self, backend: Arc<dyn LlmBackend>) -> Self {
        self.llm_backend = Some(backend);
        self
    }

    /// 注入 `Bash` 工具的执行后端。
    ///
    /// 默认后端是本机 `bash -lc`；受限平台（不允许 `execve`）由宿主提供
    /// 自己的实现（例如通过外部执行核），`Bash` 的工具名与上层语义不变。
    pub fn with_shell_backend(
        mut self,
        backend: Arc<dyn crate::tools::bash::ShellBackend>,
    ) -> Self {
        self.shell_backend = Some(backend);
        self
    }

    /// 注入 `Python` 工具的执行后端。
    ///
    /// 默认后端启动本机 `python3`；没有系统 Python 的平台由宿主提供自己的
    /// 实现（例如进程内嵌 CPython），工具名与上层语义不变。
    pub fn with_python_backend(
        mut self,
        backend: Arc<dyn crate::tools::python::PythonBackend>,
    ) -> Self {
        self.python_backend = Some(backend);
        self
    }

    /// 注入宿主级异步工具分发器，按 Tool Call 粒度接管内置执行面工具。
    ///
    /// 控制面工具（`Todo*`/`Plan*`/`SelectProjection`/`SubAgent`）与云端会话资源
    /// URI（`artifact://`/`skill://`/`rule://`/`session://`/`image://` 等）始终由内核执行。
    pub fn with_tool_dispatcher(
        mut self,
        dispatcher: Arc<dyn crate::tools::extension::ToolDispatcher>,
    ) -> Self {
        self.tool_dispatcher = Some(dispatcher);
        self
    }

    /// 控制是否扫描 `cwd` 下的本地项目指令文件（`AGENTS.md`/`CLAUDE.md` 等）与
    /// 项目 skills（`.claude/skills`、`skills/`）。默认为 `true`。
    ///
    /// 云端推理 + 远端执行部署时建议设为 `false`，避免逻辑 `cwd` 与服务端容器目录
    /// 同名时误读服务端本地文件。
    pub fn with_local_workspace_discovery(mut self, enabled: bool) -> Self {
        self.local_workspace_discovery = enabled;
        self
    }

    /// Declare the image-input capability explicitly (v7 §3.1).
    ///
    /// Priority is explicit config > backend declaration > Unsupported.
    /// Without this, image reading stays disabled even for vision-capable
    /// endpoints unless the backend declares it.
    pub fn with_image_input(
        mut self,
        capability: crate::capabilities::model_capabilities::ImageInputCapability,
    ) -> Self {
        self.config.image_input = Some(capability);
        self
    }

    /// Replace the backend-declared vision model list (v7 §3.1). An empty
    /// list disables image capture for every model; the default built-in list
    /// is `deepseek-v4-flash-vision-exp`.
    pub fn with_vision_models(mut self, models: Vec<String>) -> Self {
        self.config.vision_models = models;
        self
    }

    /// Override a subset of the resolved image limits (`.minkrc
    /// [provider.image]` equivalent). Only fields that are `Some` are
    /// applied; an `Unsupported` capability is never enabled by overrides
    /// (use `with_image_input` for that).
    pub fn with_image_limits(
        mut self,
        overrides: crate::capabilities::model_capabilities::ImageLimitsOverrides,
    ) -> Self {
        self.config.image_limits = Some(overrides);
        self
    }

    /// The currently configured vision model list (built-in defaults unless
    /// replaced via `with_vision_models`). Used by CLI layers that construct
    /// their own backend so user configuration is honored.
    pub fn vision_models(&self) -> &[String] {
        &self.config.vision_models
    }

    pub fn with_openai_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        let effort = effort.into();
        self.config.openai_reasoning_effort = Some(effort);
        self
    }

    pub fn with_openai_include_usage(mut self, include_usage: bool) -> Self {
        self.config.openai_include_usage = include_usage;
        self
    }

    pub fn with_openai_token_param(mut self, token_param: TokenParamKind) -> Self {
        self.config.openai_token_param = token_param;
        self
    }

    pub fn with_openai_tool_choice(mut self, tool_choice: impl Into<serde_json::Value>) -> Self {
        self.config.openai_tool_choice = Some(tool_choice.into());
        self
    }

    pub fn with_openai_extra_body(
        mut self,
        extra_body: BTreeMap<String, serde_json::Value>,
    ) -> Self {
        self.config.openai_extra_body = extra_body;
        self
    }

    /// provider HTTP 请求总超时（秒）；`0` 表示不设总超时（长流式生成只受
    /// 首事件 / 空闲期限兜底）。默认 7200 秒。
    pub fn with_provider_http_timeout_secs(mut self, seconds: u64) -> Self {
        self.config.provider_http_timeout_secs = seconds;
        self
    }

    /// Replace local Read/Glob/Grep access with a synchronous read-only VFS.
    pub fn with_read_only_file_system(mut self, fs: Arc<dyn ReadOnlyFileSystem>) -> Self {
        self.read_only_fs = Some(fs);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_resource_handler(mut self, handler: Arc<dyn ResourceHandler>) -> Self {
        self.resource_handlers.push(handler);
        self
    }

    pub fn with_skill_provider(mut self, provider: Arc<dyn SkillProvider>) -> Self {
        self.skill_providers.push(provider);
        self
    }

    pub fn with_runtime_skill(mut self, skill: RuntimeSkill) -> Self {
        self.runtime_skills.push(skill);
        self
    }

    pub fn with_runtime_skill_content(
        self,
        name: impl Into<String>,
        description: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        self.with_runtime_skill(RuntimeSkill {
            name: name.into(),
            description: description.into(),
            content: content.into(),
            exposure: CapabilityExposure::ModelDiscoverable,
            revision: None,
        })
    }

    pub fn with_skill_discovery_policy(mut self, policy: SkillDiscoveryPolicy) -> Self {
        self.skill_discovery_policy = policy;
        self
    }

    /// Override the knowledge-base scope passed to the read-only VFS.
    ///
    /// When omitted, the resolved runtime session id is used. Child agents
    /// inherit this value while retaining their own agent session id.
    pub fn with_resource_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.resource_session_id = Some(session_id.into());
        self
    }

    pub fn with_tool(mut self, tool: Arc<dyn crate::runtime::tools::AgentTool>) -> Self {
        self.add_tool(tool);
        self
    }

    pub fn add_tool(&mut self, tool: Arc<dyn crate::runtime::tools::AgentTool>) {
        self.custom_tools.push(tool);
    }

    pub fn with_turn_policy(
        mut self,
        policy: Arc<dyn crate::tools::policy_hook::TurnPolicyProvider>,
    ) -> Self {
        self.add_turn_policy(policy);
        self
    }

    pub fn add_turn_policy(
        &mut self,
        policy: Arc<dyn crate::tools::policy_hook::TurnPolicyProvider>,
    ) {
        self.turn_policies.push(policy);
    }

    pub fn with_compaction_checkpoint_provider(
        mut self,
        provider: Arc<dyn crate::session::compaction::CompactionCheckpointProvider>,
    ) -> Self {
        self.add_compaction_checkpoint_provider(provider);
        self
    }

    pub fn add_compaction_checkpoint_provider(
        &mut self,
        provider: Arc<dyn crate::session::compaction::CompactionCheckpointProvider>,
    ) {
        self.checkpoint_providers.push(provider);
    }

    /// Supply an alternative immutable prefix (system prompt + tool schemas)
    /// consulted before the compiled prompt on every prefix build.
    pub fn with_prefix_source(mut self, source: Arc<dyn PrefixSource>) -> Self {
        self.prefix_source = Some(source);
        self
    }

    /// Run a hook once after the session context is built, before the first
    /// LLM request, with a read-only view of the resolved prompt/tools and an
    /// event appender (see [`crate::runtime::PostInitContext`]). Multiple hooks run in order;
    /// any failure aborts startup (fail-closed).
    pub fn with_post_init_hook(mut self, hook: Arc<dyn PostInitHook>) -> Self {
        self.add_post_init_hook(hook);
        self
    }

    pub fn add_post_init_hook(&mut self, hook: Arc<dyn PostInitHook>) {
        self.post_init_hooks.push(hook);
    }

    /// Attach an asynchronous pre-execution tool gate (covering direct, PTC
    /// nested, and sub-agent tool executions).
    pub fn with_tool_execution_gate(
        mut self,
        gate: Arc<dyn crate::tools::rim_hooks::ToolExecutionGate>,
    ) -> Self {
        self.add_tool_execution_gate(gate);
        self
    }

    pub fn add_tool_execution_gate(
        &mut self,
        gate: Arc<dyn crate::tools::rim_hooks::ToolExecutionGate>,
    ) {
        self.tool_execution_gates.push(gate);
    }

    /// Attach a synchronous tool output filter running before artifact spill
    /// and conversation persistence.
    pub fn with_tool_output_filter(
        mut self,
        filter: Arc<dyn crate::tools::rim_hooks::ToolOutputFilter>,
    ) -> Self {
        self.add_tool_output_filter(filter);
        self
    }

    pub fn add_tool_output_filter(
        &mut self,
        filter: Arc<dyn crate::tools::rim_hooks::ToolOutputFilter>,
    ) {
        self.tool_output_filters.push(filter);
    }

    /// Attach an asynchronous pre-model-request hook injecting single-request
    /// ephemeral context blocks without modifying `ImmutablePrefix`.
    pub fn with_model_request_hook(
        mut self,
        hook: Arc<dyn crate::tools::rim_hooks::ModelRequestHook>,
    ) -> Self {
        self.add_model_request_hook(hook);
        self
    }

    pub fn add_model_request_hook(
        &mut self,
        hook: Arc<dyn crate::tools::rim_hooks::ModelRequestHook>,
    ) {
        self.model_request_hooks.push(hook);
    }

    /// Exclude a root-level session entry name when cloning a session directory
    /// for forked child agents.
    pub fn add_fork_excluded_entry(&mut self, entry_name: impl Into<String>) {
        let name = entry_name.into();
        if !name.is_empty() && !self.fork_excluded_entries.contains(&name) {
            self.fork_excluded_entries.push(name);
        }
    }

    /// Builder variant of [`Self::add_fork_excluded_entry`].
    pub fn with_fork_excluded_entry(mut self, entry_name: impl Into<String>) -> Self {
        self.add_fork_excluded_entry(entry_name);
        self
    }

    /// Register a LIFO closing callback executed once when the runtime enters
    /// the closing phase (before active turns finish draining).
    pub fn add_on_closing(&mut self, label: impl Into<String>, f: impl FnOnce() + Send + 'static) {
        self.on_closing.push((label.into(), Box::new(f)));
    }

    pub fn with_on_closing(
        mut self,
        label: impl Into<String>,
        f: impl FnOnce() + Send + 'static,
    ) -> Self {
        self.add_on_closing(label, f);
        self
    }

    /// Register a LIFO teardown callback executed on startup failure rollback,
    /// `AgentRuntime::shutdown()`, or `AgentRuntime::drop()`.
    pub fn add_teardown(&mut self, label: impl Into<String>, f: impl FnOnce() + Send + 'static) {
        self.teardowns.push((label.into(), Box::new(f)));
    }

    pub fn with_teardown(
        mut self,
        label: impl Into<String>,
        f: impl FnOnce() + Send + 'static,
    ) -> Self {
        self.add_teardown(label, f);
        self
    }

    /// Apply a composable [`RuntimePlugin`](crate::tools::rim_hooks::RuntimePlugin)
    /// to these options.
    pub fn apply_plugin(
        &mut self,
        plugin: &dyn crate::tools::rim_hooks::RuntimePlugin,
    ) -> anyhow::Result<()> {
        plugin.install_into(self)
    }

    pub fn with_plugin(
        mut self,
        plugin: &dyn crate::tools::rim_hooks::RuntimePlugin,
    ) -> anyhow::Result<Self> {
        self.apply_plugin(plugin)?;
        Ok(self)
    }

    pub fn with_tools<I>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = Arc<dyn crate::runtime::tools::AgentTool>>,
    {
        for tool in tools {
            self.add_tool(tool);
        }
        self
    }

    /// Set the metadata first prompt without changing turn execution input.
    pub fn with_first_prompt(mut self, first_prompt: impl Into<String>) -> Self {
        self.first_prompt = Some(first_prompt.into());
        self.first_prompt_overridden = true;
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.config.model = model.into();
        self
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.config.api_key = api_key.into();
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.config.base_url = base_url.into();
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: i32) -> Self {
        self.config.max_tokens = max_tokens;
        self
    }

    pub fn with_max_turns(mut self, max_turns: i32) -> Self {
        self.config.max_turns = max_turns;
        self
    }

    pub fn with_max_context_tokens(mut self, max_context_tokens: usize) -> Self {
        self.config.max_context_tokens = max_context_tokens;
        self
    }

    pub fn with_context_compact_pct(mut self, pct: u8) -> Self {
        self.config.context_compact_pct = pct;
        self
    }

    pub fn with_context_reserve_tokens(mut self, tokens: usize) -> Self {
        self.config.context_reserve_tokens = tokens;
        self
    }

    pub fn with_context_compact_tail_tokens(mut self, tokens: usize) -> Self {
        self.config.context_compact_tail_tokens = tokens;
        self
    }

    pub fn with_context_compact_max_output_tokens(mut self, tokens: i32) -> Self {
        self.config.context_compact_max_output_tokens = tokens;
        self
    }

    pub fn with_context_compact_input_reduction(mut self, enabled: bool) -> Self {
        self.config.context_compact_input_reduction = enabled;
        self
    }

    pub fn with_context_strategy(mut self, strategy: crate::config::ContextStrategy) -> Self {
        self.config.context_strategy = strategy;
        self
    }

    pub fn with_tool_timeout_secs(mut self, secs: i32) -> Self {
        self.config.tool_timeout_secs = secs;
        self
    }

    /// 设置单次 Bash/Python/自定义工具调用的超时上限（默认 7200 秒，至少 5 秒）。
    pub fn with_tool_timeout_max_secs(mut self, secs: i32) -> Self {
        self.config.tool_timeout_max_secs = secs;
        self
    }

    pub fn with_sub_agent_timeout_secs(mut self, secs: i32) -> Self {
        self.config.sub_agent_timeout_secs = secs;
        self
    }

    /// Maximum delegation depth (0 disables delegation; default 1).
    pub fn with_sub_agent_max_depth(mut self, depth: u32) -> Self {
        self.config.sub_agent_max_depth = depth;
        self
    }

    pub fn with_llm_timeouts(
        mut self,
        first_event_secs: i32,
        idle_secs: i32,
        wait_heartbeat_secs: i32,
    ) -> Self {
        self.config.llm_first_event_timeout_secs = first_event_secs;
        self.config.llm_idle_timeout_secs = idle_secs;
        self.config.llm_wait_heartbeat_secs = wait_heartbeat_secs;
        self
    }

    pub fn with_tool_result_max_bytes(mut self, bytes: usize) -> Self {
        self.config.tool_result_max_bytes = bytes;
        self
    }

    pub fn with_file_write_max_bytes(mut self, bytes: usize) -> Self {
        self.config.file_write_max_bytes = bytes;
        self
    }

    pub fn with_edit_mode(mut self, mode: EditMode) -> Self {
        self.config.edit_mode = mode;
        self
    }

    pub fn with_edit_fuzzy_match(mut self, enabled: bool) -> Self {
        self.config.edit_fuzzy_match = enabled;
        self
    }

    pub fn with_edit_fuzzy_threshold(mut self, threshold: f64) -> Self {
        self.config.edit_fuzzy_threshold = threshold;
        self
    }

    pub fn with_edit_enforce_seen_lines(mut self, enabled: bool) -> Self {
        self.config.edit_enforce_seen_lines = enabled;
        self
    }

    pub fn with_search_limits(mut self, max_files: usize, max_results: usize) -> Self {
        self.config.max_search_files = max_files;
        self.config.max_search_results = max_results;
        self
    }

    pub fn with_output_format(mut self, output_format: OutputFormat) -> Self {
        self.config.output_format = output_format;
        self
    }

    pub fn with_verbose(mut self, verbose: bool) -> Self {
        self.config.verbose = verbose;
        self
    }

    pub fn with_log_events(mut self, log_events: bool) -> Self {
        self.config.log_events = log_events;
        self
    }

    pub fn with_selected_skills<I, S>(mut self, skills: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config.skills = skills.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_mission_file(mut self, mission_file: impl Into<PathBuf>) -> Self {
        self.config.mission_file = Some(mission_file.into());
        self
    }

    pub fn with_mission_content(mut self, mission_content: impl Into<String>) -> Self {
        self.config.mission_content = Some(mission_content.into());
        self
    }

    /// Set sandbox configuration on the embedded runtime config.
    ///
    /// This does not sandbox the current process. Full process isolation still
    /// requires an executable boundary: call `sandbox::reexec_in_sandbox()` from
    /// a CLI/SDK process or a private hidden worker before starting the runtime.
    pub fn with_sandbox(mut self, sandbox: SandboxConfig) -> Self {
        self.config.sandbox = sandbox;
        self
    }

    pub fn with_sandbox_python(mut self, sandbox_python: SandboxPythonConfig) -> Self {
        self.config.sandbox_python = sandbox_python;
        self
    }

    /// Configure independent opt-ins for DeepSeek web retrieval.
    pub fn with_web_options(mut self, web: crate::runtime::WebOptions) -> Self {
        self.config.web = web;
        self.config.web_limits.restrict(&mut self.config.web);
        self
    }
    /// A denial remains in force when applying a provider profile.
    pub fn with_web_limits(mut self, limits: &mink_config::WebOptionOverrides) -> Self {
        let bound = &mut self.config.web_limits;
        if limits.client == Some(false) {
            bound.client = Some(false)
        }
        if limits.native_search == Some(false) {
            bound.native_search = Some(false)
        }
        if limits.native_read_url == Some(false) {
            bound.native_read_url = Some(false)
        }
        bound.restrict(&mut self.config.web);
        self
    }
    pub fn with_web_retrieval(mut self, service: mink_config::ResolvedRetrieval) -> Self {
        self.config.retrieval = Some(service);
        self
    }

    pub fn with_ptc(mut self, ptc: crate::ptc::PtcConfig) -> Self {
        self.config.ptc = ptc;
        self
    }

    pub fn with_ptc_mode(mut self, mode: crate::ptc::PtcMode) -> Self {
        self.config.ptc.mode = mode;
        self
    }

    pub fn with_ptc_backend(mut self, backend: crate::ptc::PtcBackendKind) -> Self {
        self.config.ptc.backend = backend;
        self
    }

    pub fn with_ptc_python_executable(mut self, executable: impl Into<String>) -> Self {
        self.config.ptc.python_executable = Some(executable.into());
        self
    }

    pub fn with_ptc_timeout_secs(mut self, secs: u64) -> Self {
        self.config.ptc.timeout_secs = secs;
        self
    }

    pub fn with_ptc_max_timeout_secs(mut self, secs: u64) -> Self {
        self.config.ptc.max_timeout_secs = secs;
        self
    }

    pub fn with_ptc_max_parallel_sub_calls(mut self, max: usize) -> Self {
        self.config.ptc.max_parallel_sub_calls = max;
        self
    }

    pub fn with_ptc_max_sub_calls_per_minute(mut self, max: usize) -> Self {
        self.config.ptc.max_sub_calls_per_minute = max;
        self
    }

    pub fn with_ptc_max_output_bytes(mut self, bytes: usize) -> Self {
        self.config.ptc.max_output_bytes = bytes;
        self
    }

    pub fn with_ptc_max_message_bytes(mut self, bytes: usize) -> Self {
        self.config.ptc.max_message_bytes = bytes;
        self
    }

    pub fn with_ptc_max_pending_calls(mut self, max: usize) -> Self {
        self.config.ptc.max_pending_calls = max;
        self
    }

    pub fn with_ptc_stop_grace_ms(mut self, ms: u64) -> Self {
        self.config.ptc.stop_grace_ms = ms;
        self
    }

    pub fn with_ptc_runtime(mut self, runtime: Arc<dyn crate::ptc::PtcRuntime>) -> Self {
        self.ptc_runtime = Some(runtime);
        self
    }

    pub fn ptc(&self) -> &crate::ptc::PtcConfig {
        &self.config.ptc
    }

    /// Restrict execution to exactly the provided tools.
    ///
    /// Passing an empty list disables all tools. `None` uses the catalog's
    /// default tool set; explicitly listing `PythonSandbox` opts into it.
    pub fn with_enabled_tools(mut self, tools: impl Into<Vec<String>>) -> Self {
        self.config.enabled_tools = Some(tools.into());
        self
    }

    pub fn with_tool_approval_mode(mut self, mode: ToolApprovalMode) -> Self {
        self.config.tool_approval_mode = mode;
        self
    }

    pub(crate) fn into_runtime_config(mut self) -> AgentRuntimeConfig {
        if !self.session_overridden {
            self.session = session_policy_from_config(&self.config);
        }
        if !self.first_prompt_overridden {
            self.first_prompt = first_prompt_from_config(&self.config);
        }
        AgentRuntimeConfig {
            config: self.config,
            home: self.home,
            cwd: self.cwd,
            session: self.session,
            session_layout: self.session_layout,
            first_prompt: self.first_prompt,
            event_sink: self.event_sink,
            session_event_sinks: self.session_event_sinks,
            sub_stream_tx: self.sub_stream_tx,
            read_only_fs: self.read_only_fs,
            resource_handlers: self.resource_handlers,
            skill_providers: self.skill_providers,
            runtime_skills: self.runtime_skills,
            skill_discovery_policy: self.skill_discovery_policy,
            llm_backend: self.llm_backend,
            resource_session_id: self.resource_session_id,
            custom_tools: self.custom_tools,
            turn_policies: self.turn_policies,
            checkpoint_providers: self.checkpoint_providers,
            prefix_source: self.prefix_source,
            post_init_hooks: self.post_init_hooks,
            tool_execution_gates: self.tool_execution_gates,
            tool_output_filters: self.tool_output_filters,
            model_request_hooks: self.model_request_hooks,
            fork_excluded_entries: self.fork_excluded_entries,
            on_closing: self.on_closing,
            teardowns: self.teardowns,
            ptc_runtime: self.ptc_runtime,
            shell_backend: self.shell_backend,
            python_backend: self.python_backend,
            tool_dispatcher: self.tool_dispatcher,
            local_workspace_discovery: self.local_workspace_discovery,
        }
    }
}

#[cfg(test)]
#[path = "options_tests.rs"]
mod tests;
#[cfg(feature = "config-file")]
impl AgentOptions {
    /// Pin ContinueLatest to the inspected session. The builder rechecks its
    /// selection under the exclusive lease before admitting any recovery.
    pub async fn saved_provider(&mut self) -> anyhow::Result<Option<String>> {
        if matches!(self.session, SessionPolicy::Ephemeral) {
            return Ok(None);
        }
        let (id, _, _, paths) = super::builder::resolve_session(
            &self.home,
            &self.cwd,
            self.session.clone(),
            self.session_layout,
        )
        .await?;
        let metadata = crate::session::metadata::read_metadata(&paths.metadata).await?;
        if matches!(self.session, SessionPolicy::ContinueLatest) {
            self.session = if metadata.is_some() {
                SessionPolicy::Resume(id)
            } else {
                SessionPolicy::New
            };
        }
        Ok(metadata.and_then(|m| m.provider_selection.map(|s| s.provider)))
    }

    /// Apply one resolved endpoint without importing tool or host settings.
    pub fn with_provider_profile(
        mut self,
        p: &mink_config::ResolvedProvider,
        explicit: bool,
    ) -> anyhow::Result<Self> {
        self = self.with_web_options(p.web).with_web_limits(&p.limits);
        if p.named {
            // A named provider's undeclared web capabilities form an endpoint
            // ceiling so later `with_web_options` calls cannot widen them.
            self = self.with_web_limits(&mink_config::WebOptionOverrides {
                client: (!p.web.client).then_some(false),
                native_search: (!p.web.native_search).then_some(false),
                native_read_url: (!p.web.native_read_url).then_some(false),
            });
        }
        if let Some(service) = &p.retrieval {
            self.config.retrieval = Some(service.clone());
        }
        self.config.exclude_tools = p.tools.exclude_tools.iter().cloned().collect();
        if !p.named {
            return Ok(self);
        }
        let provider = &p.config;
        let base_url = provider.base_url.clone().unwrap_or_default();
        mink_config::validate_endpoint(&base_url)?;
        let token_param = match &provider.openai_token_param {
            Some(v) => TokenParamKind::parse(v)
                .ok_or_else(|| anyhow::anyhow!("invalid provider token parameter"))?,
            None => TokenParamKind::MaxTokens,
        };
        self = self.with_provider_options(ProviderOptions {
            model: provider.model.clone().unwrap_or_default(),
            model_aliases: provider.model_aliases.clone().unwrap_or_default(),
            api_key: p.credential().unwrap_or_default().to_owned(),
            base_url,
            token_param,
            reasoning_effort: provider
                .openai_reasoning_effort
                .as_deref()
                .and_then(mink_config::normalize_openai_reasoning_effort),
            include_usage: provider.openai_include_usage.unwrap_or(true),
            tool_choice: provider.openai_tool_choice.clone(),
            extra_body: provider.openai_extra_body.clone().unwrap_or_default(),
            http_timeout_secs: provider
                .http_timeout_secs
                .unwrap_or_else(|| ProviderOptions::default().http_timeout_secs),
        });
        let has_external_ptc = self.has_external_ptc_executor();
        let cfg = &mut self.config;
        cfg.provider_name = Some(p.id.as_str().to_owned());
        cfg.explicit_provider = explicit;
        cfg.image_input = provider
            .image_input
            .as_deref()
            .map(crate::config_file::parse_image_input)
            .transpose()?;
        cfg.image_limits = crate::config_file::parse_image_limits(&provider.image)?;
        cfg.vision_models = provider
            .vision_models
            .clone()
            .unwrap_or_else(crate::config::vision_model_defaults);

        let c = &p.context;
        if let Some(raw) = &c.max_context {
            cfg.max_context_tokens = mink_config::parse_size_bytes(raw)?;
        }
        macro_rules! apply {($src:expr,$($field:ident=>$target:ident),*)=>{$(if let Some(v)=$src.$field{cfg.$target=v;})*}}
        apply!(c,context_compact_pct=>context_compact_pct,context_reserve_tokens=>context_reserve_tokens,
            context_compact_tail_tokens=>context_compact_tail_tokens,context_compact_max_output_tokens=>context_compact_max_output_tokens,
            context_compact_input_reduction=>context_compact_input_reduction,strategy=>context_strategy);
        apply!(p.generation,max_tokens=>max_tokens,llm_first_event_timeout=>llm_first_event_timeout_secs,
            llm_idle_timeout=>llm_idle_timeout_secs,llm_wait_heartbeat=>llm_wait_heartbeat_secs);
        crate::config::validate_runtime_config_with_options(cfg, has_external_ptc)?;
        Ok(self)
    }
}
