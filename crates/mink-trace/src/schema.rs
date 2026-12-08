//! Canonical attribute keys, operation names, and Content-Security-Policy
//! shared across `mink-trace` exporters and `mink-server` trace endpoints.

/// Content-Security-Policy header/meta directive for self-contained HTML trace exports.
pub const HTML_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none';";

pub const SERVICE_NAME: &str = "service.name";

// OTel / Mink span envelope attributes
pub const MINK_ROOT_SESSION_ID: &str = "mink.root_session_id";
pub const MINK_SPAN_KIND: &str = "mink.span_kind";
pub const MINK_SESSION_ID: &str = "mink.session_id";
pub const MINK_BILLING_TURN_ID: &str = "mink.billing_turn_id";
pub const MINK_TIMING_SOURCE: &str = "mink.timing_source";
pub const MINK_DEPTH: &str = "mink.depth";

// OTel GenAI attributes & operation names
pub const GEN_AI_OPERATION_NAME: &str = "gen_ai.operation.name";
pub const GEN_AI_REQUEST_MODEL: &str = "gen_ai.request.model";
pub const GEN_AI_TOOL_NAME: &str = "gen_ai.tool.name";
pub const GEN_AI_TOOL_CALL_ID: &str = "gen_ai.tool.call.id";
pub const GEN_AI_USAGE_INPUT_TOKENS: &str = "gen_ai.usage.input_tokens";
pub const GEN_AI_USAGE_OUTPUT_TOKENS: &str = "gen_ai.usage.output_tokens";
pub const GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS: &str = "gen_ai.usage.cache_read.input_tokens";
pub const GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS: &str =
    "gen_ai.usage.cache_creation.input_tokens";

pub const OP_INVOKE_AGENT: &str = "invoke_agent";
pub const OP_EXECUTE_TOOL: &str = "execute_tool";
pub const OP_CHAT: &str = "chat";

// Session & SubAgent hierarchy attributes
pub const MINK_SESSION_TITLE: &str = "mink.session.title";
pub const MINK_SUBAGENT_ORIGIN: &str = "mink.subagent.origin";
pub const MINK_SUBAGENT_MODE: &str = "mink.subagent.mode";
pub const MINK_SUBAGENT_LABEL: &str = "mink.subagent.label";
pub const MINK_SUBAGENT_STOP_REASON: &str = "mink.subagent.stop_reason";
pub const MINK_SUBAGENT_INCOMPLETE: &str = "mink.subagent.incomplete";
pub const MINK_PARENT_TURN_ID: &str = "mink.parent_turn_id";
pub const MINK_PARENT_TOOL_USE_ID: &str = "mink.parent_tool_use_id";

// Turn attributes
pub const MINK_TURN_INDEX: &str = "mink.turn_index";
pub const MINK_TURN_INTERNAL: &str = "mink.turn.internal";
pub const MINK_TURN_TOOL_CALL_COUNT: &str = "mink.turn.tool_call_count";
pub const MINK_TURN_TOOL_ERROR_COUNT: &str = "mink.turn.tool_error_count";
pub const MINK_TURN_TOUCHED_FILES: &str = "mink.turn.touched_files";
pub const MINK_TURN_USER_PREVIEW: &str = "mink.turn.user_preview";

// Tool & PTC attributes
pub const MINK_TOOL_EXIT_CODE: &str = "mink.tool.exit_code";
pub const MINK_TOOL_STATUS: &str = "mink.tool.status";
pub const MINK_TOOL_INPUT: &str = "mink.tool.input";
pub const MINK_TOOL_OUTPUT: &str = "mink.tool.output";
pub const MINK_TOOL_INCOMPLETE: &str = "mink.tool.incomplete";
pub const MINK_PTC_PARENT_TOOL_USE_ID: &str = "mink.ptc.parent_tool_use_id";

// LLM request & usage attributes
pub const MINK_REQUEST_ID: &str = "mink.request_id";
pub const MINK_USAGE_KIND: &str = "mink.usage_kind";
pub const MINK_USAGE_STATUS: &str = "mink.usage_status";
pub const MINK_ATTEMPT_COUNT: &str = "mink.attempt_count";
pub const MINK_USAGE_REASON: &str = "mink.usage_reason";
pub const MINK_CACHE_HIT_RATIO: &str = "mink.cache_hit_ratio";

// Compaction & projection attributes
pub const MINK_COMPACTION_TRIGGER: &str = "mink.compaction.trigger";
pub const MINK_COMPACTION_RESULT: &str = "mink.compaction.result";
pub const MINK_PROJECTION_TRIGGER: &str = "mink.projection.trigger";
pub const MINK_PROJECTION_OUTCOME: &str = "mink.projection.outcome";
pub const MINK_PROJECTION_VIEW_GENERATION: &str = "mink.projection.view_generation";
pub const MINK_PROJECTION_BEFORE_TOKENS: &str = "mink.projection.before_tokens";
pub const MINK_PROJECTION_AFTER_TOKENS: &str = "mink.projection.after_tokens";
pub const MINK_PROJECTION_OMITTED_COUNT: &str = "mink.projection.omitted_count";
pub const MINK_PROJECTION_OMITTED_RANGES: &str = "mink.projection.omitted_ranges";
pub const MINK_PROJECTION_CURATOR_SESSION_ID: &str = "mink.projection.curator_session_id";
pub const MINK_PROJECTION_DETAIL: &str = "mink.projection.detail";
