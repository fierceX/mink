use super::*;

use axum::body::Body;
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE};
use mink_trace::{LoadOptions, SpanKind, TraceGraph, TraceSpan};
use std::collections::{HashMap, HashSet};

/// Attributes the web may read. Everything else stays in the trace crate: a new
/// attribute key must be reviewed before it can reach a browser.
const SPAN_META: &[(&str, &str)] = &[
    ("session_id", "mink.session_id"),
    ("model", "gen_ai.request.model"),
    ("tool", "gen_ai.tool.name"),
    ("tool_call_id", "gen_ai.tool.call.id"),
    ("exit_code", "mink.tool.exit_code"),
    ("tool_status", "mink.tool.status"),
    ("cache_hit_rate", "mink.cache_hit_ratio"),
    ("input_tokens", "gen_ai.usage.input_tokens"),
    ("output_tokens", "gen_ai.usage.output_tokens"),
    ("cache_read_tokens", "gen_ai.usage.cache_read.input_tokens"),
    (
        "cache_creation_tokens",
        "gen_ai.usage.cache_creation.input_tokens",
    ),
    ("projection_trigger", "mink.projection.trigger"),
    ("projection_outcome", "mink.projection.outcome"),
    ("view_generation", "mink.projection.view_generation"),
    ("before_tokens", "mink.projection.before_tokens"),
    ("after_tokens", "mink.projection.after_tokens"),
    ("omitted_count", "mink.projection.omitted_count"),
    ("curator_session_id", "mink.projection.curator_session_id"),
    ("subagent_label", "mink.subagent.label"),
    ("subagent_mode", "mink.subagent.mode"),
    ("subagent_origin", "mink.subagent.origin"),
    ("subagent_stop_reason", "mink.subagent.stop_reason"),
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
            return ApiResponse::err(500, "failed to load session trace").into_response();
        }
        Err(error) => {
            eprintln!("trace load task failed for session {id}: {error}");
            return ApiResponse::err(500, "failed to load session trace").into_response();
        }
    };
    match format {
        Format::Json => {
            match tokio::task::spawn_blocking(move || trace_payload(&graph)).await {
                Ok(payload) => ApiResponse::ok(payload).into_response(),
                Err(error) => {
                    eprintln!("trace payload serialization failed for session {id}: {error}");
                    ApiResponse::err(500, "failed to serialize session trace").into_response()
                }
            }
        }
        Format::Html => match tokio::task::spawn_blocking(move || mink_trace::to_html(&graph)).await
        {
            Ok(Ok(html)) => Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "text/html; charset=utf-8")
                .header(
                    CONTENT_SECURITY_POLICY,
                    "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none';",
                )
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
        },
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
    })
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
            input = input.saturating_add(attr_u64(span, "gen_ai.usage.input_tokens"));
            cache_read =
                cache_read.saturating_add(attr_u64(span, "gen_ai.usage.cache_read.input_tokens"));
            cache_creation = cache_creation
                .saturating_add(attr_u64(span, "gen_ai.usage.cache_creation.input_tokens"));
        }
        if span.kind == SpanKind::Compaction
            && span.session_id == turn.session_id
            && span
                .attributes
                .get("mink.projection.outcome")
                .and_then(serde_json::Value::as_str)
                == Some("committed")
        {
            let generation = attr_u64(span, "mink.projection.view_generation");
            let before = attr_u64(span, "mink.projection.before_tokens");
            let after = attr_u64(span, "mink.projection.after_tokens");
            if projection.is_none_or(|(seen, _, _)| generation >= seen) {
                projection = Some((generation, before, after));
            }
        }
    }
    let denominator = input
        .saturating_add(cache_read)
        .saturating_add(cache_creation);
    let cache_hit_rate = (denominator > 0).then(|| cache_read as f64 / denominator as f64);
    let projection_delta_pct = projection
        .filter(|(_, before, _)| *before > 0)
        .map(|(_, before, after)| (after as f64 - before as f64) / before as f64 * 100.0);

    json!({
        // The crate's `mink.turn_index` is zero-based; the workbench numbers turns from 1.
        "turn_index": attrs.get("mink.turn_index").and_then(serde_json::Value::as_u64).unwrap_or(0) + 1,
        "prompt_preview": attrs.get("mink.turn.user_preview").and_then(serde_json::Value::as_str).unwrap_or_default(),
        "duration_ms": turn.end_ms.saturating_sub(turn.start_ms),
        "status": turn.status.as_str(),
        "internal": attrs.get("mink.turn.internal").and_then(serde_json::Value::as_bool).unwrap_or(false),
        "tool_calls": attrs.get("mink.turn.tool_call_count").and_then(serde_json::Value::as_u64).unwrap_or(0),
        "tool_errors": attrs.get("mink.turn.tool_error_count").and_then(serde_json::Value::as_u64).unwrap_or(0),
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
