mod builder;
mod config;
pub(crate) mod context_build;
#[path = "tools.rs"]
mod custom_tools;
pub(crate) mod ephemeral;
mod events;
mod extensions;
mod handle;
mod integrity;
pub(crate) mod internal_turn;
mod local_executor;
mod options;
pub use mink_config::ResolvedRetrieval;
mod sdk_adapter;
pub use integrity::{IntegrityFinding, IntegrityReport, IntegrityStatus};
pub mod session;
pub(crate) use custom_tools::RegisteredCustomTool;

pub mod llm {
    pub use crate::config::LlmRecoveryPolicy;
    pub use crate::llm::client::{
        LlmBackend, LlmCacheProjection, LlmCancelToken, LlmErrorEvent, LlmEvent, LlmEventStream,
        LlmPurpose, LlmRequest, LlmRequestFailure, LlmResponseStream, LlmRetryEvent, LlmStopEvent,
        LlmTextEvent, LlmThinkingEvent, LlmToolCallEvent, LlmUsageEvent, OpenAiCompatibleBackend,
        OpenAiCompatibleOptions, TokenParamKind,
    };
    pub use crate::llm::deepseek_web::DeepSeekWebResponse;
    pub use crate::llm::recovery::{LlmUpstreamError, UpstreamFailureKind};
}

pub mod tools {
    pub use super::custom_tools::{
        AgentTool, ToolActivation, ToolCapabilityOffer, ToolDefinition, ToolDispatcher, ToolError,
        ToolExecutionContext, ToolExecutionMode, ToolImageOutput, ToolOutput, ToolPtcExposure,
        ToolRoleScope,
    };
    pub use super::local_executor::{LocalToolCall, LocalToolExecutor, LocalToolExecutorOptions};
    pub use super::options::ToolOptions;
    pub use crate::config::{ToolApprovalMode, ToolApprovalPolicy};
    /// `Bash` 工具的执行后端：宿主可实现它来替换默认的本机 `bash -lc`。
    pub use crate::tools::bash::{ProcessShellBackend, ShellBackend, ShellOutcome, ShellRequest};
    pub use crate::tools::metadata::{
        ApprovalTier, ToolBlocker, ToolFailureKind, ToolResultKind, ToolStatus,
    };
    pub use crate::tools::process::ProcessTermination;
    /// `Python` 工具的执行后端：宿主可实现它来替换默认的本机 `python3`。
    pub use crate::tools::python::{
        ProcessPythonBackend, PythonBackend, PythonOutcome, PythonRequest,
    };
    pub use crate::tools::rim_hooks::{
        EphemeralContextBlock, ModelRequestHook, ModelRequestHookContext, ModelRequestPatch,
        RuntimePlugin, ToolExecutionGate, ToolGateDecision, ToolGateRequest, ToolOutputFilter,
        ToolOutputFilterContext, ToolOutputMutation,
    };
    pub use crate::tools::semantic_capabilities::{
        CapabilityAvailability, CapabilityUseScope, ProviderTier, ToolSemanticCapability,
    };
}

pub mod vfs {
    pub use crate::tools::vfs::{
        ReadOnlyFileSystem, VfsGlobRequest, VfsGlobResult, VfsGrepEntry, VfsGrepRequest,
        VfsGrepResult, VfsImage, VfsReadRequest, VfsReadResult, VfsScope, format_virtual_glob,
        format_virtual_grep, normalize_virtual_file_path, normalize_virtual_root,
        select_virtual_lines, tool_line_count, validate_virtual_glob_request,
        validate_virtual_grep_request,
    };
}

pub mod ptc {
    pub use crate::cancel::{CancellationToken, InterruptSignal};
    #[cfg(feature = "python-sandbox")]
    pub use crate::ptc::WasiPythonPtcRuntime;
    /// 宿主实现自定义 Python 后端时可直接复用内置协议。
    pub use crate::ptc::protocol::{BOOTSTRAP_PY, drive_bootstrap, resolve_timeout_and_cwd};
    pub use crate::ptc::{
        PtcBackendKind, PtcBindingDispatcher, PtcBindingError, PtcBindingSuccess, PtcConfig,
        PtcFailureKind, PtcImageDescriptor, PtcMode, PtcOutputItem, PtcRunFailure, PtcRunRequest,
        PtcRunResult, PtcRunSpec, PtcRuntime, SubprocessPythonPtcRuntime,
    };
    pub use crate::tools::extension::ToolPtcExposure;
    pub use crate::ui::{PtcRunDisplay, PtcSubCallDisplay};
}

