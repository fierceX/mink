use crate::cancel::{CancellationToken, InterruptSignal};
use crate::capabilities::CapabilitySnapshot;
use crate::config::{
    EditMode, OutputFormat, ResolvedConfig as Config, ToolApprovalMode, ToolApprovalPolicy,
};
use crate::llm::client::LlmBackend;
use crate::resources::ResourceRouter;
use crate::session::artifacts::ArtifactManager;
use crate::session::compaction::CompactionEngine;
use crate::session::event_log::EventLogWriter;
use crate::session::paths::SessionLayout;
use crate::session::plan::PlanStore;
use crate::session::prefix::ImmutablePrefix;
use crate::session::stats::StatsTracker;
use crate::session::store::ConversationStore;
use crate::session::todo::TodoStore;
use crate::session::usage::{UsageJournal, UsageKind, UsageScope};
use crate::tools::semantic_capabilities::ResolvedToolCapabilities;
use crate::tools::snapshot::FileSnapshotStore;
use crate::tools::surface::{AgentRole, ModelToolSurface, ToolResolutionContext};
use crate::tools::vfs::{ReadOnlyFileSystem, VfsScope};
use crate::ui::{Display, SubAgentStreamSink};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::SandboxPythonConfig;

pub(crate) type PtcEventSink = Arc<dyn Fn(crate::events::EventLog) + Send + Sync>;
pub(crate) type PolicyCriticalEventSink = Arc<
    dyn Fn(
            crate::events::EventLog,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<()>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct ToolConfig {
    pub web_client: bool,
    pub retrieval_unavailable: bool,
    pub exclude_tools: std::collections::BTreeSet<String>,
    pub tool_timeout_secs: i32,
    /// 单次 Bash/Python/自定义工具调用的超时上限（默认 7200 秒）。
    pub tool_timeout_max_secs: i32,
    pub sub_agent_timeout_secs: i32,
    /// Maximum delegation depth (0 disables delegation).
    pub sub_agent_max_depth: u32,
    pub tool_result_max_bytes: usize,
    pub file_write_max_bytes: usize,
    pub edit_mode: EditMode,
    pub edit_fuzzy_match: bool,
    pub edit_fuzzy_threshold: f64,
    pub edit_enforce_seen_lines: bool,
    pub max_search_files: usize,
    pub max_search_results: usize,
    /// 工具选择：`None` 使用默认工具集；`Some(vec![])` 不启用任何工具。
    pub enabled_tools: Option<Vec<String>>,
    pub tool_approval_mode: ToolApprovalMode,
    pub tool_approval: BTreeMap<String, ToolApprovalPolicy>,
    /// CPython WASI 沙箱工具配置
    pub sandbox_python: SandboxPythonConfig,
    /// 进程沙箱策略（用于嵌套 PTC 子进程约束）
    pub sandbox: crate::config::SandboxConfig,
    /// PTC 配置
    pub ptc: crate::ptc::PtcConfig,
    /// 上下文视图/压缩策略
    pub context_strategy: crate::config::ContextStrategy,
}

impl ToolConfig {
    pub fn from_config(cfg: &crate::config::ResolvedConfig) -> Self {
        Self {
            web_client: cfg.web.client && cfg.retrieval.is_some(),
            retrieval_unavailable: cfg.web.client && cfg.retrieval.is_none(),
            exclude_tools: cfg.exclude_tools.clone(),
            tool_timeout_secs: cfg.tool_timeout_secs,
            tool_timeout_max_secs: cfg.tool_timeout_max_secs,
            sub_agent_timeout_secs: cfg.sub_agent_timeout_secs,
            sub_agent_max_depth: cfg.sub_agent_max_depth,
            tool_result_max_bytes: cfg.tool_result_max_bytes,
            file_write_max_bytes: cfg.file_write_max_bytes,
            edit_mode: cfg.edit_mode,
            edit_fuzzy_match: cfg.edit_fuzzy_match,
            edit_fuzzy_threshold: cfg.edit_fuzzy_threshold,
            edit_enforce_seen_lines: cfg.edit_enforce_seen_lines,
            max_search_files: cfg.max_search_files,
            max_search_results: cfg.max_search_results,
            enabled_tools: cfg.enabled_tools.clone(),
            tool_approval_mode: cfg.tool_approval_mode,
            tool_approval: cfg.tool_approval.clone(),
            sandbox_python: cfg.sandbox_python.clone(),
            sandbox: cfg.sandbox.clone(),
            ptc: cfg.ptc.clone(),
            context_strategy: cfg.context_strategy,
        }
    }
}

pub(crate) fn resolve_tool_runtime(
    config: &ToolConfig,
    role: AgentRole,
    read_only_fs_present: bool,
    sub_agent_depth: u32,
    custom_tools: &[crate::tools::extension::RegisteredCustomTool],
) -> anyhow::Result<(
    ToolResolutionContext,
    Arc<ModelToolSurface>,
    Arc<ResolvedToolCapabilities>,
)> {
    let delegation_allowed = sub_agent_depth < config.sub_agent_max_depth;
    let resolution = ToolResolutionContext::from_runtime_with_delegation(
        role,
        config,
        read_only_fs_present,
        delegation_allowed,
    );
    let surface = Arc::new(
        crate::tools::surface::ModelToolSurface::resolve_with_custom(
            crate::tools::catalog::ToolCatalog::builtin()?,
            config,
            &resolution,
            custom_tools,
        )?,
    );
    let capabilities = Arc::new(
        crate::tools::semantic_capabilities::ToolCapabilityRegistry::builtin()
            .resolve_with_custom(&surface, &resolution, custom_tools)?,
    );
    Ok((resolution, surface, capabilities))
}

/// ToolContext — 工具层只需要这些字段，不依赖 LLM、cancel、compaction 等。
/// 从 `AgentSharedContext` 通过 `From` trait 创建。
#[derive(Clone)]
pub struct ToolContext {
    pub(crate) session_id: String,
    pub(crate) scope_path: Arc<str>,
    pub(crate) is_sub_agent: bool,
    pub(crate) retrieval: Option<mink_config::ResolvedRetrieval>,
    pub(crate) human_web_command: bool,
    pub(crate) policy_error: Option<String>,
    pub(crate) tool_mask: Option<crate::tools::policy_hook::ToolExecutionMask>,
    pub(crate) effect_journal: Option<Arc<dyn crate::tools::policy_hook::ToolEffectJournal>>,
    pub(crate) tool_observer: Option<Arc<dyn crate::tools::policy_hook::ToolCallObserver>>,
    pub(crate) tool_hooks: Arc<crate::tools::rim_hooks::ToolHookRegistry>,
    pub(crate) lifecycle: Arc<crate::tools::rim_hooks::RuntimeLifecycle>,
    pub(crate) policy_critical_event_sink: Option<PolicyCriticalEventSink>,
    pub(crate) _session_lease: Option<Arc<crate::session::lease::SessionLease>>,
    /// `Bash` 工具的执行后端（宿主注入；`None` 走本机 `bash -lc`）。
    pub(crate) shell_backend: Option<Arc<dyn crate::tools::bash::ShellBackend>>,
    /// `Python` 工具的执行后端（宿主注入；`None` 走本机 `python3`）。
    pub(crate) python_backend: Option<Arc<dyn crate::tools::python::PythonBackend>>,
    /// 宿主级异步内置工具分发器（宿主注入；`None` 走内置注册表）。
    pub(crate) tool_dispatcher: Option<Arc<dyn crate::tools::extension::ToolDispatcher>>,
    pub cwd: PathBuf,
    pub home: PathBuf,
    pub store: Arc<ConversationStore>,
    pub artifacts: Arc<ArtifactManager>,
    pub read_memo: Arc<Mutex<crate::tools::read_memo::ReadMemo>>,
    pub memo_epoch: Arc<AtomicU64>,
    pub memo_mutation: Arc<AtomicU64>,
    pub snapshots: Arc<Mutex<FileSnapshotStore>>,
    pub plan_store: Arc<PlanStore>,
    pub todo_store: Arc<TodoStore>,
    /// Session publish-fault latch (shared with `AgentSharedContext`): the
    /// tool runner refuses to dispatch any tool while latched.
    pub(crate) persistence_fault: crate::session::persistence::PersistenceFault,
    pub tool_config: ToolConfig,
    pub interrupt: InterruptSignal,
    pub cancel: CancellationToken,
    pub read_only_fs: Option<Arc<dyn ReadOnlyFileSystem>>,
    pub vfs_scope: VfsScope,
    pub resource_router: Arc<ResourceRouter>,
    pub capability_snapshot: Arc<CapabilitySnapshot>,
    pub tool_surface: Arc<ModelToolSurface>,
    pub tool_capabilities: Arc<ResolvedToolCapabilities>,
    pub(crate) custom_tools: Arc<Vec<crate::tools::extension::RegisteredCustomTool>>,
    pub(crate) model_capabilities:
        Arc<crate::capabilities::model_capabilities::SessionModelCapabilities>,
    pub(crate) image_cache: Arc<crate::session::image_cache::ImageCache>,
    /// Image ids captured during the current user input (v7 §9.5). Reset per
    /// input; fresh-attachment materialization failures fail the request.
    pub(crate) this_turn_image_ids: Arc<Mutex<std::collections::HashSet<String>>>,
    pub(crate) bypass_read_memo: bool,
    pub(crate) ptc_runtime: Option<Arc<dyn crate::ptc::PtcRuntime>>,
    pub(crate) ptc_event_sink: Option<PtcEventSink>,
}

/// The session state and options that the file editing implementations need.
/// Keeping this view separate prevents edit strategies from depending on the
/// rest of the tool/session context.
pub(crate) struct FileEditContext<'a> {
    pub(crate) cwd: &'a Path,
    pub(crate) snapshots: &'a Mutex<FileSnapshotStore>,
    pub(crate) file_write_max_bytes: usize,
    pub(crate) edit_fuzzy_match: bool,
    pub(crate) edit_fuzzy_threshold: f64,
    pub(crate) edit_enforce_seen_lines: bool,
    pub(crate) tool_result_max_bytes: usize,
    memo_mutation: &'a AtomicU64,
}

