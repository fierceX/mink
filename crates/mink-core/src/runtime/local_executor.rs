//! Session-less, LLM-free local tool executor reusing `mink-core`'s built-in
//! tool implementations (`Read`, `Write`, hashline/replace `Edit`, `Glob`,
//! `Grep`, `Bash`, `Python`, `PythonSandbox`, `RunCode`).
//!
//! Designed for local execution nodes paired with a remote/cloud `AgentRuntime`
//! via [`ToolDispatcher`](crate::tools::extension::ToolDispatcher).

use crate::cancel::{CancellationToken, InterruptSignal};
use crate::capabilities::CapabilitySnapshot;
use crate::capabilities::model_capabilities::{
    ImageInputCapability, ImageLimitsOverrides, MODEL_CAPABILITIES_VERSION,
    OpenAiChatImageUrlLimits, SessionModelCapabilities,
};
use crate::config::{EditMode, ResolvedConfig, SandboxConfig};
use crate::context::{ToolConfig, ToolContext, resolve_tool_runtime};
use crate::protocol::ToolCallEvent;
use crate::ptc::{PtcConfig, PtcRuntime};
use crate::resources::ResourceRouter;
use crate::runtime::context_build::default_ptc_runtime;
use crate::runtime::ephemeral::ManagedTempDir;
use crate::runtime::options::ToolOptions;
use crate::session::artifacts::ArtifactManager;
use crate::session::image_cache::ImageCache;
use crate::session::persistence::PersistenceFault;
use crate::session::plan::PlanStore;
use crate::session::store::ConversationStore;
use crate::session::todo::TodoStore;
use crate::tools::bash::ShellBackend;
use crate::tools::extension::{ToolError, ToolImageOutput, ToolOutput};
use crate::tools::metadata::ToolFailureSource;
use crate::tools::python::PythonBackend;
use crate::tools::rim_hooks::{
    RuntimeLifecycle, ToolExecutionGate, ToolGateDecision, ToolGateRequest, ToolHookRegistry,
};
use crate::tools::runner::{
    DispatchTextInput, compose_dispatched_text, compress_repeated_lines, extract_edited_paths,
    is_control_plane_tool, strip_bash_ansi, tool_registry,
};
use crate::tools::snapshot::FileSnapshotStore;
use crate::tools::surface::AgentRole;
use crate::tools::vfs::VfsScope;
use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Configuration for [`LocalToolExecutor`].
pub struct LocalToolExecutorOptions {
    pub cwd: PathBuf,
    pub tool_options: ToolOptions,
    pub ptc: PtcConfig,
    pub sandbox: SandboxConfig,
    pub shell_backend: Option<Arc<dyn ShellBackend>>,
    pub python_backend: Option<Arc<dyn PythonBackend>>,
    pub ptc_runtime: Option<Arc<dyn PtcRuntime>>,
    /// Image capability used for local `Read` / `RunCode` image detection.
    /// Defaults to standard `OpenAiChatImageUrl` limits.
    pub image_input: ImageInputCapability,
    /// Optional overrides applied onto `image_input` when supported.
    pub image_limits: Option<ImageLimitsOverrides>,
    /// When `true`, enforce that all file/search/edit/`script_file` paths (and
    /// nested PTC file calls) resolve inside `cwd` after symlink and `..`
    /// resolution.
    ///
    /// Note: this checks tool-layer paths only and does not restrict arbitrary
    /// syscalls inside `Bash`, `Python`, or `RunCode` script bodies; pair with
    /// [`SandboxConfig`] for OS-level process isolation.
    pub strict_cwd_boundary: bool,
}

