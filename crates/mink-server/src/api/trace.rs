use super::*;

use axum::body::Body;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE};
use mink::runtime::session::projection_outcome;
use mink_trace::schema::{
    GEN_AI_OPERATION_NAME, GEN_AI_REQUEST_MODEL, GEN_AI_TOOL_CALL_ID, GEN_AI_TOOL_NAME,
    GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS, GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS,
    GEN_AI_USAGE_INPUT_TOKENS, GEN_AI_USAGE_OUTPUT_TOKENS, HTML_CSP, MINK_CACHE_HIT_RATIO,
    MINK_COMPACTION_TRIGGER, MINK_PARENT_TOOL_USE_ID, MINK_PARENT_TURN_ID,
    MINK_PROJECTION_AFTER_TOKENS, MINK_PROJECTION_BEFORE_TOKENS,
    MINK_PROJECTION_CURATOR_SESSION_ID, MINK_PROJECTION_OMITTED_COUNT, MINK_PROJECTION_OUTCOME,
    MINK_PROJECTION_TRIGGER, MINK_PROJECTION_VIEW_GENERATION, MINK_SESSION_ID, MINK_SESSION_TITLE,
    MINK_SUBAGENT_INCOMPLETE, MINK_SUBAGENT_LABEL, MINK_SUBAGENT_MODE, MINK_SUBAGENT_ORIGIN,
    MINK_SUBAGENT_STOP_REASON, MINK_TOOL_EXIT_CODE, MINK_TOOL_STATUS, MINK_TURN_INDEX,
    MINK_TURN_INTERNAL, MINK_TURN_TOOL_CALL_COUNT, MINK_TURN_TOOL_ERROR_COUNT,
    MINK_TURN_TOUCHED_FILES, MINK_TURN_USER_PREVIEW,
};
use mink_trace::{LoadOptions, SpanKind, TraceGraph, TraceSpan};
use std::collections::{HashMap, HashSet};

/// Attributes the web may read. Everything else stays in the trace crate: a new
/// attribute key must be reviewed before it can reach a browser.
const SPAN_META: &[(&str, &str)] = &[
    ("session_id", MINK_SESSION_ID),
    ("model", GEN_AI_REQUEST_MODEL),
    ("tool", GEN_AI_TOOL_NAME),
    ("tool_call_id", GEN_AI_TOOL_CALL_ID),
    ("exit_code", MINK_TOOL_EXIT_CODE),
    ("tool_status", MINK_TOOL_STATUS),
    ("cache_hit_rate", MINK_CACHE_HIT_RATIO),
    ("input_tokens", GEN_AI_USAGE_INPUT_TOKENS),
    ("output_tokens", GEN_AI_USAGE_OUTPUT_TOKENS),
    ("cache_read_tokens", GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS),
    (
        "cache_creation_tokens",
        GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS,
    ),
    ("projection_trigger", MINK_PROJECTION_TRIGGER),
    ("projection_outcome", MINK_PROJECTION_OUTCOME),
    ("view_generation", MINK_PROJECTION_VIEW_GENERATION),
    ("before_tokens", MINK_PROJECTION_BEFORE_TOKENS),
    ("after_tokens", MINK_PROJECTION_AFTER_TOKENS),
    ("omitted_count", MINK_PROJECTION_OMITTED_COUNT),
    ("curator_session_id", MINK_PROJECTION_CURATOR_SESSION_ID),
    ("subagent_label", MINK_SUBAGENT_LABEL),
    ("subagent_mode", MINK_SUBAGENT_MODE),
    ("subagent_origin", MINK_SUBAGENT_ORIGIN),
    ("subagent_stop_reason", MINK_SUBAGENT_STOP_REASON),
    ("subagent_incomplete", MINK_SUBAGENT_INCOMPLETE),
];

#[derive(Deserialize)]
pub(super) struct TraceQuery {
    project: Option<String>,
    #[serde(default)]
    format: Option<String>,
}