impl FileEditContext<'_> {
    pub(crate) fn bump_mutation(&self) {
        self.memo_mutation.fetch_add(1, Ordering::SeqCst);
    }
}

impl From<&AgentSharedContext> for ToolContext {
    fn from(ctx: &AgentSharedContext) -> Self {
        let mut policy_error = None;
        let (tool_mask, effect_journal, tool_observer) =
            crate::tools::policy_hook::compose_turn_policies(
                &ctx.tools.turn_policies,
                ctx.tools.default_tool_mask.clone(),
                ctx.tools.default_effect_journal.clone(),
                ctx.tools.default_tool_observer.clone(),
            )
            .unwrap_or_else(|error| {
                policy_error = Some(error.to_string());
                (
                    Some(
                        crate::tools::policy_hook::ToolExecutionMask::allow_only(
                            Vec::<String>::new(),
                        )
                        .with_disable_native_web(true),
                    ),
                    None,
                    None,
                )
            });
        Self {
            policy_error,
            session_id: ctx.config.session_id.clone(),
            scope_path: ctx.scope_path.clone(),
            is_sub_agent: ctx.delegation.is_sub_agent,
            retrieval: ctx.config.retrieval.clone(),
            human_web_command: false,
            tool_mask,
            effect_journal,
            tool_observer,
            tool_hooks: ctx.tools.tool_hooks.clone(),
            lifecycle: ctx.lifecycle.clone(),
            policy_critical_event_sink: None,
            _session_lease: ctx.stores.writes.settlement().ok().flatten(),
            cwd: ctx.paths.cwd.clone(),
            home: ctx.paths.home.clone(),
            store: ctx.stores.store.clone(),
            artifacts: ctx.stores.artifacts.clone(),
            read_memo: ctx.tools.read_memo.clone(),
            memo_epoch: ctx.tools.memo_epoch.clone(),
            memo_mutation: ctx.tools.memo_mutation.clone(),
            snapshots: ctx.tools.snapshots.clone(),
            plan_store: ctx.stores.plan_store.clone(),
            todo_store: ctx.stores.todo_store.clone(),
            persistence_fault: ctx.stores.persistence_fault.clone(),
            tool_config: ctx.tools.tool_config.clone(),
            interrupt: ctx.interrupt.clone(),
            cancel: ctx.cancel.clone(),
            read_only_fs: ctx.tools.read_only_fs.clone(),
            vfs_scope: ctx.tools.vfs_scope.clone(),
            resource_router: ctx.tools.resource_router.clone(),
            capability_snapshot: ctx.tools.capability_snapshot.clone(),
            tool_surface: ctx.tools.tool_surface.clone(),
            tool_capabilities: ctx.tools.tool_capabilities.clone(),
            custom_tools: ctx.tools.custom_tools.clone(),
            model_capabilities: ctx.model_capabilities(),
            image_cache: ctx.media.image_cache.clone(),
            this_turn_image_ids: ctx.media.this_turn_image_ids.clone(),
            bypass_read_memo: false,
            ptc_runtime: ctx.tools.ptc_runtime.clone(),
            ptc_event_sink: None,
            shell_backend: ctx.shell_backend.clone(),
            python_backend: ctx.python_backend.clone(),
            tool_dispatcher: ctx.tool_dispatcher.clone(),
        }
    }
}