impl LocalToolExecutorOptions {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            tool_options: ToolOptions::default(),
            ptc: PtcConfig::default(),
            sandbox: SandboxConfig::default(),
            shell_backend: None,
            python_backend: None,
            ptc_runtime: None,
            image_input: ImageInputCapability::OpenAiChatImageUrl(
                OpenAiChatImageUrlLimits::default(),
            ),
            image_limits: None,
            strict_cwd_boundary: false,
        }
    }

    pub fn with_tool_options(mut self, options: ToolOptions) -> Self {
        self.tool_options = options;
        self
    }

    pub fn with_ptc(mut self, ptc: PtcConfig) -> Self {
        self.ptc = ptc;
        self
    }

    pub fn with_sandbox(mut self, sandbox: SandboxConfig) -> Self {
        self.sandbox = sandbox;
        self
    }

    pub fn with_shell_backend(mut self, backend: Arc<dyn ShellBackend>) -> Self {
        self.shell_backend = Some(backend);
        self
    }

    pub fn with_python_backend(mut self, backend: Arc<dyn PythonBackend>) -> Self {
        self.python_backend = Some(backend);
        self
    }

    pub fn with_ptc_runtime(mut self, runtime: Arc<dyn PtcRuntime>) -> Self {
        self.ptc_runtime = Some(runtime);
        self
    }

    pub fn with_image_input(mut self, capability: ImageInputCapability) -> Self {
        self.image_input = capability;
        self
    }

    pub fn with_image_limits(mut self, overrides: ImageLimitsOverrides) -> Self {
        self.image_limits = Some(overrides);
        self
    }

    pub fn with_strict_cwd_boundary(mut self, strict: bool) -> Self {
        self.strict_cwd_boundary = strict;
        self
    }
}

/// One tool invocation forwarded to [`LocalToolExecutor::execute`].
#[derive(Debug, Clone)]
pub struct LocalToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub input: Value,
    pub timeout_override: Option<Duration>,
    /// Cloud compaction epoch used to synchronize local `ReadMemo`.
    /// When `None`, local `ReadMemo` is bypassed to avoid returning stale hits
    /// after cloud-side compaction.
    pub memo_epoch: Option<u64>,
    /// Effective programmatic sub-tools allowed inside `RunCode` (mirrors
    /// [`ToolExecutionContext::allowed_ptc_tools`](crate::tools::extension::ToolExecutionContext::allowed_ptc_tools)).
    pub allowed_ptc_tools: Option<Vec<String>>,
}

impl LocalToolCall {
    pub fn new(call_id: impl Into<String>, tool_name: impl Into<String>, input: Value) -> Self {
        Self {
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            input,
            timeout_override: None,
            memo_epoch: None,
            allowed_ptc_tools: None,
        }
    }

    pub fn with_timeout_override(mut self, timeout: Duration) -> Self {
        self.timeout_override = Some(timeout);
        self
    }

    pub fn with_memo_epoch(mut self, memo_epoch: u64) -> Self {
        self.memo_epoch = Some(memo_epoch);
        self
    }

    pub fn with_allowed_ptc_tools(mut self, tools: Vec<String>) -> Self {
        self.allowed_ptc_tools = Some(tools);
        self
    }
}

struct CwdBoundaryGate {
    canonical_cwd: PathBuf,
    cwd: PathBuf,
    edit_mode: EditMode,
}

#[allow(clippy::double_must_use)]
#[async_trait]
impl ToolExecutionGate for CwdBoundaryGate {
    fn id(&self) -> &str {
        "local_executor_cwd_boundary"
    }

    async fn check(
        &self,
        req: &ToolGateRequest<'_>,
        _cancel: &CancellationToken,
    ) -> Result<ToolGateDecision> {
        match validate_tool_cwd_boundary(
            &self.canonical_cwd,
            &self.cwd,
            self.edit_mode,
            req.tool_name,
            req.input,
        ) {
            Ok(()) => Ok(ToolGateDecision::Allow),
            Err(error) => Ok(ToolGateDecision::Deny {
                code: "CWD_BOUNDARY".to_string(),
                reason: error.to_string(),
            }),
        }
    }
}

struct AllowedPtcToolsGate {
    allowed: HashSet<String>,
}

#[allow(clippy::double_must_use)]
#[async_trait]
impl ToolExecutionGate for AllowedPtcToolsGate {
    fn id(&self) -> &str {
        "local_executor_allowed_ptc_tools"
    }