enum Format {
    Json,
    Html,
}

/// Short, browser-safe summary of a failed trace load.
///
/// The full chain still goes to stderr. The response keeps the error class and
/// leaf file names while replacing absolute directories with `<path>`, so a
/// future failure can be triaged without exposing the host layout.
fn trace_error_summary(error: &anyhow::Error) -> String {
    let mut summary = redact_absolute_paths(&format!("{error:#}"));
    const MAX_CHARS: usize = 240;
    if summary.chars().count() > MAX_CHARS {
        summary = summary.chars().take(MAX_CHARS - 1).collect();
        summary.push('…');
    }
    summary
}

fn redact_absolute_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = absolute_path_start(rest) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let bytes = tail.as_bytes();
        let drive_prefix = bytes.first().is_some_and(|byte| byte.is_ascii_alphabetic())
            && bytes.get(1) == Some(&b':')
            && matches!(bytes.get(2), Some(b'\\' | b'/'));
        // Skip the drive colon so it is not mistaken for the error separator.
        let search_from = if drive_prefix { 2 } else { 0 };
        let end = tail[search_from..]
            .find(|ch: char| {
                ch.is_whitespace() || matches!(ch, '(' | ')' | '\'' | '"' | ',' | ';' | ':')
            })
            .map(|offset| search_from + offset)
            .unwrap_or(tail.len());
        out.push_str(&redact_path(&tail[..end]));
        rest = &tail[end..];
    }
    out
}

fn absolute_path_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut previous = None;
    for (index, ch) in text.char_indices() {
        let boundary = previous.is_none_or(|previous: char| {
            previous.is_whitespace() || matches!(previous, '(' | '[' | '{' | '=' | ':')
        });
        if boundary {
            if ch == '/' {
                return Some(index);
            }
            if ch.is_ascii_alphabetic()
                && bytes.get(index + 1) == Some(&b':')
                && matches!(bytes.get(index + 2), Some(b'\\' | b'/'))
            {
                return Some(index);
            }
        }
        previous = Some(ch);
    }
    None
}

fn redact_path(path: &str) -> String {
    let leaf = path
        .rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or("");
    if leaf.is_empty() {
        "<path>".to_string()
    } else {
        format!("<path>/{leaf}")
    }
}

/// Read-only trace of one session tree.
///
/// The trace crate assembles the graph from the persisted session directory; the
/// response is a web-facing projection of [`TraceGraph`], so the browser never
/// has to know the crate's model. Tool input/output stays out of the payload.
pub(super) async fn get_trace(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<TraceQuery>,
) -> Response {
    let format = match query.format.as_deref() {
        None | Some("json") => Format::Json,
        Some("html") => Format::Html,
        Some(other) => {
            return ApiResponse::err(400, format!("unknown trace format {other}")).into_response();
        }
    };
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(response) => return response.into_response(),
    };
    // Reading a session tree is blocking file work: keep it off the async runtime.
    let loaded = tokio::task::spawn_blocking(move || {
        mink_trace::load_trace(
            &dir,
            &LoadOptions {
                include_subagents: true,
                // Tool input and output can carry secrets; the web never gets it.
                include_tool_io: false,
            },
        )
    })
    .await;
    let graph = match loaded {
        Ok(Ok(graph)) => graph,
        Ok(Err(error)) => {
            eprintln!("trace load failed for session {id}: {error:#}");
            return ApiResponse::err(
                500,
                format!(
                    "failed to load session trace: {}",
                    trace_error_summary(&error)
                ),
            )
            .into_response();
        }
        Err(error) => {
            eprintln!("trace load task failed for session {id}: {error}");
            return ApiResponse::err(
                500,
                format!("failed to load session trace: task failed: {error}"),
            )
            .into_response();
        }
    };
    match format {
        Format::Json => match tokio::task::spawn_blocking(move || trace_payload(&graph)).await {
            Ok(payload) => ApiResponse::ok(payload).into_response(),
            Err(error) => {
                eprintln!("trace payload serialization failed for session {id}: {error}");
                ApiResponse::err(500, "failed to serialize session trace").into_response()
            }
        },
        Format::Html => {
            let redacted = redact_graph_for_web_html(&graph);
            match tokio::task::spawn_blocking(move || mink_trace::to_html(&redacted)).await {
                Ok(Ok(html)) => Response::builder()
                    .status(StatusCode::OK)
                    .header(CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(CONTENT_SECURITY_POLICY, HTML_CSP)
                    .header(
                        CONTENT_DISPOSITION,
                        format!(
                            "attachment; filename=\"session-{}-trace.html\"",
                            attachment_token(&id)
                        ),
                    )
                    .body(Body::from(html))
                    .unwrap(),
                Ok(Err(error)) => {
                    eprintln!("trace HTML export failed for session {id}: {error:#}");
                    ApiResponse::err(500, "failed to export session trace").into_response()
                }
                Err(error) => {
                    eprintln!("trace HTML export task failed for session {id}: {error}");
                    ApiResponse::err(500, "failed to export session trace").into_response()
                }
            }
        }
    }
}