impl ToolContext {
    pub(crate) fn from_shared(ctx: &Arc<AgentSharedContext>) -> Self {
        let mut tool_ctx = Self::from(ctx.as_ref());
        let shared = ctx.clone();
        tool_ctx.ptc_event_sink = Some(Arc::new(move |event| shared.log_event(event)));
        let shared_crit = ctx.clone();
        tool_ctx.policy_critical_event_sink = Some(Arc::new(move |event| {
            let shared_inner = shared_crit.clone();
            Box::pin(async move { shared_inner.log_critical_event(event).await })
        }));
        tool_ctx
    }

    pub(crate) async fn emit_policy_effect(
        &self,
        event: crate::events::EventLog,
    ) -> anyhow::Result<()> {
        if let Some(sink) = &self.policy_critical_event_sink {
            sink(event).await?;
        }
        Ok(())
    }
    pub(crate) fn file_edit_context(&self) -> FileEditContext<'_> {
        FileEditContext {
            cwd: &self.cwd,
            snapshots: &self.snapshots,
            file_write_max_bytes: self.tool_config.file_write_max_bytes,
            edit_fuzzy_match: self.tool_config.edit_fuzzy_match,
            edit_fuzzy_threshold: self.tool_config.edit_fuzzy_threshold,
            edit_enforce_seen_lines: self.tool_config.edit_enforce_seen_lines,
            tool_result_max_bytes: self.tool_config.tool_result_max_bytes,
            memo_mutation: &self.memo_mutation,
        }
    }

    pub(crate) fn read_evidence_context(
        &self,
    ) -> anyhow::Result<crate::tools::policy_hook::ReadEvidenceContext<'_>> {
        let artifact_dir = self
            .store
            .path()
            .parent()
            .ok_or_else(|| anyhow::anyhow!("session directory missing"))?
            .join("artifacts");
        Ok(crate::tools::policy_hook::ReadEvidenceContext::new(
            &self.cwd,
            artifact_dir,
            &self.artifacts,
        ))
    }
    /// When the file is byte-identical and an earlier read covers the requested
    /// range, return a short behavioral "reuse that content" response. This is
    /// engine-internal: it never references token budgets or memo mechanics.
    pub fn memo_hit(
        &self,
        path: &Path,
        raw: bool,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Option<String> {
        // A memo hit says "reuse the content you already have", not "here is the
        // content again". Editing still needs the hashline snapshot, so a path
        // whose snapshot was evicted must be read again instead of hitting the
        // memo and leaving the model without a tag.
        if !raw
            && self
                .snapshots
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .latest_tag(path)
                .is_none()
        {
            return None;
        }
        let meta = std::fs::metadata(path).ok()?;
        let mtime = meta.modified().ok()?;
        let epoch = self.memo_epoch.load(Ordering::SeqCst);
        let mutation = self.memo_mutation.load(Ordering::SeqCst);
        let hit = self
            .read_memo
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .hit(
                path,
                meta.len(),
                mtime,
                raw,
                epoch,
                mutation,
                start_line,
                end_line,
            );
        if !hit {
            return None;
        }
        let display = display_tool_path(&self.cwd, path);
        let tag = self
            .snapshots
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .latest_tag(path);
        let mut out = format!(
            "Read({display}): unchanged, no edits since. Reuse that content. If the file changed or you need a different range, read again with a selector."
        );
        if let Some(tag) = tag {
            out.push_str(&format!(
                " Current snapshot: [{display}#{tag}]. Use that header for edits."
            ));
        }
        Some(out)
    }

    /// Record a local read so a later identical request can be short-circuited.
    pub fn memo_record(
        &self,
        path: &Path,
        raw: bool,
        start_line: Option<usize>,
        end_line: Option<usize>,
        precomputed_hash: Option<u64>,
    ) {
        let Ok(meta) = std::fs::metadata(path) else {
            return;
        };
        if !meta.is_file() {
            return;
        }
        let Ok(mtime) = meta.modified() else {
            return;
        };
        let epoch = self.memo_epoch.load(Ordering::SeqCst);
        let mutation = self.memo_mutation.load(Ordering::SeqCst);
        let content_hash = precomputed_hash.or_else(|| {
            const MAX_MEMO_HASH_BYTES: usize = 4 * 1024 * 1024;
            (meta.len() <= MAX_MEMO_HASH_BYTES as u64)
                .then(|| {
                    crate::tools::file::read_regular_file_bytes_bounded(path, MAX_MEMO_HASH_BYTES)
                        .ok()
                        .map(|bytes| crate::tools::read_memo::content_hash(&bytes))
                })
                .flatten()
        });
        self.read_memo
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .record(
                path,
                meta.len(),
                mtime,
                raw,
                start_line,
                end_line,
                epoch,
                mutation,
                content_hash,
            );
    }

    /// Invalidate every memo of this agent after a successful Write/Edit.
    pub fn bump_mutation(&self) {
        self.file_edit_context().bump_mutation();
    }
}