pub mod ui {
    pub use crate::ui::{
        ArtifactDisplay, Display, PlanDisplay, PlanTransitionDisplay, PresentedToolResultDisplay,
        StatsSnapshot, SubAgentStreamKind, SubAgentStreamSink, TodoChangeDisplay,
        TodoCountsDisplay, TodoDisplay, TodoItemDisplay, TodoStatusDisplay, ToolCallDisplay,
        ToolPresentation, ToolResultDisplay, llm_wait_heartbeat_message,
        parse_llm_wait_heartbeat_elapsed,
    };
}

pub use crate::agent::failure::TurnFailureReason;
pub use crate::cancel::{CancellationToken, InterruptSignal};
pub use crate::capabilities::CapabilitySnapshot;
pub use crate::capabilities::model_capabilities::{
    ImageDetail, ImageInputCapability, ImageLimitsOverrides, OpenAiChatImageUrlLimits,
    TokenEstimator, WireProtocol,
};
pub use crate::capabilities::{
    CapabilityExposure, LoadedSkill, RuntimeSkill, SkillCapability, SkillDiscoveryPolicy,
    SkillLoadContext, SkillProvider, SourceLevel, SourceMeta,
};
pub use crate::config::DEFAULT_PROVIDER_HTTP_TIMEOUT_SECS;
pub use crate::config::{
    ContextStrategy, EditMode, ModelResolver, OutputFormat, ResolvedConfig, ResolvedModel,
    SandboxConfig, SandboxPythonConfig, SignalPolicy, WebOptions, vision_model_defaults,
};
pub use crate::runtime::extensions::{PostInitContext, PostInitHook, PrefixSource};
/// 同目录临时文件 + rename 的原子替换（session 状态文件共用实现）。
#[doc(hidden)]
pub use crate::session::atomic_file::atomic_replace;
#[doc(hidden)]
pub use crate::session::attachments::restrict_private_dir;
pub use crate::session::attachments::{AttachmentDescriptor, AttachmentStore};
pub use crate::session::input::{HumanInput, InputInbox, InputReceipt, InputStatus};
pub use crate::session::paths::SessionLayout;
pub use crate::tools::image::ImageFormat;
pub use crate::tools::image::probe as probe_image;
pub(crate) use builder::build_runtime;
pub use config::{SessionInfo, SessionPolicy};
pub(crate) use events::TurnEventEmitter;
pub use events::{AgentEvent, AgentEventKind, EventSink, SessionEventSink};
pub use session::SessionReader;

/// Durable session event vocabulary (`events.jsonl`).
pub use crate::events::EventLog as SessionEvent;
pub use crate::events::SessionEventBatch;
/// Non-fatal changes detected while reconstructing a session.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeWarningCode {
    PrefixChanged,
    ProviderChanged,
    ModelCapabilitiesChanged,
    ImageInputUnavailable,
    ContextBudgetReduced,
    ProviderUnavailable,
    DerivedSnapshotRebuilt,
    RetrievalUnavailable,
    SelectionSyncUnconfirmed,
}

pub use handle::{
    AgentEventStream, AgentRuntime, AgentRuntimeHandle, CompactOutcome, ModelSwitchOutcome,
    RestartError, RuntimeError, RuntimeResult, SessionRestart, TurnId, TurnOutcome,
};
pub use options::{AgentOptions, ContextPolicy, GenerationOptions, ProviderOptions};

/// Whether this input is an explicit Search/Fetch turn.
pub fn is_web_retrieval_command(input: &str) -> bool {
    crate::tools::web::command(input).is_some()
}