    async fn check(
        &self,
        req: &ToolGateRequest<'_>,
        _cancel: &CancellationToken,
    ) -> Result<ToolGateDecision> {
        if !req.is_ptc_nested || self.allowed.contains(req.tool_name) {
            Ok(ToolGateDecision::Allow)
        } else {
            Ok(ToolGateDecision::Deny {
                code: "PTC_TOOL_NOT_ALLOWED".to_string(),
                reason: format!("tool '{}' is not allowed inside RunCode", req.tool_name),
            })
        }
    }
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Session-less, LLM-free local executor for `mink-core`'s built-in tools.
///
/// Maintains cross-call [`FileSnapshotStore`] (for hashline `Edit`) and
/// optional [`ReadMemo`] state without creating session metadata or logs.
pub struct LocalToolExecutor {
    base_ctx: ToolContext,
    strict_cwd_boundary: bool,
    canonical_cwd: PathBuf,
    _temp_dir: ManagedTempDir,
}

impl LocalToolExecutor {
    pub fn new(options: LocalToolExecutorOptions) -> Result<Self> {
        let config = ResolvedConfig {
            tool_timeout_secs: options.tool_options.timeout_secs,
            tool_timeout_max_secs: options.tool_options.timeout_max_secs,
            sub_agent_timeout_secs: options.tool_options.sub_agent_timeout_secs,
            sub_agent_max_depth: options.tool_options.sub_agent_max_depth,
            tool_result_max_bytes: options.tool_options.result_max_bytes,
            file_write_max_bytes: options.tool_options.file_write_max_bytes,
            edit_mode: options.tool_options.edit_mode,
            edit_fuzzy_match: options.tool_options.edit_fuzzy_match,
            edit_fuzzy_threshold: options.tool_options.edit_fuzzy_threshold,
            edit_enforce_seen_lines: options.tool_options.edit_enforce_seen_lines,
            max_search_files: options.tool_options.max_search_files,
            max_search_results: options.tool_options.max_search_results,
            enabled_tools: options.tool_options.enabled_tools,
            tool_approval_mode: options.tool_options.approval_mode,
            tool_approval: options.tool_options.approval,
            ptc: options.ptc,
            sandbox: options.sandbox,
            ..ResolvedConfig::default()
        };

        crate::config::validate_runtime_config_with_options(
            &config,
            options.ptc_runtime.is_some(),
        )?;
        let tool_config = ToolConfig::from_config(&config);
        crate::tools::catalog::validate_tool_config_with_custom(&tool_config, &[])?;
        let (_resolution, tool_surface, tool_capabilities) =
            resolve_tool_runtime(&tool_config, AgentRole::Primary, false, 0, &[])?;

        let mut image_input = options.image_input;
        if let ImageInputCapability::OpenAiChatImageUrl(limits) = &mut image_input {
            if let Some(overrides) = &options.image_limits {
                overrides.apply_to(limits);
            }
            limits.normalize()?;
        }
        let capability_fingerprint = image_input.fingerprint();
        let model_capabilities = Arc::new(SessionModelCapabilities {
            version: MODEL_CAPABILITIES_VERSION,
            initial_model: "local-tool-executor".to_string(),
            image_input,
            capability_fingerprint,
            max_context_tokens: None,
            environment_fingerprint: None,
        });

        let canonical_cwd = canonicalize_workspace_root(&options.cwd)?;
        let temp_dir = ManagedTempDir::new("mink-local-executor")?;
        let temp_root = temp_dir.path().to_path_buf();

        let gates: Vec<Arc<dyn ToolExecutionGate>> = if options.strict_cwd_boundary {
            vec![Arc::new(CwdBoundaryGate {
                canonical_cwd: canonical_cwd.clone(),
                cwd: options.cwd.clone(),
                edit_mode: tool_config.edit_mode,
            })]
        } else {
            Vec::new()
        };
        let tool_hooks = Arc::new(ToolHookRegistry::new(gates, Vec::new(), Vec::new()));

        let ptc_runtime = options.ptc_runtime.or_else(|| default_ptc_runtime(&config));

        let base_ctx = ToolContext {
            session_id: "local-executor".to_string(),
            scope_path: Arc::from("primary"),
            is_sub_agent: false,
            retrieval: None,
            human_web_command: false,
            policy_error: None,
            tool_mask: None,
            effect_journal: None,
            tool_observer: None,
            tool_hooks,
            lifecycle: Arc::new(RuntimeLifecycle::new()),
            policy_critical_event_sink: None,
            _session_lease: None,
            shell_backend: options.shell_backend,
            python_backend: options.python_backend,
            tool_dispatcher: None,
            cwd: options.cwd,
            home: temp_root.clone(),
            store: Arc::new(ConversationStore::new(temp_root.join("conversation.jsonl"))),
            artifacts: Arc::new(ArtifactManager::new(temp_root.join("artifacts"))),
            read_memo: Arc::new(Mutex::new(crate::tools::read_memo::ReadMemo::new())),
            memo_epoch: Arc::new(AtomicU64::new(0)),
            memo_mutation: Arc::new(AtomicU64::new(0)),
            snapshots: Arc::new(Mutex::new(FileSnapshotStore::default())),
            plan_store: Arc::new(PlanStore::new(
                temp_root.join("plan.md"),
                temp_root.join("plan.draft"),
            )),
            todo_store: Arc::new(TodoStore::load(temp_root.join("todos.json"))?),
            persistence_fault: PersistenceFault::default(),
            tool_config,
            interrupt: InterruptSignal::new(),
            cancel: CancellationToken::new(),
            read_only_fs: None,
            vfs_scope: VfsScope {
                resource_session_id: "local-executor".to_string(),
                agent_session_id: "local-executor".to_string(),
            },
            resource_router: Arc::new(ResourceRouter::default()),
            capability_snapshot: Arc::new(CapabilitySnapshot::default()),
            tool_surface,
            tool_capabilities,
            custom_tools: Arc::new(Vec::new()),
            model_capabilities,
            image_cache: Arc::new(ImageCache::new(&temp_root)),
            this_turn_image_ids: Arc::new(Mutex::new(HashSet::new())),
            bypass_read_memo: true,
            ptc_runtime,
            ptc_event_sink: None,
        };

        Ok(Self {
            base_ctx,
            strict_cwd_boundary: options.strict_cwd_boundary,
            canonical_cwd,
            _temp_dir: temp_dir,
        })
    }