fn display_tool_path(cwd: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(cwd).unwrap_or(path);
    relative
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/")
}

/// Session filesystem paths and API endpoint layout shared across runtime components.
pub struct SessionPathsContext {
    pub cwd: PathBuf,
    pub home: PathBuf,
    /// Value rendered in the model-visible `<environment>` block. Differs from
    /// `home` for sub-agents, which run in an isolated home while keeping the
    /// parent session's heading so forked request prefixes stay identical.
    pub environment_home: PathBuf,
    pub session_layout: SessionLayout,
    pub api_url: String,
    pub events_path: PathBuf,
}

/// Durable session stores, telemetry journals, compaction engine, and session leases.
pub struct SessionStores {
    pub store: Arc<ConversationStore>,
    pub artifacts: Arc<ArtifactManager>,
    pub todo_store: Arc<TodoStore>,
    /// Session-lifetime Plan store: one journal/transition lock per session.
    pub(crate) plan_store: Arc<PlanStore>,
    pub input_inbox: Arc<crate::session::input::InputInbox>,
    pub stats: Arc<StatsTracker>,
    pub usage: Arc<UsageJournal>,
    pub turns: Arc<crate::session::turns::TurnsJournal>,
    pub compaction: Arc<CompactionEngine>,
    /// Session-wide publish-fault latch (see `session::persistence`).
    pub(crate) persistence_fault: crate::session::persistence::PersistenceFault,
    pub(crate) writes: crate::session::lease::SessionWrites,
    pub(crate) billing_turn_id_override: Option<String>,
    pub(crate) budget_check: Option<Arc<dyn Fn() -> anyhow::Result<()> + Send + Sync>>,
}

