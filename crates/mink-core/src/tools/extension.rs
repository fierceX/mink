//! Host supplied tools and the execution boundary they receive.

use crate::cancel::CancellationToken;
use crate::tools::metadata::{ApprovalTier, ToolResultKind};
use crate::tools::process::ProcessTermination;
use crate::tools::semantic_capabilities::{
    CapabilityAvailability, CapabilityUseScope, ProviderTier, ToolSemanticCapability,
};
use async_trait::async_trait;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolExecutionMode {
    ParallelReadOnly,
    Sequential,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolActivation {
    Enabled,
    ExplicitOnly,
}

/// Controls where a custom tool is exposed when PTC (`RunCode`) is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolPtcExposure {
    /// Follow the active `PtcMode` (`Tool` exposes on both wire and `<ptc-sdk>`; `Exclusive` exposes in `<ptc-sdk>`).
    #[default]
    Default,
    /// Always expose on wire only (direct tool calls), even in `PtcMode::Exclusive`; never callable inside `RunCode`.
    DirectOnly,
    /// Expose inside `<ptc-sdk>` (`RunCode`) only when PTC is active (falls back to wire when `PtcMode::Off`).
    ProgrammaticOnly,
}

/// Controls which agent roles include a custom tool in their resolved surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ToolRoleScope {
    /// Available to primary and delegated sub-agents, excluded from scoped child sessions.
    #[default]
    PrimaryAndSubAgent,
    /// Available only to the primary agent.
    PrimaryOnly,
    /// Available to all roles (primary, sub-agent, and scoped child sessions).
    All,
}

#[derive(Debug, Clone)]
pub struct ToolDefinition {
    pub name: String,
    pub summary: String,
    pub input_schema: Value,
    pub approval: ApprovalTier,
    pub result_kind: ToolResultKind,
    pub execution: ToolExecutionMode,
    pub mutating: bool,
    pub discoverable: bool,
    pub storm_exempt: bool,
    pub side_effect_exempt: bool,
    pub role_scope: ToolRoleScope,
    pub activation: ToolActivation,
    pub ptc_exposure: ToolPtcExposure,
    pub hard_dependencies: Vec<String>,
    pub semantic_capabilities: Vec<ToolCapabilityOffer>,
}

#[derive(Debug, Clone)]
pub struct ToolCapabilityOffer {
    pub capability: ToolSemanticCapability,
    pub tier: ProviderTier,
    pub priority: u16,
    pub available_if: CapabilityAvailability,
    pub use_scope: CapabilityUseScope,
}

impl ToolDefinition {
    pub fn new(name: impl Into<String>, summary: impl Into<String>, input_schema: Value) -> Self {
        Self {
            name: name.into(),
            summary: summary.into(),
            input_schema,
            approval: ApprovalTier::Read,
            result_kind: ToolResultKind::Text,
            execution: ToolExecutionMode::ParallelReadOnly,
            mutating: false,
            discoverable: false,
            storm_exempt: false,
            side_effect_exempt: false,
            role_scope: ToolRoleScope::PrimaryAndSubAgent,
            activation: ToolActivation::Enabled,
            ptc_exposure: ToolPtcExposure::Default,
            hard_dependencies: Vec::new(),
            semantic_capabilities: Vec::new(),
        }
    }

    pub fn with_ptc_exposure(mut self, exposure: ToolPtcExposure) -> Self {
        self.ptc_exposure = exposure;
        self
    }

    pub fn with_role_scope(mut self, role_scope: ToolRoleScope) -> Self {
        self.role_scope = role_scope;
        self
    }

    pub fn with_side_effect_exempt(mut self, exempt: bool) -> Self {
        self.side_effect_exempt = exempt;
        self
    }

    pub fn with_approval(mut self, approval: ApprovalTier) -> Self {
        self.approval = approval;
        self
    }

    pub fn with_result_kind(mut self, result_kind: ToolResultKind) -> Self {
        self.result_kind = result_kind;
        self
    }

    pub fn with_execution(mut self, execution: ToolExecutionMode) -> Self {
        self.execution = execution;
        self
    }

    pub fn with_mutating(mut self, mutating: bool) -> Self {
        self.mutating = mutating;
        self
    }

    pub fn with_storm_exempt(mut self, storm_exempt: bool) -> Self {
        self.storm_exempt = storm_exempt;
        self
    }
}

const DEFAULT_EXECUTION_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone)]
pub struct ToolExecutionContext {
    call_id: String,
    cwd: PathBuf,
    interrupt: Arc<AtomicBool>,
    cancel: CancellationToken,
    timeout: Duration,
    memo_epoch: u64,
    allowed_ptc_tools: Option<Vec<String>>,
}

impl ToolExecutionContext {
    pub fn new(cwd: PathBuf, interrupt: Arc<AtomicBool>) -> Self {
        Self {
            call_id: String::new(),
            cwd,
            interrupt,
            cancel: CancellationToken::new(),
            timeout: DEFAULT_EXECUTION_TIMEOUT,
            memo_epoch: 0,
            allowed_ptc_tools: None,
        }
    }