    /// Clear local [`FileSnapshotStore`] and [`ReadMemo`] state (e.g. on
    /// workspace reset or session switch).
    pub fn reset_state(&self) {
        self.base_ctx.bump_mutation();
        *self
            .base_ctx
            .snapshots
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = FileSnapshotStore::default();
        *self
            .base_ctx
            .read_memo
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = crate::tools::read_memo::ReadMemo::new();
    }

    pub async fn execute(
        &self,
        call: LocalToolCall,
        cancel: CancellationToken,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if is_control_plane_tool(&call.tool_name) {
            return Err(ToolError::new(format!(
                "control-plane tool '{}' cannot be executed by LocalToolExecutor",
                call.tool_name
            )));
        }
        if self.strict_cwd_boundary {
            validate_tool_cwd_boundary(
                &self.canonical_cwd,
                &self.base_ctx.cwd,
                self.base_ctx.tool_config.edit_mode,
                &call.tool_name,
                &call.input,
            )
            .map_err(|error| ToolError::new(error.to_string()))?;
        }

        let call_cancel = cancel.linked_child_token();
        let call_interrupt = InterruptSignal::new();
        if call_cancel.is_cancelled() {
            call_interrupt.trigger();
        }
        let bridge_handle = {
            let watcher_cancel = call_cancel.clone();
            let watcher_interrupt = call_interrupt.clone();
            tokio::spawn(async move {
                watcher_cancel.cancelled().await;
                watcher_interrupt.trigger();
            })
        };
        let _abort_bridge = AbortOnDrop(Some(bridge_handle));

        let mut call_ctx = self.base_ctx.clone();
        call_ctx.cancel = call_cancel.clone();
        call_ctx.interrupt = call_interrupt;
        match call.memo_epoch {
            Some(epoch) => {
                call_ctx.memo_epoch.store(epoch, Ordering::SeqCst);
                call_ctx.bypass_read_memo = false;
            }
            None => {
                call_ctx.bypass_read_memo = true;
            }
        }
        if let Some(timeout) = call.timeout_override {
            let secs = timeout.as_secs().max(5).min(i32::MAX as u64) as i32;
            call_ctx.tool_config.tool_timeout_secs =
                call_ctx.tool_config.tool_timeout_secs.min(secs).max(5);
            call_ctx.tool_config.ptc.timeout_secs = call_ctx
                .tool_config
                .ptc
                .timeout_secs
                .min(timeout.as_secs().max(5));
        }

        let timeout_override = call.timeout_override;
        let run_future = self.execute_inner(call, call_ctx);
        if let Some(timeout) = timeout_override {
            match tokio::time::timeout(timeout, run_future).await {
                Ok(result) => result,
                Err(_) => {
                    call_cancel.cancel();
                    Err(ToolError::new(format!(
                        "local tool execution timed out after {}s",
                        timeout.as_secs()
                    )))
                }
            }
        } else {
            run_future.await
        }
    }