/// Resolved tool surface, capabilities, snapshots, and resource routing for the session.
pub struct ToolRuntimeContext {
    pub read_memo: Arc<Mutex<crate::tools::read_memo::ReadMemo>>,
    pub memo_epoch: Arc<AtomicU64>,
    pub memo_mutation: Arc<AtomicU64>,
    pub snapshots: Arc<Mutex<FileSnapshotStore>>,
    pub read_only_fs: Option<Arc<dyn ReadOnlyFileSystem>>,
    pub vfs_scope: VfsScope,
    pub resource_router: Arc<ResourceRouter>,
    pub capability_snapshot: Arc<CapabilitySnapshot>,
    pub tool_config: ToolConfig,
    pub tool_resolution_context: ToolResolutionContext,
    pub tool_surface: Arc<ModelToolSurface>,
    pub tool_capabilities: Arc<ResolvedToolCapabilities>,
    pub(crate) custom_tools: Arc<Vec<crate::tools::extension::RegisteredCustomTool>>,
    pub(crate) turn_policies: Arc<Vec<Arc<dyn crate::tools::policy_hook::TurnPolicyProvider>>>,
    pub(crate) default_tool_mask: Option<crate::tools::policy_hook::ToolExecutionMask>,
    pub(crate) default_effect_journal:
        Option<Arc<dyn crate::tools::policy_hook::ToolEffectJournal>>,
    pub(crate) default_tool_observer: Option<Arc<dyn crate::tools::policy_hook::ToolCallObserver>>,
    pub(crate) tool_hooks: Arc<crate::tools::rim_hooks::ToolHookRegistry>,
    pub(crate) prefix_source: Option<Arc<dyn crate::runtime::PrefixSource>>,
    pub(crate) model_capabilities:
        Arc<crate::capabilities::model_capabilities::SessionModelCapabilities>,
    pub(crate) ptc_runtime: Option<Arc<dyn crate::ptc::PtcRuntime>>,
}

/// Image capture and per-turn materialization deduplication state.
pub struct TurnMediaState {
    pub(crate) image_cache: Arc<crate::session::image_cache::ImageCache>,
    /// Image ids captured during the current user input (v7 §9.5).
    pub(crate) this_turn_image_ids: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Image ids whose unavailability warning was already shown in a previous
    /// request (cross-request dedup, review fix).
    pub(crate) warned_image_ids: Arc<Mutex<std::collections::HashSet<String>>>,
}

/// Sub-agent hierarchy identity and live output sink.
pub struct DelegationContext {
    /// 是否为子代理上下文。为 true 时禁止递归调用 SubAgent。
    pub is_sub_agent: bool,
    /// Delegation depth of this agent: 0 for a primary agent, parent + 1 for a
    /// delegated child. Persisted in child metadata and enforced by the surface.
    pub sub_agent_depth: u32,
    /// Root primary session ID at the top of the delegation tree.
    pub root_session_id: String,
    /// Optional sink for live sub-agent streaming. TUI sets this to a channel-backed sink.
    pub sub_stream_tx: Option<Arc<dyn SubAgentStreamSink>>,
    /// Root-level session entry names excluded when copying a parent directory into a forked child.
    pub(crate) fork_excluded_entries: Arc<Vec<String>>,
}