/// 运行时限值校验的唯一公共实现（CLI 与 SDK 请求层共用）。
#[allow(clippy::too_many_arguments)]
pub fn validate_runtime_limits(
    edit_fuzzy_threshold: f64,
    max_tokens: i32,
    max_turns: i32,
    context_compact_pct: u8,
    context_reserve_tokens: usize,
    context_compact_tail_tokens: usize,
    context_compact_max_output_tokens: i32,
    max_context_tokens: usize,
) -> anyhow::Result<()> {
    crate::config::validate_runtime_limits(
        edit_fuzzy_threshold,
        max_tokens,
        max_turns,
        context_compact_pct,
        context_reserve_tokens,
        context_compact_tail_tokens,
        context_compact_max_output_tokens,
        max_context_tokens,
    )
}

pub use sdk_adapter::{
    exit_code_from_turn, final_from_outcome, runtime_skills_from_sdk_request,
    skill_discovery_policy_from_sdk_request,
};

pub use crate::agent::orchestrator::TurnStatus;

/// CLI-process bootstrap. Embedded applications should configure sandboxing at
/// their own process boundary instead.
#[doc(hidden)]
pub use crate::sandbox::llm_bridge::{
    LlmBridgeSpec, LlmBridgeUpstream, env_var_with_bridge, init_llm_bridge_from_env,
    llm_bridge_active,
};

/// CLI-process bootstrap. Embedded applications should configure sandboxing at
/// their own process boundary instead.
#[doc(hidden)]
pub fn reexec_in_sandbox(config: &SandboxConfig, exe: &std::path::Path, args: &[String]) {
    crate::sandbox::reexec_in_sandbox(config, exe, args);
}

/// CLI-process bootstrap with an optional outer Host LLM Bridge for
/// `allow_network = false` sessions.
#[doc(hidden)]
pub fn reexec_in_sandbox_with_bridge(
    config: &SandboxConfig,
    bridge: Option<LlmBridgeSpec>,
    exe: &std::path::Path,
    args: &[String],
) {
    crate::sandbox::reexec_in_sandbox_with_bridge(config, bridge, exe, args);
}

pub use crate::session::lease::SessionLease;

/// Advanced/experimental orchestrator extension SPI for external schedulers
/// (such as `mink-goal`). Not part of the core embedding stability contract;
/// ordinary embedders should use the top-level [`mink::runtime`](self) API.
pub mod ext {
    pub use super::handle::{RuntimeExtHandle, TurnPermit};
    pub use super::internal_turn::{
        ArtifactReader, ArtifactRef, EphemeralChildOptions, EphemeralChildOutcome,
        EphemeralChildStatus, ExtensionEmitter, ExternalController, InternalTurnHooks,
        InternalTurnPolicy, InternalTurnRequest, PreparedInternalTurn, ScopedToolOutcome,
        StopCause, TurnBillingHook, TurnPreAdmissionHook, TurnRollbackHook, TurnSettlementContext,
        TurnSettlementHook,
    };
    pub use crate::agent::failure::BudgetExhaustedError;
    pub use crate::agent::sub_executor::EphemeralChildSession;
    pub use crate::resources::selector::{ReadPathSelection, split_read_path_selection};
    pub use crate::session::atomic_file::sync_parent;
    pub use crate::session::compaction::{
        CompactionCheckpoint, CompactionCheckpointProvider, checkpoint_budget_chars,
    };
    pub use crate::session::persistence::{
        PersistenceFault, PersistenceFaultError, PersistenceFaultInfo, publish_state,
    };
    pub use crate::tools::metadata::effect_outcome_known;
    pub use crate::tools::policy_hook::{
        ReadEvidenceContext, ReadObservation, ToolCallObserver, ToolEffectJournal,
        ToolExecutionMask, TurnPolicyProvider,
    };
    pub use crate::tools::rim_hooks::{RegistrationGuard, ToolHookStats, scopes_related};
    pub use crate::tools::runner::format_tool_result;
}

#[cfg(test)]
#[path = "session_event_sink_tests.rs"]
mod session_event_sink_tests;

#[cfg(test)]
#[path = "turn_failure_tests.rs"]
mod turn_failure_tests;