    async fn execute_inner(
        &self,
        call: LocalToolCall,
        mut call_ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        let fields = extract_call_fields(&call.input);
        let event = ToolCallEvent {
            name: call.tool_name.clone(),
            id: call.call_id.clone(),
            input_json: call.input,
            fields,
            parse_error: None,
            raw_arguments_digest: None,
        };

        if event.name == "RunCode" {
            let allowed_set: Option<HashSet<String>> = call
                .allowed_ptc_tools
                .map(|list| list.into_iter().collect());
            if let Some(allowed) = &allowed_set {
                let mut gates = call_ctx.tool_hooks.snapshot_gates_for(&call_ctx.scope_path);
                gates.push(Arc::new(AllowedPtcToolsGate {
                    allowed: allowed.clone(),
                }));
                call_ctx.tool_hooks =
                    Arc::new(ToolHookRegistry::new(gates, Vec::new(), Vec::new()));
            }
            // Prevent local artifact:// spills that a remote cloud runtime cannot
            // dereference; outer cloud ToolRunner applies its own truncation &
            // artifact spill budget.
            call_ctx.tool_config.tool_result_max_bytes = call_ctx
                .tool_config
                .ptc
                .max_output_bytes
                .max(call_ctx.tool_config.tool_result_max_bytes)
                .saturating_add(4096);
            let budget = match crate::tools::file::image_limits(&call_ctx) {
                Some(limits) => crate::ptc::tool::PtcImageBudgetWindow {
                    remaining_slots: limits.max_images_per_request,
                    remaining_bytes: limits.max_image_bytes_per_request,
                    max_images: limits.max_images_per_request,
                    max_bytes: limits.max_image_bytes_per_request,
                    used_images: 0,
                    used_bytes: 0,
                },
                None => crate::ptc::tool::PtcImageBudgetWindow {
                    remaining_slots: 0,
                    remaining_bytes: 0,
                    max_images: 0,
                    max_bytes: 0,
                    used_images: 0,
                    used_bytes: 0,
                },
            };
            let ctx_arc = Arc::new(call_ctx);
            let (exec, _, _) = crate::ptc::tool::execute_run_code_with_allowed_tools(
                &ctx_arc,
                event,
                budget,
                allowed_set.as_ref(),
            )
            .await;
            if exec.failure_source == Some(ToolFailureSource::ModelFormat) {
                return Err(ToolError::argument(exec.content));
            }
            let max_bytes = crate::tools::file::image_limits(&ctx_arc)
                .map_or(u64::MAX, |limits| limits.max_image_bytes);
            let mut images = Vec::new();
            for attachment in exec
                .image_attachment
                .into_iter()
                .chain(exec.extra_image_attachments)
            {
                let cache = ctx_arc.image_cache.clone();
                let image_id = attachment.image_id.clone();
                let bytes =
                    tokio::task::spawn_blocking(move || cache.read_bounded(&image_id, max_bytes))
                        .await
                        .map_err(|error| {
                            ToolError::new(format!("image read task failed: {error}"))
                        })?
                        .map_err(|error| {
                            ToolError::new(format!("failed to read captured image: {error:#}"))
                        })?
                        .ok_or_else(|| {
                            ToolError::new(format!(
                                "captured image {} missing from local executor cache",
                                attachment.image_id
                            ))
                        })?;
                let mut img = ToolImageOutput::new(bytes);
                if !attachment.name.is_empty() {
                    img = img.with_name(attachment.name);
                }
                images.push(img);
            }
            let mut out = ToolOutput::text(exec.content)
                .with_success(exec.status.is_success())
                .with_exit_code(exec.exit_code)
                .with_images(images)
                .with_edited_paths(exec.edited_paths);
            if !out.success {
                out = out.with_no_mutation(true);
            }
            return Ok(out);
        }

        if event.name == "Read" {
            // Decode with the authoritative `ReadArgs` schema so image probe
            // and `ReadTool::execute` share the exact same accepted-field contract.
            if let Ok(args) = crate::tools::file::decode_read_args(&event.input_json) {
                let ctx_img = call_ctx.clone();
                let raw_path = args.path;
                let image_probe = tokio::task::spawn_blocking(move || {
                    let selection =
                        match crate::resources::selector::split_read_path_selection(&raw_path) {
                            Ok(selection) => selection,
                            Err(_) => return Ok(None),
                        };
                    let kind =
                        crate::tools::file::classify_image_read(&ctx_img, &raw_path, &selection)?;
                    if matches!(kind, crate::tools::file::ImageReadKind::NotImage) {
                        return Ok(None);
                    }
                    let prepared = crate::tools::file::prepare_image_read(&ctx_img, kind)?;
                    Ok::<_, anyhow::Error>(Some(prepared))
                })
                .await
                .map_err(|error| ToolError::new(format!("image read task failed: {error}")))?;
                match image_probe {
                    Ok(Some(prepared)) => {
                        let image = ToolImageOutput::new(prepared.bytes)
                            .with_name(prepared.name)
                            .with_display_path(prepared.display_path);
                        return Ok(ToolOutput::text(String::new()).with_image(image));
                    }
                    Ok(None) => {}
                    Err(error) => return Err(ToolError::new(format!("{error:#}"))),
                }
            }
        }

        let tool_name = event.name.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let tool = tool_registry()
                .iter()
                .find(|t| t.metadata().name == tool_name)
                .ok_or_else(|| ToolError::new(format!("unknown tool: {tool_name}")))?;
            let started = Instant::now();
            match tool.execute(&event.input_json, &call_ctx) {
                Ok(outcome) => {
                    let wall_ms = Some(started.elapsed().as_millis());
                    let is_bash = outcome.is_bash;
                    let success = outcome.success;
                    let exit_code = outcome.exit_code;
                    let no_mutation = outcome.no_mutation;
                    let termination = outcome.termination;
                    let structured_value = outcome.structured_value;
                    let conversation_content = outcome.conversation_content;
                    let composed = compose_dispatched_text(
                        &call_ctx,
                        &event,
                        DispatchTextInput {
                            output: outcome.content,
                            is_bash,
                            exit_code,
                            wall_ms,
                            no_mutation,
                            memo_candidate: outcome.memo_candidate,
                            diagnostics: outcome.diagnostics,
                            success,
                            file_summary_metrics: outcome.file_summary_metrics,
                        },
                    );
                    let mut final_content = composed.composed;
                    if is_bash {
                        final_content = compress_repeated_lines(&strip_bash_ansi(&final_content));
                    }
                    if let Some(candidate) = composed.memo_candidate
                        && final_content.len() <= call_ctx.tool_config.tool_result_max_bytes
                    {
                        call_ctx.memo_record(
                            &candidate.path,
                            candidate.raw,
                            candidate.start_line,
                            candidate.end_line,
                            candidate.content_hash,
                        );
                    }
                    let mut out = ToolOutput::text(final_content)
                        .with_success(success)
                        .with_exit_code(exit_code)
                        .with_no_mutation(no_mutation)
                        .with_termination(termination);
                    if !conversation_content.is_empty() {
                        out = out.with_conversation_content(conversation_content);
                    }
                    if let Some(value) = structured_value {
                        out = out.with_structured_value(value);
                    }
                    if success && !no_mutation {
                        out =
                            out.with_edited_paths(extract_edited_paths(&event.name, &event.fields));
                    }
                    Ok(out)
                }
                Err(error) => {
                    let is_arg = crate::tools::args::is_argument_error(&error)
                        || error
                            .downcast_ref::<ToolError>()
                            .is_some_and(ToolError::is_argument);
                    if is_arg {
                        Err(ToolError::argument(error.to_string()))
                    } else {
                        Err(ToolError::new(error.to_string()))
                    }
                }
            }
        })
        .await
        .map_err(|error| ToolError::new(format!("local tool task failed: {error}")))??;