/// A session id is a path segment, not a header value: keep only what is safe
/// in a `Content-Disposition` filename.
fn attachment_token(id: &str) -> String {
    let token: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(64)
        .collect();
    if token.is_empty() {
        "session".to_string()
    } else {
        token
    }
}

fn trace_payload(graph: &TraceGraph) -> serde_json::Value {
    let root = graph.root_session_id.as_str();
    let mut children: HashMap<&str, Vec<&TraceSpan>> = HashMap::new();
    for span in &graph.spans {
        if let Some(parent) = span.parent_span_id.as_deref() {
            children.entry(parent).or_default().push(span);
        }
    }
    for group in children.values_mut() {
        group.sort_by(|a, b| {
            (a.start_ms, a.span_id.as_str()).cmp(&(b.start_ms, b.span_id.as_str()))
        });
    }
    // Only the conversation's own turns are listed; a sub-agent's turns stay
    // inside the span tree of the turn that launched it.
    let turns: Vec<serde_json::Value> = graph
        .spans
        .iter()
        .filter(|span| span.kind == SpanKind::Turn && span.session_id == root)
        .map(|turn| turn_payload(turn, &children))
        .collect();
    let root_span = graph
        .spans
        .iter()
        .find(|span| span.span_id == graph.root_span_id);
    let session_spans: Vec<serde_json::Value> = match root_span {
        Some(session_root) => children
            .get(session_root.span_id.as_str())
            .into_iter()
            .flat_map(|direct| direct.iter())
            .filter(|span| span.kind != SpanKind::Turn)
            .flat_map(|span| collect_span_tree(span, &children))
            .map(|(span, depth)| span_payload(span, session_root, depth))
            .collect(),
        None => Vec::new(),
    };
    let summary = &graph.summary;
    json!({
        "session_id": graph.root_session_id,
        "summary": {
            "duration_ms": summary.total_duration_ms,
            "sessions": summary.session_count,
            "turns": summary.turn_count,
            "llm_calls": summary.llm_request_count,
            "tool_calls": summary.tool_call_count,
            "ptc_calls": summary.ptc_call_count,
            "compactions": summary.compaction_count,
            "subagents": summary.subagent_count,
            "errors": summary.error_count,
            "estimated_spans": summary.estimated_span_count,
            "input_tokens": summary.tokens.input_tokens,
            "cache_read_tokens": summary.tokens.cache_read_tokens,
            "cache_creation_tokens": summary.tokens.cache_creation_tokens,
            "output_tokens": summary.tokens.output_tokens,
            // `null` when the denominator is zero; the web shows an em dash.
            "cache_hit_rate": summary.cache_hit_ratio,
        },
        "turns": turns,
        "session_spans": session_spans,
    })
}

