use crate::agent::failure::TurnFailureReason;
use crate::protocol::UsageEvent;
use crate::session::usage::UsageSummary;
use crate::tools::metadata::{ToolResultKind, ToolStatus};
use crate::ui::{ArtifactDisplay, ToolPresentation};
use serde::{Deserialize, Serialize};
use serde_json::Value;

impl EventLog {
    /// Contract-critical evidence that must not be silently dropped.
    ///
    /// Diagnostics may degrade under writer backpressure (loss is counted and
    /// reported); these events are read back to reconstruct state (prefix
    /// cache, signal recovery audits) and therefore require a reliable,
    /// deadline-bounded commit whose failure reaches the caller.
    pub fn is_critical(&self) -> bool {
        matches!(
            self,
            EventLog::PrefixSnapshot { .. }
                | EventLog::SignalRollback { .. }
                | EventLog::SignalRollbackError { .. }
                | EventLog::SignalReplan { .. }
                | EventLog::SignalReplanError { .. }
                | EventLog::SignalHandover { .. }
                | EventLog::PolicyEffect { .. }
        )
    }
}

/// Typed events.jsonl vocabulary.
///
/// `type` values and field names are the durable offline/replay contract and
/// must not change. `version` is optional on the variants where the historical
/// writer emitted no version field; newer typed writes preserve that byte
/// shape by using `None`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum EventLog {
    SessionStart {
        session_id: String,
    },
    UserInput {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        content: String,
    },
    RuntimeTurnStarted {
        turn_id: String,
    },
    TurnStart {
        model: String,
        model_alias: Option<String>,
        belief: f64,
        forced_model: Option<String>,
    },
    Thinking {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        content: String,
    },
    Text {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        content: String,
    },
    ToolCall {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        name: String,
        id: String,
        input: Value,
    },
    ToolResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        tool_use_id: String,
        name: String,
        content: String,
        #[serde(default = "default_tool_status")]
        status: ToolStatus,
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default = "default_tool_result_kind")]
        result_kind: ToolResultKind,
        #[serde(default)]
        presentation: Option<ToolPresentation>,
        #[serde(default)]
        artifacts: Vec<ArtifactDisplay>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    Usage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        input_tokens: i64,
        output_tokens: i64,
        cache_read_input_tokens: i64,
        cache_creation_input_tokens: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_tokens: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_context: Option<usize>,
        kind: String,
    },
    Signal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        signal_kind: String,
        severity: f64,
        source_tool: String,
        exit_code: Option<i32>,
        matched_pattern: Option<String>,
        message: String,
    },
    Compact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        trigger: String,
        result: String,
    },
    CompactionCheck {
        trigger: String,
        pressure_source: String,
        local_tokens: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_baseline_tokens: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        calibrated_tokens: Option<usize>,
        threshold_tokens: usize,
        projection_generation: u64,
    },
    ContextProjection {
        trigger: String,
        outcome: String,
        view_generation: u64,
        before_tokens: usize,
        after_tokens: usize,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        omitted_ranges: Vec<[usize; 2]>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        curator_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    TurnTracking {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        decision: String,
        tool_call_count: u32,
        tool_error_count: u32,
        belief: f64,
        model: String,
    },
    TurnFinal {
        billing_turn_id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<TurnFailureReason>,
        tool_call_count: u32,
        tool_error_count: u32,
        elapsed_ms: u64,
        error: Option<String>,
        usage: UsageSummary,
    },
    TurnError {
        error: String,
        category: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<TurnFailureReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        severity: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        belief: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle_ms: Option<u64>,
    },
    /// 前缀构建/失效重建时的完整快照：使任意请求的 system prompt 与 tools
    /// 可离线重建（"模型可见 = 日志可重建"）。仅在构建时写，不逐请求写。
    PrefixSnapshot {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        fingerprint: String,
        dependency_fingerprint: String,
        system_prompt: String,
        tools_json: Vec<Value>,
    },
    ToolSurface {
        role: String,
        filesystem_backend: String,
        active: Vec<String>,
        hidden: Vec<Value>,
        surface_fingerprint: String,
    },
    ToolCapabilityResolution {
        bindings: Vec<Value>,
        capability_fingerprint: String,
    },
    PromptWorkflowResolution {
        active_workflows: Vec<String>,
        workflow_fingerprint: String,
    },
    SubAgent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        session_id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        depth: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_tool_use_id: Option<String>,
    },
    PtcDispatchStart {
        parent_tool_use_id: String,
        sub_call_id: String,
        tool_name: String,
        input: Value,
    },
    PtcDispatchEnd {
        parent_tool_use_id: String,
        sub_call_id: String,
        tool_name: String,
        status: ToolStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        duration_ms: u64,
        summary: String,
        result_kind: ToolResultKind,
    },
    PtcRunSummary {
        parent_tool_use_id: String,
        mode: String,
        sub_call_count: usize,
        failed_sub_calls: usize,
        unique_tools: Vec<String>,
        code_bytes: usize,
        raw_sub_call_bytes: usize,
        inspected_output_bytes: usize,
        output_truncated: bool,
        duration_ms: u64,
        outcome: String,
    },
    Scavenge {
        note: String,
    },
    SignalRecoveryGuard {
        action: String,
        tool: String,
        tool_use_id: String,
        reason: String,
        guard_blocks: usize,
    },
    SignalRollbackError {
        path: String,
        error: String,
    },
    SignalRollback {
        files: Vec<Value>,
    },
    SignalReplanError {
        attempts: usize,
        session_id: String,
        error: String,
    },
    SignalReplan {
        attempts: usize,
        session_id: String,
        status: String,
        text_len: usize,
    },
    SignalHandover {
        belief: f64,
        edited_paths: Vec<String>,
        evidence: String,
        options: Vec<String>,
    },
    LlmWait {
        phase: String,
        elapsed_secs: u64,
        idle_secs: u64,
    },
    /// Minimal bounded-recovery diagnostic record: round and
    /// attempt identity, error category, retry/window counters and terminal.
    /// Diagnostic-grade: may degrade under writer backpressure with the
    /// existing loss accounting, never a critical state commit.
    LlmRecovery {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        round: Option<u32>,
        attempt: u32,
        category: String,
        retries: u32,
        window_errors: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terminal: Option<String>,
    },
    Stop {
        reason: String,
    },
    /// Authoritative record of an outer policy gate or output filter mutation.
    PolicyEffect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        anchor: String,
        policy_id: String,
        call_id: String,
        tool_name: String,
        action: String,
        code: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        is_sub_agent: bool,
        is_ptc_nested: bool,
    },
    Extension {
        kind: String,
        payload: Value,
    },
    Retry,
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u8>,
        message: String,
    },
}