        Ok(outcome)
    }
}

fn extract_call_fields(input: &Value) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    if let Some(obj) = input.as_object() {
        for (key, value) in obj {
            let rendered = match value {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            fields.insert(key.clone(), rendered);
        }
    }
    fields
}

fn canonicalize_workspace_root(cwd: &Path) -> Result<PathBuf> {
    if let Ok(canon) = std::fs::canonicalize(cwd) {
        return Ok(canon);
    }
    let absolute = if cwd.is_absolute() {
        cwd.to_path_buf()
    } else {
        std::env::current_dir()?.join(cwd)
    };
    Ok(crate::tools::snapshot::canonical_snapshot_path(&absolute))
}

fn resolve_boundary_path(canonical_cwd: &Path, raw: &str, depth: usize) -> Result<PathBuf> {
    const MAX_SYMLINK_DEPTH: usize = 40;
    if depth > MAX_SYMLINK_DEPTH {
        bail!("Error: too many levels of symbolic links while resolving '{raw}'");
    }
    let path = Path::new(raw);
    let mut current = if path.is_absolute() {
        PathBuf::new()
    } else {
        canonical_cwd.to_path_buf()
    };

    for component in path.components() {
        match component {
            Component::Prefix(prefix) => current.push(prefix.as_os_str()),
            Component::RootDir => current.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&current) {
                    current = canon;
                }
                current.pop();
            }
            Component::Normal(part) => {
                current.push(part);
                if let Ok(meta) = std::fs::symlink_metadata(&current) {
                    if meta.file_type().is_symlink() {
                        let target = std::fs::read_link(&current).map_err(|error| {
                            anyhow!("Error: cannot resolve symlink '{}': {error}", raw)
                        })?;
                        let base_dir = current.parent().unwrap_or(canonical_cwd);
                        let target_str = target.to_string_lossy();
                        let combined = if target.is_absolute() {
                            target_str.into_owned()
                        } else {
                            base_dir.join(target).to_string_lossy().into_owned()
                        };
                        current = resolve_boundary_path(canonical_cwd, &combined, depth + 1)?;
                    } else if let Ok(canon) = std::fs::canonicalize(&current) {
                        current = canon;
                    }
                }
            }
        }
    }
    if let Ok(canon) = std::fs::canonicalize(&current) {
        current = canon;
    }
    Ok(current)
}