fn collect_span_tree<'a>(
    root: &'a TraceSpan,
    children: &HashMap<&'a str, Vec<&'a TraceSpan>>,
) -> Vec<(&'a TraceSpan, u32)> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![(root, 0u32)];
    while let Some((span, depth)) = stack.pop() {
        if !visited.insert(span.span_id.as_str()) {
            continue;
        }
        out.push((span, depth));
        if let Some(nested) = children.get(span.span_id.as_str()) {
            stack.extend(nested.iter().rev().map(|s| (*s, depth.saturating_add(1))));
        }
    }
    out
}

fn is_web_html_allowed_attr(key: &str) -> bool {
    SPAN_META.iter().any(|(_, attr)| *attr == key)
        || matches!(
            key,
            GEN_AI_OPERATION_NAME
                | MINK_SESSION_TITLE
                | MINK_TURN_INDEX
                | MINK_TURN_INTERNAL
                | MINK_TURN_TOOL_CALL_COUNT
                | MINK_TURN_TOOL_ERROR_COUNT
                | MINK_TURN_TOUCHED_FILES
                | MINK_TURN_USER_PREVIEW
                | MINK_COMPACTION_TRIGGER
                | MINK_SUBAGENT_INCOMPLETE
                | MINK_PARENT_TURN_ID
                | MINK_PARENT_TOOL_USE_ID
        )
}

fn redact_graph_for_web_html(graph: &TraceGraph) -> TraceGraph {
    let mut out = graph.clone();
    for span in &mut out.spans {
        span.attributes.retain(|k, _| is_web_html_allowed_attr(k));
    }
    out
}

fn turn_payload(turn: &TraceSpan, children: &HashMap<&str, Vec<&TraceSpan>>) -> serde_json::Value {
    let attrs = &turn.attributes;
    let mut descendants: Vec<(&TraceSpan, u32)> = Vec::new();
    let mut visited = HashSet::new();
    visited.insert(turn.span_id.as_str());
    let mut stack: Vec<(&TraceSpan, u32)> = children
        .get(turn.span_id.as_str())
        .map(|spans| spans.iter().rev().map(|s| (*s, 0)).collect())
        .unwrap_or_default();
    while let Some((span, nesting_depth)) = stack.pop() {
        if !visited.insert(span.span_id.as_str()) {
            continue;
        }
        descendants.push((span, nesting_depth));
        if let Some(nested) = children.get(span.span_id.as_str()) {
            stack.extend(
                nested
                    .iter()
                    .rev()
                    .map(|s| (*s, nesting_depth.saturating_add(1))),
            );
        }
    }

    let mut input = 0u64;
    let mut cache_read = 0u64;
    let mut cache_creation = 0u64;
    // The newest committed projection is the one the reader's view reflects.
    let mut projection: Option<(u64, u64, u64)> = None;
    for &(span, _) in &descendants {
        if span.kind == SpanKind::LlmRequest {
            input = input.saturating_add(attr_u64(span, GEN_AI_USAGE_INPUT_TOKENS));
            cache_read =
                cache_read.saturating_add(attr_u64(span, GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS));
            cache_creation = cache_creation
                .saturating_add(attr_u64(span, GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS));
        }
        if span.kind == SpanKind::Compaction
            && span.session_id == turn.session_id
            && span
                .attributes
                .get(MINK_PROJECTION_OUTCOME)
                .and_then(serde_json::Value::as_str)
                == Some(projection_outcome::COMMITTED)
        {
            let generation = attr_u64(span, MINK_PROJECTION_VIEW_GENERATION);
            let before = attr_u64(span, MINK_PROJECTION_BEFORE_TOKENS);
            let after = attr_u64(span, MINK_PROJECTION_AFTER_TOKENS);
            if projection.is_none_or(|(seen, _, _)| generation >= seen) {
                projection = Some((generation, before, after));
            }
        }
    }
    let denominator = input
        .saturating_add(cache_read)
        .saturating_add(cache_creation);
    let cache_hit_rate = (denominator > 0).then_some(cache_read as f64 / denominator as f64);
    let projection_delta_pct = projection
        .filter(|(_, before, _)| *before > 0)
        .map(|(_, before, after)| (after as f64 - before as f64) / before as f64 * 100.0);

    json!({
        // The crate's `mink.turn_index` is zero-based; the workbench numbers turns from 1.
        "turn_index": attrs.get(MINK_TURN_INDEX).and_then(serde_json::Value::as_u64).unwrap_or(0) + 1,
        "prompt_preview": attrs.get(MINK_TURN_USER_PREVIEW).and_then(serde_json::Value::as_str).unwrap_or_default(),
        "duration_ms": turn.end_ms.saturating_sub(turn.start_ms),
        "status": turn.status.as_str(),
        "internal": attrs.get(MINK_TURN_INTERNAL).and_then(serde_json::Value::as_bool).unwrap_or(false),
        "tool_calls": attrs.get(MINK_TURN_TOOL_CALL_COUNT).and_then(serde_json::Value::as_u64).unwrap_or(0),
        "tool_errors": attrs.get(MINK_TURN_TOOL_ERROR_COUNT).and_then(serde_json::Value::as_u64).unwrap_or(0),
        "cache_hit_rate": cache_hit_rate,
        "projection_generation": projection.map(|(generation, _, _)| generation),
        "projection_delta_pct": projection_delta_pct,
        "spans": descendants.iter().map(|&(span, nesting_depth)| span_payload(span, turn, nesting_depth)).collect::<Vec<_>>(),
    })
}