/// Terminal display, event log writer, prefix lock, and stream-json flush state.
pub struct EventIoContext {
    pub display: Arc<dyn Display>,
    /// Live observers for the durable event vocabulary (`events.jsonl`).
    pub(crate) session_event_sinks: Arc<crate::tools::rim_hooks::SessionEventSinkRegistry>,
    pub immutable_prefix: Mutex<Option<ImmutablePrefix>>,
    /// Avoid repeated stderr warnings if event logging starts failing.
    pub event_log_warned: AtomicBool,
    /// Optional serialized writer for production runtimes. Hand-built test
    /// contexts must inject a writer; there is intentionally no synchronous
    /// fallback, so unset writers discard (with one warning) instead of
    /// silently writing through a different path.
    pub(crate) event_log_writer: Option<EventLogWriter>,
    /// Serializes async prefix builds (held across the critical snapshot commit).
    pub(crate) prefix_build_lock: tokio::sync::Mutex<()>,
    /// Per-context stream-json flush throttle. Deliberately not process-global:
    /// multiple embedded runtimes must not share one flush clock.
    pub(crate) stream_flush_last: Mutex<Option<Instant>>,
}

/// AgentSharedContext holds all shared resources accessible by every component.
pub struct AgentSharedContext {
    pub config: Config,
    pub(crate) warnings: Mutex<Vec<crate::runtime::RuntimeWarningCode>>,
    pub(crate) switched_caps:
        Mutex<Option<Arc<crate::capabilities::model_capabilities::SessionModelCapabilities>>>,
    pub(crate) active_model: Mutex<crate::config::ResolvedModel>,
    pub llm_backend: Arc<dyn LlmBackend>,
    pub cancel: CancellationToken,
    /// 用于中断当前任务的事件信号。每轮开始时重置为 false。
    pub interrupt: InterruptSignal,
    pub paths: SessionPathsContext,
    pub stores: SessionStores,
    pub tools: ToolRuntimeContext,
    pub media: TurnMediaState,
    pub delegation: DelegationContext,
    pub io: EventIoContext,
    pub(crate) scope_path: Arc<str>,
    pub(crate) lifecycle: Arc<crate::tools::rim_hooks::RuntimeLifecycle>,
    /// `Bash` 工具的执行后端（由宿主注入，子代理继承）。
    pub(crate) shell_backend: Option<Arc<dyn crate::tools::bash::ShellBackend>>,
    /// `Python` 工具的执行后端（由宿主注入，子代理继承）。
    pub(crate) python_backend: Option<Arc<dyn crate::tools::python::PythonBackend>>,
    /// 宿主级异步内置工具分发器（由宿主注入，子代理继承）。
    pub(crate) tool_dispatcher: Option<Arc<dyn crate::tools::extension::ToolDispatcher>>,
}