    pub fn with_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.call_id = call_id.into();
        self
    }

    pub fn with_cancel_token(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_memo_epoch(mut self, memo_epoch: u64) -> Self {
        self.memo_epoch = memo_epoch;
        self
    }

    pub fn with_allowed_ptc_tools(mut self, tools: Vec<String>) -> Self {
        self.allowed_ptc_tools = Some(tools);
        self
    }

    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn is_cancelled(&self) -> bool {
        self.interrupt.load(Ordering::SeqCst) || self.cancel.is_cancelled()
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn memo_epoch(&self) -> u64 {
        self.memo_epoch
    }

    /// Effective programmatic sub-tools permitted inside `RunCode` after
    /// intersecting the resolved surface with the active turn `ToolExecutionMask`.
    pub fn allowed_ptc_tools(&self) -> Option<&[String]> {
        self.allowed_ptc_tools.as_deref()
    }
}

/// Raw image payload returned by a custom tool or [`ToolDispatcher`].
///
/// The runtime always re-validates `bytes` locally (format probe, allowed MIME,
/// dimensions, pixels, and batch budget) before admitting or caching the image.
#[derive(Debug, Clone)]
pub struct ToolImageOutput {
    pub bytes: Vec<u8>,
    pub name: Option<String>,
    pub display_path: Option<String>,
}

impl ToolImageOutput {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            name: None,
            display_path: None,
        }
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_display_path(mut self, display_path: impl Into<String>) -> Self {
        self.display_path = Some(display_path.into());
        self
    }
}

#[non_exhaustive]
#[derive(Debug, Clone)]
pub struct ToolOutput {
    pub content: String,
    pub conversation_content: Option<String>,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub structured_value: Option<serde_json::Value>,
    pub images: Vec<ToolImageOutput>,
    pub no_mutation: bool,
    pub edited_paths: Vec<String>,
    pub termination: Option<ProcessTermination>,
}

impl ToolOutput {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            conversation_content: None,
            success: true,
            exit_code: None,
            structured_value: None,
            images: Vec::new(),
            no_mutation: false,
            edited_paths: Vec::new(),
            termination: None,
        }
    }

    pub fn with_conversation_content(mut self, content: impl Into<String>) -> Self {
        self.conversation_content = Some(content.into());
        self
    }

    pub fn with_success(mut self, success: bool) -> Self {
        self.success = success;
        self
    }

    pub fn with_exit_code(mut self, exit_code: Option<i32>) -> Self {
        self.exit_code = exit_code;
        self
    }

    pub fn with_structured_value(mut self, value: serde_json::Value) -> Self {
        self.structured_value = Some(value);
        self
    }

    pub fn with_images(mut self, images: Vec<ToolImageOutput>) -> Self {
        self.images = images;
        self
    }

    pub fn with_image(mut self, image: ToolImageOutput) -> Self {
        self.images.push(image);
        self
    }

    pub fn with_no_mutation(mut self, no_mutation: bool) -> Self {
        self.no_mutation = no_mutation;
        self
    }

    pub fn with_edited_paths(mut self, edited_paths: Vec<String>) -> Self {
        self.edited_paths = edited_paths;
        self
    }

    pub fn with_termination(mut self, termination: Option<ProcessTermination>) -> Self {
        self.termination = termination;
        self
    }
}

#[derive(Debug, Clone)]
pub struct ToolError {
    message: String,
    /// Set by [`ToolError::argument`]: pure argument decoding failure with no
    /// side effect. The runtime reports it as model-format feedback.
    argument: bool,
}

impl ToolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            argument: false,
        }
    }

    /// Construct a pure argument-decoding failure. Callers must guarantee the
    /// error is returned before any side effect occurs.
    pub fn argument(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            argument: true,
        }
    }

    pub fn is_argument(&self) -> bool {
        self.argument
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

// async_trait expands a bare `#[must_use]` into generated code; the lint
// cannot be satisfied there (macro output cannot carry a reason message).
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait AgentTool: Send + Sync {
    fn definition(&self) -> ToolDefinition;
    async fn execute(
        &self,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError>;
}

/// Host-level asynchronous execution dispatcher for built-in execution-plane tools.
///
/// Control-plane built-in tools (`Todo*`, `Plan*`, `SelectProjection`, `SubAgent`)
/// and cloud-resident session resources (`Read`/`Grep` targeting `artifact://`,
/// `skill://`, `rule://`, `session://`, `image://`, registered custom resource
/// handlers, or unknown URL schemes) are always executed by the core runtime.
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait ToolDispatcher: Send + Sync {
    /// Return `true` when the host executes `tool_name` instead of the built-in
    /// registry and local filesystem probes.
    fn handles(&self, tool_name: &str) -> bool;

    async fn execute(
        &self,
        tool_name: &str,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError>;
}

#[derive(Clone)]
pub(crate) struct RegisteredCustomTool {
    pub definition: ToolDefinition,
    pub executor: Arc<dyn AgentTool>,
}

pub(crate) fn freeze_custom_tools(tools: Vec<Arc<dyn AgentTool>>) -> Vec<RegisteredCustomTool> {
    tools
        .into_iter()
        .map(|executor| RegisteredCustomTool {
            definition: executor.definition(),
            executor,
        })
        .collect()
}