fn ensure_within_cwd(canonical_cwd: &Path, cwd: &Path, raw: &str) -> Result<PathBuf> {
    if raw.is_empty() {
        return Ok(canonical_cwd.to_path_buf());
    }
    let resolved = resolve_boundary_path(canonical_cwd, raw, 0)?;
    if !resolved.starts_with(canonical_cwd) {
        bail!(
            "Error: path '{}' escapes workspace boundary '{}'",
            raw,
            cwd.display()
        );
    }
    Ok(resolved)
}

fn validate_tool_cwd_boundary(
    canonical_cwd: &Path,
    cwd: &Path,
    edit_mode: EditMode,
    tool_name: &str,
    input: &Value,
) -> Result<()> {
    match tool_name {
        "Read" => {
            if let Some(raw) = input.get("path").and_then(Value::as_str) {
                let path = crate::resources::selector::split_read_path_selection(raw)
                    .map(|sel| sel.path)
                    .unwrap_or_else(|_| raw.to_string());
                ensure_within_cwd(canonical_cwd, cwd, &path)?;
            }
        }
        "Write" => {
            if let Some(raw) = input.get("path").and_then(Value::as_str) {
                ensure_within_cwd(canonical_cwd, cwd, raw)?;
            }
        }
        "Edit" => match edit_mode {
            EditMode::Hashline => {
                if let Some(raw_input) = input.get("input").and_then(Value::as_str)
                    && let Ok(patch) = crate::tools::hashline::parse(raw_input)
                {
                    for section in &patch.sections {
                        ensure_within_cwd(canonical_cwd, cwd, &section.path)?;
                        for op in &section.operations {
                            if let crate::tools::hashline::Operation::Move { destination } = op {
                                ensure_within_cwd(canonical_cwd, cwd, destination)?;
                            }
                        }
                    }
                }
            }
            EditMode::Replace => {
                if let Some(raw) = input.get("path").and_then(Value::as_str) {
                    ensure_within_cwd(canonical_cwd, cwd, raw)?;
                }
            }
        },
        "Glob" => {
            let base_raw = input.get("path").and_then(Value::as_str).unwrap_or(".");
            let base_resolved = ensure_within_cwd(canonical_cwd, cwd, base_raw)?;
            if let Some(pattern) = input.get("pattern").and_then(Value::as_str) {
                if Path::new(pattern).is_absolute() {
                    ensure_within_cwd(canonical_cwd, cwd, pattern)?;
                } else {
                    // Mirror `tools/search.rs` `../` lifting and reject any
                    // traversal component in the pattern that escapes cwd.
                    let mut lifted_base = base_resolved;
                    let mut rest = pattern;
                    while let Some(next) = rest.strip_prefix("../") {
                        lifted_base = lifted_base
                            .parent()
                            .ok_or_else(|| {
                                anyhow!(
                                    "Error: glob pattern '{}' escapes workspace boundary '{}'",
                                    pattern,
                                    cwd.display()
                                )
                            })?
                            .to_path_buf();
                        if !lifted_base.starts_with(canonical_cwd) {
                            bail!(
                                "Error: glob pattern '{}' escapes workspace boundary '{}'",
                                pattern,
                                cwd.display()
                            );
                        }
                        rest = next;
                    }
                    if rest == ".."
                        || Path::new(rest)
                            .components()
                            .any(|c| matches!(c, Component::ParentDir))
                    {
                        let joined = lifted_base.join(rest);
                        ensure_within_cwd(canonical_cwd, cwd, &joined.to_string_lossy())?;
                    }
                }
            }
        }
        "Grep" => {
            let raw = input.get("path").and_then(Value::as_str).unwrap_or(".");
            let path = crate::resources::selector::split_read_path_selection(raw)
                .map(|sel| sel.path)
                .unwrap_or_else(|_| raw.to_string());
            ensure_within_cwd(canonical_cwd, cwd, &path)?;
        }
        "Python" | "PythonSandbox" => {
            if let Some(script_file) = input.get("script_file").and_then(Value::as_str) {
                ensure_within_cwd(canonical_cwd, cwd, script_file)?;
            }
        }
        _ => {}
    }
    Ok(())
}