impl AgentSharedContext {
    pub(crate) fn model_capabilities(
        &self,
    ) -> Arc<crate::capabilities::model_capabilities::SessionModelCapabilities> {
        let _model = self.active_model.lock().unwrap_or_else(|e| e.into_inner());
        self.switched_caps
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| self.tools.model_capabilities.clone())
    }
    pub(crate) fn warn(&self, code: crate::runtime::RuntimeWarningCode) {
        let mut warnings = self.warnings.lock().unwrap_or_else(|e| e.into_inner());
        if warnings.contains(&code) {
            return;
        }
        warnings.push(code);
        drop(warnings);
        self.log_event(crate::events::EventLog::Extension{kind:"runtime_warning".into(),payload:serde_json::json!({"code":code,"model":self.model_capabilities().initial_model,"provider":self.config.provider_name})});
    }

    pub(crate) fn todo_read_provider(&self) -> Option<&str> {
        use crate::tools::semantic_capabilities::ToolSemanticCapability::TodoInspect;
        self.tools
            .tool_capabilities
            .primary_provider(TodoInspect)
            .map(|provider| provider.tool.as_str())
    }

    pub(crate) fn todo_advance_provider(&self) -> Option<&str> {
        use crate::tools::semantic_capabilities::ToolSemanticCapability::TodoProgressTransition;
        self.tools
            .tool_capabilities
            .primary_provider(TodoProgressTransition)
            .map(|provider| provider.tool.as_str())
    }

    pub fn model(&self) -> String {
        self.active_model
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .actual
            .clone()
    }

    /// Build the compiled-in Mink system prompt for the current context
    /// without logging a `prefix_snapshot` event. Hosts that serve their own
    /// prefix through `PrefixSource` still use this as the compiled fallback.
    pub(crate) fn build_system_prompt(&self) -> anyhow::Result<String> {
        let system_prompt = crate::prompt::Builder {
            cwd: self.paths.cwd.clone(),
            home: self.paths.environment_home.clone(),
            delegation: (self.delegation.sub_agent_depth > 0).then_some(
                crate::prompt::DelegationScope {
                    depth: self.delegation.sub_agent_depth,
                    max_depth: self.tools.tool_config.sub_agent_max_depth,
                },
            ),
            skill_snapshot: Arc::new(self.tools.capability_snapshot.skills.clone()),
            context_file_snapshot: Arc::new(self.tools.capability_snapshot.context_files.clone()),
            rule_snapshot: Arc::new(self.tools.capability_snapshot.rules.clone()),
            mission_file: self.config.mission_file.clone(),
            mission_content: self.config.mission_content.clone(),
            tool_surface: self.tools.tool_surface.clone(),
            tool_capabilities: self.tools.tool_capabilities.clone(),
            edit_mode: self.tools.tool_config.edit_mode,
            edit_fuzzy_match: self.tools.tool_config.edit_fuzzy_match,
            edit_fuzzy_threshold: self.tools.tool_config.edit_fuzzy_threshold,
            edit_enforce_seen_lines: self.tools.tool_config.edit_enforce_seen_lines,
            signal_policy: self.config.signal_policy,
            image_capable: self.model_capabilities().image_input.limits().is_some(),
            skill_index_budget_chars: crate::prompt::skill_index_budget_chars(
                self.config.max_context_tokens,
            ),
            ptc_timeout_secs: self.config.ptc.timeout_secs,
            ptc_max_timeout_secs: self.config.ptc.max_timeout_secs,
        }
        .build_system_prompt()?;
        Ok(system_prompt)
    }

    pub fn max_turns(&self) -> i32 {
        self.config.max_turns
    }
    #[cfg(test)]
    pub fn max_tokens(&self) -> i32 {
        self.config.max_tokens
    }
    pub fn api_key(&self) -> &str {
        &self.config.api_key
    }
    pub fn verbose(&self) -> bool {
        self.config.verbose
    }

    pub fn usage_scope(&self, kind: UsageKind) -> UsageScope {
        let mut scope = self
            .stores
            .usage
            .scope(kind, self.config.session_id.clone());
        if let Some(id) = &self.stores.billing_turn_id_override {
            scope.billing_turn_id = id.clone();
        }
        scope
    }

    /// Return the active billing turn ID if this context is currently inside
    /// a turn or carries a billing override; returns `None` when idle.
    pub(crate) fn current_billing_turn_id(&self) -> Option<String> {
        self.stores
            .billing_turn_id_override
            .clone()
            .or_else(|| self.stores.usage.current_billing_turn_id())
    }

    /// Reliable, deadline- and cancel-bounded commit for critical events.
    ///
    /// Returns the writer's actual write result (not merely "enqueued"), then
    /// keeps the stream-json stdout behaviour of `log_event`: stdout is
    /// emitted for both entry points through one shared implementation.
    pub(crate) async fn log_critical_event(
        &self,
        event: crate::events::EventLog,
    ) -> anyhow::Result<()> {
        debug_assert!(
            event.is_critical(),
            "log_critical_event requires a critical event"
        );
        self.notify_session_event(&event);
        let value = serde_json::to_value(&event)?;
        let stdout_line = if self.config.output_format == OutputFormat::StreamJson {
            Some(serde_json::to_string(&value)?)
        } else {
            None
        };
        let persisted = if self.config.log_events {
            let disk_line = crate::session::event_log::serialize_with_ts_ms(&value)?;
            match &self.io.event_log_writer {
                Some(writer) => writer
                    .send_critical_async(
                        disk_line,
                        &self.cancel,
                        &self.interrupt,
                        crate::session::event_log::CRITICAL_ENQUEUE_DEADLINE,
                    )
                    .await
                    .map_err(|error| anyhow::anyhow!("{error}")),
                None => {
                    let message =
                        "event log writer is not configured; critical event not persisted";
                    self.warn_event_log_once(message);
                    Err(anyhow::anyhow!("{message}"))
                }
            }
        } else {
            Ok(())
        };
        // Compatibility: critical events keep the previous stdout behaviour
        // even when the file commit failed (observability is independent).
        if let Some(line) = stdout_line {
            self.emit_stream_json(&value, &line);
        }
        persisted
    }

    /// One implementation of the stream-json stdout path for every entry
    /// point (`log_event`, `log_raw_event`, `log_critical_event`).
    fn emit_stream_json(&self, value: &Value, line: &str) {
        if self.config.output_format != OutputFormat::StreamJson {
            return;
        }
        let mut stdout = std::io::stdout().lock();
        let write_result = writeln!(stdout, "{line}");
        let flush_result = if write_result.is_ok() && self.should_flush_stream_event(value) {
            stdout.flush()
        } else {
            Ok(())
        };
        if let Err(e) = write_result.and(flush_result) {
            self.warn_event_log_once(&format!("failed to write stream-json event: {e}"));
        }
    }

    /// Forward one typed event to all registered live observers. Delivery is
    /// independent of `log_events`, runs outside locks, and must not affect turn state.
    fn notify_session_event(&self, event: &crate::events::EventLog) {
        self.io.session_event_sinks.notify(
            self.config.session_id.as_str(),
            &self.scope_path,
            event,
        );
    }

    /// Append a typed event to events.jsonl. In stream-json mode, also emit
    /// to stdout. Persistence requires a configured `EventLogWriter`; callers
    /// that build a context by hand (tests, embedded builders) inject one.
    pub fn log_event(&self, event: crate::events::EventLog) {
        let critical = event.is_critical();
        self.notify_session_event(&event);
        let value = match serde_json::to_value(event) {
            Ok(value) => value,
            Err(e) => {
                self.warn_event_log_once(&format!("failed to serialize event: {e}"));
                return;
            }
        };
        if critical {
            // Critical events must use `log_critical_event` (reliable, bounded,
            // propagates failures). Reaching this generic path is a caller
            // bug: never fail silently, but do not block a sync caller either.
            debug_assert!(
                false,
                "critical events must be logged via log_critical_event"
            );
            self.warn_event_log_once(
                "critical event logged through log_event; use log_critical_event for a reliable commit",
            );
            if self.config.log_events
                && let Some(writer) = &self.io.event_log_writer
            {
                match crate::session::event_log::serialize_with_ts_ms(&value) {
                    Ok(line) => {
                        writer.send_best_effort(line);
                    }
                    Err(e) => {
                        self.warn_event_log_once(&format!("failed to serialize event: {e}"));
                    }
                }
            }
        } else if self.config.log_events {
            if let Some(writer) = &self.io.event_log_writer {
                // Async turn paths must not block on writer backpressure: an
                // overflow is counted and surfaces on the next flush.
                match crate::session::event_log::serialize_with_ts_ms(&value) {
                    Ok(line) => {
                        writer.send_best_effort(line);
                    }
                    Err(e) => {
                        self.warn_event_log_once(&format!("failed to serialize event: {e}"));
                    }
                }
            } else {
                self.warn_event_log_once("event log writer is not configured; event discarded");
            }
        }
        if self.config.output_format == OutputFormat::StreamJson {
            match serde_json::to_string(&value) {
                Ok(line) => self.emit_stream_json(&value, &line),
                Err(e) => {
                    self.warn_event_log_once(&format!("failed to serialize event: {e}"));
                }
            }
        }
    }

    /// Append a raw JSON event line to events.jsonl (and stream-json stdout
    /// when enabled), without going through the typed `EventLog` enum. Used by
    /// public extension hooks that write host-defined event shapes.
    pub(crate) fn log_raw_event(&self, value: serde_json::Value) {
        if self.config.log_events {
            if let Some(writer) = &self.io.event_log_writer {
                match crate::session::event_log::serialize_with_ts_ms(&value) {
                    Ok(line) => {
                        writer.send_best_effort(line);
                    }
                    Err(e) => {
                        self.warn_event_log_once(&format!("failed to serialize event: {e}"));
                    }
                }
            } else {
                self.warn_event_log_once("event log writer is not configured; event discarded");
            }
        }
        if self.config.output_format == OutputFormat::StreamJson {
            match serde_json::to_string(&value) {
                Ok(line) => self.emit_stream_json(&value, &line),
                Err(e) => {
                    self.warn_event_log_once(&format!("failed to serialize event: {e}"));
                }
            }
        }
    }

    pub(crate) async fn flush_event_log(&self) -> std::io::Result<()> {
        if let Some(writer) = &self.io.event_log_writer {
            writer.flush().await?;
        }
        Ok(())
    }

    fn warn_event_log_once(&self, message: &str) {
        if !self.io.event_log_warned.swap(true, Ordering::SeqCst) {
            let _ = writeln!(std::io::stderr(), "[mink] Warning: {message}");
        }
    }

    fn should_flush_stream_event(&self, value: &Value) -> bool {
        const FLUSH_INTERVAL: Duration = Duration::from_millis(80);

        let event_type = value.get("type").and_then(Value::as_str).unwrap_or("");
        let force = matches!(
            event_type,
            "final"
                | "tool_call"
                | "tool_result"
                | "stop"
                | "error"
                | "retry"
                | "turn_error"
                | "llm_wait"
        );

        let now = Instant::now();
        let mut last = self
            .io
            .stream_flush_last
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let due = match *last {
            Some(prev) => now.duration_since(prev) >= FLUSH_INTERVAL,
            None => true,
        };
        let stream_delta = matches!(event_type, "text");
        if force || (stream_delta && due) {
            *last = Some(now);
            true
        } else {
            false
        }
    }
}