/// One incremental read of `events.jsonl`.
///
/// `skipped` counts complete lines that were not valid [`EventLog`] values
/// (unknown `type`, invalid UTF-8 or malformed JSON). A partial trailing line
/// is never consumed and is not counted: it stays at `next_offset` until the
/// writer finishes it.
#[derive(Debug, Clone, Default)]
pub struct SessionEventBatch {
    pub events: Vec<EventLog>,
    pub next_offset: u64,
    pub skipped: usize,
    /// The requested offset was past the current end of the file.
    /// `next_offset` is reset to 0 so the caller can decide to reread.
    pub truncated: bool,
}

fn default_tool_status() -> ToolStatus {
    ToolStatus::Succeeded
}

fn default_tool_result_kind() -> ToolResultKind {
    ToolResultKind::Text
}

impl EventLog {
    pub fn usage(usage: &UsageEvent, kind: &str) -> Self {
        Self::Usage {
            version: None,
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_input_tokens: usage.cache_read_input_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            context_tokens: None,
            max_context: None,
            kind: kind.to_string(),
        }
    }
}

/// Compaction trigger values persisted in [`EventLog::Compact`].
pub mod compaction_trigger {
    pub const MANUAL: &str = "manual";
    pub const STARTUP_REPAIR: &str = "startup_repair";
    pub const EMERGENCY: &str = "emergency";
    pub const PREFLIGHT: &str = "preflight";
    pub const OVERFLOW: &str = "overflow";

    /// Returns true when the compaction trigger is session-scoped rather than
    /// owned by a single conversation turn.
    pub fn is_session_scoped(trigger: &str) -> bool {
        matches!(trigger, MANUAL | STARTUP_REPAIR | EMERGENCY)
    }
}

/// Projection commit outcomes persisted in [`EventLog::ContextProjection`].
pub mod projection_outcome {
    pub const COMMITTED: &str = "committed";
    pub const UNCHANGED: &str = "unchanged";
    pub const FAILED: &str = "failed";
    pub const TIMED_OUT: &str = "timed_out";
}

/// Canonical sub-agent lifecycle statuses recorded in [`EventLog::SubAgent`]
/// and runtime stream updates.
pub mod subagent_status {
    pub const LAUNCHED: &str = "launched";
    pub const RUNNING: &str = "running";
    pub const OK: &str = "ok";
    pub const SUCCEEDED: &str = "succeeded";
    pub const COMPLETED: &str = "completed";
    pub const CANCELLED: &str = "cancelled";
    pub const INTERRUPTED: &str = "interrupted";
    pub const FAILED: &str = "failed";
    pub const TIMED_OUT: &str = "timed_out";
}

#[cfg(test)]
#[path = "events_tests.rs"]
mod tests;