fn span_payload(span: &TraceSpan, turn: &TraceSpan, nesting_depth: u32) -> serde_json::Value {
    let duration = span.end_ms.saturating_sub(span.start_ms);
    let turn_duration = turn.end_ms.saturating_sub(turn.start_ms);
    let (start_pct, width_pct) = if turn_duration == 0 {
        (0.0, 0.0)
    } else {
        let start_pct = (span.start_ms.saturating_sub(turn.start_ms) as f64 / turn_duration as f64
            * 100.0)
            .clamp(0.0, 100.0);
        let width_pct =
            (duration as f64 / turn_duration as f64 * 100.0).clamp(0.0, 100.0 - start_pct);
        (start_pct, width_pct)
    };
    json!({
        "id": span.span_id,
        "parent_id": span.parent_span_id,
        "kind": span.kind.as_str(),
        "label": span.name,
        "start_pct": start_pct,
        "width_pct": width_pct,
        "duration_ms": duration,
        "status": span.status.as_str(),
        "depth": nesting_depth,
        // Estimated intervals must stay labelled: the trace crate forbids
        // presenting interpolation as measurement.
        "timing_source": span.timing_source.as_str(),
        "meta": span_meta(span),
    })
}

fn span_meta(span: &TraceSpan) -> serde_json::Value {
    let mut meta = serde_json::Map::new();
    for (key, attribute) in SPAN_META {
        if let Some(value) = span.attributes.get(*attribute) {
            meta.insert((*key).to_string(), value.clone());
        }
    }
    serde_json::Value::Object(meta)
}

fn attr_u64(span: &TraceSpan, key: &str) -> u64 {
    span.attributes
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_summary_redacts_unix_and_windows_absolute_paths() {
        let text = "read /tmp/secret/session.json and C:\\Users\\me\\session.json failed";
        let redacted = redact_absolute_paths(text);
        assert_eq!(
            redacted,
            "read <path>/session.json and <path>/session.json failed"
        );
        assert!(!redacted.contains("secret"));
        assert!(!redacted.contains("Users"));
    }
}
