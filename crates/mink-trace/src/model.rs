use mink::runtime::session::TokenUsage;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Options controlling how a session directory is loaded into a [`TraceGraph`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadOptions {
    /// Recursively load `subagents/` child sessions (default `true`).
    pub include_subagents: bool,
    /// Include bounded tool input/output snippets on `ToolCall` and `PtcCall`
    /// spans (default `false` to prevent sensitive data / payload bloat).
    pub include_tool_io: bool,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            include_subagents: true,
            include_tool_io: false,
        }
    }
}

/// Normalized span category shared by all exporters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanKind {
    Session,
    Turn,
    LlmRequest,
    ToolCall,
    PtcCall,
    Compaction,
    SubAgent,
}

impl SpanKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Turn => "turn",
            Self::LlmRequest => "llm_request",
            Self::ToolCall => "tool_call",
            Self::PtcCall => "ptc_call",
            Self::Compaction => "compaction",
            Self::SubAgent => "sub_agent",
        }
    }
}

/// Whether a span's `[start_ms, end_ms]` interval came from persisted
/// timestamps/durations or was interpolated from parent bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingSource {
    Observed,
    Estimated,
}

impl TimingSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Estimated => "estimated",
        }
    }
}

/// Terminal outcome of a span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanStatus {
    Ok,
    Error,
    Cancelled,
}

impl SpanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One normalized span in the assembled [`TraceGraph`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceSpan {
    /// Deterministic 16-char lowercase hex (8-byte OTel SpanId, guaranteed non-zero).
    pub span_id: String,
    pub parent_span_id: Option<String>,
    pub session_id: String,
    pub billing_turn_id: Option<String>,
    pub depth: u32,
    pub kind: SpanKind,
    pub name: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub timing_source: TimingSource,
    pub status: SpanStatus,
    pub attributes: BTreeMap<String, serde_json::Value>,
}

/// Aggregated span counts, durations, and token accounting for a [`TraceGraph`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TraceSummary {
    pub session_count: usize,
    pub turn_count: usize,
    pub llm_request_count: usize,
    pub tool_call_count: usize,
    pub ptc_call_count: usize,
    pub compaction_count: usize,
    pub subagent_count: usize,
    pub error_count: usize,
    pub estimated_span_count: usize,
    pub total_duration_ms: u64,
    /// Total tokens across all `LlmRequest` spans attributed inside the loaded tree.
    pub tokens: TokenUsage,
    /// Orphan tokens present in `<root>/usage.jsonl` whose `origin_session_id`
    /// is absent from the loaded tree (e.g. cleaned-up failed child sessions).
    /// Populated when exporting from root with `include_subagents = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattributed_tokens: Option<TokenUsage>,
    /// `cache_read / (input + cache_read + cache_creation)` across `tokens`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_hit_ratio: Option<f64>,
}

/// Complete, normalized trace graph for one session tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceGraph {
    /// Deterministic 32-char lowercase hex (16-byte OTel TraceId, guaranteed non-zero).
    pub trace_id: String,
    pub root_session_id: String,
    pub root_span_id: String,
    pub spans: Vec<TraceSpan>,
    pub summary: TraceSummary,
}

/// Compute `cache_read / (input + cache_read + cache_creation)` when denominator > 0.
pub(crate) fn compute_cache_hit_ratio(tokens: &TokenUsage) -> Option<f64> {
    let denom = tokens
        .input_tokens
        .saturating_add(tokens.cache_read_tokens)
        .saturating_add(tokens.cache_creation_tokens);
    if denom == 0 {
        None
    } else {
        Some(tokens.cache_read_tokens as f64 / denom as f64)
    }
}

/// Deterministically derive a non-zero 16-byte (32-hex) OTel TraceId via SHA-256.
pub(crate) fn derive_trace_id(root_session_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"mink-trace-id:");
    hasher.update(root_session_id.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    if bytes.iter().all(|&b| b == 0) {
        bytes[15] = 1;
    }
    encode_hex(&bytes)
}

/// Deterministically derive a non-zero 8-byte (16-hex) OTel SpanId via SHA-256.
pub(crate) fn derive_span_id(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"mink-span-id:");
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    if bytes.iter().all(|&b| b == 0) {
        bytes[7] = 1;
    }
    encode_hex(&bytes)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
