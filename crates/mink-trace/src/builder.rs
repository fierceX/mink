use crate::model::{
    LoadOptions, SpanKind, SpanStatus, TimingSource, TraceGraph, TraceSpan, TraceSummary,
    compute_cache_hit_ratio, derive_span_id, derive_trace_id,
};
use crate::schema::{
    GEN_AI_OPERATION_NAME, GEN_AI_REQUEST_MODEL, GEN_AI_TOOL_CALL_ID, GEN_AI_TOOL_NAME,
    GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS, GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS,
    GEN_AI_USAGE_INPUT_TOKENS, GEN_AI_USAGE_OUTPUT_TOKENS, MINK_ATTEMPT_COUNT,
    MINK_CACHE_HIT_RATIO, MINK_COMPACTION_RESULT, MINK_COMPACTION_TRIGGER, MINK_PARENT_TOOL_USE_ID,
    MINK_PARENT_TURN_ID, MINK_PROJECTION_AFTER_TOKENS, MINK_PROJECTION_BEFORE_TOKENS,
    MINK_PROJECTION_CURATOR_SESSION_ID, MINK_PROJECTION_DETAIL, MINK_PROJECTION_OMITTED_COUNT,
    MINK_PROJECTION_OMITTED_RANGES, MINK_PROJECTION_OUTCOME, MINK_PROJECTION_TRIGGER,
    MINK_PROJECTION_VIEW_GENERATION, MINK_PTC_PARENT_TOOL_USE_ID, MINK_REQUEST_ID, MINK_SESSION_ID,
    MINK_SESSION_TITLE, MINK_SUBAGENT_INCOMPLETE, MINK_SUBAGENT_LABEL, MINK_SUBAGENT_MODE,
    MINK_SUBAGENT_ORIGIN, MINK_SUBAGENT_STOP_REASON, MINK_TOOL_EXIT_CODE, MINK_TOOL_INCOMPLETE,
    MINK_TOOL_INPUT, MINK_TOOL_OUTPUT, MINK_TOOL_STATUS, MINK_TURN_INDEX, MINK_TURN_INTERNAL,
    MINK_TURN_TOOL_CALL_COUNT, MINK_TURN_TOOL_ERROR_COUNT, MINK_TURN_TOUCHED_FILES,
    MINK_TURN_USER_PREVIEW, MINK_USAGE_KIND, MINK_USAGE_REASON, MINK_USAGE_STATUS, OP_CHAT,
    OP_EXECUTE_TOOL, OP_INVOKE_AGENT,
};
use anyhow::{Context, Result};
use mink::runtime::session::{
    BILLING_OPERATION_ID_PREFIX, MAX_SESSION_TREE_DEPTH, SessionReader, SessionTreeNode,
    TimestampedEvent, TokenUsage, TurnRecord, UsageKind, UsageRecord, UsageStatus,
    compaction_trigger, projection_outcome, subagent_status,
};
use mink::runtime::tools::ToolStatus;
use mink::runtime::{SessionEvent, TurnStatus};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const MAX_TOOL_IO_BYTES: usize = 4096;

/// Load a persisted session directory (and optionally its recursive `subagents/`
/// subtree) into a normalized [`TraceGraph`].
pub fn load_trace(session_dir: &Path, opts: &LoadOptions) -> Result<TraceGraph> {
    let mut tree = SessionReader::new(session_dir)
        .tree()
        .with_context(|| format!("failed to load session tree from {}", session_dir.display()))?;
    if !opts.include_subagents {
        tree.children.clear();
    }

    let mut loaded_session_ids = HashSet::new();
    collect_session_ids(&tree, &mut loaded_session_ids);

    let is_root_session = tree.metadata.subagent.is_none();
    let usage_records = discover_usage_records(session_dir, is_root_session)?;

    let mut usage_by_session: HashMap<String, Vec<UsageRecord>> = HashMap::new();
    let mut unattributed = TokenUsage::default();
    for record in usage_records {
        if loaded_session_ids.contains(&record.origin_session_id) {
            usage_by_session
                .entry(record.origin_session_id.clone())
                .or_default()
                .push(record);
        } else if opts.include_subagents
            && is_root_session
            && let Some(tokens) = &record.tokens
        {
            add_tokens(&mut unattributed, tokens);
        }
    }
    let has_unattributed = unattributed_token_sum(&unattributed) > 0;

    let root_session_id = tree
        .metadata
        .subagent
        .as_ref()
        .and_then(|s| s.root_session_id.clone())
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| tree.session_id.clone());

    let trace_id = derive_trace_id(&root_session_id);
    let mut spans = Vec::new();
    let mut attributed_tokens = TokenUsage::default();

    build_node_spans(
        &tree,
        None,
        0,
        opts,
        &mut usage_by_session,
        &mut attributed_tokens,
        &mut spans,
    )?;

    let root_span_id = spans
        .first()
        .map(|s| s.span_id.clone())
        .unwrap_or_else(|| derive_span_id(&["session", &tree.session_id]));

    finalize_spans(&mut spans)?;
    let summary = build_summary(
        &spans,
        attributed_tokens,
        has_unattributed.then_some(unattributed),
    );

    Ok(TraceGraph {
        trace_id,
        root_session_id,
        root_span_id,
        spans,
        summary,
    })
}

fn collect_session_ids(node: &SessionTreeNode, out: &mut HashSet<String>) {
    out.insert(node.session_id.clone());
    for child in &node.children {
        collect_session_ids(child, out);
    }
}

/// Locate the authoritative `<root>/usage.jsonl`.
///
/// When exporting directly from `<root>/subagents/<sub_id>`, walk upward through
/// `subagents/<id>` pairs up to [`MAX_SESSION_TREE_DEPTH`] levels until finding
/// the nearest ancestor directory carrying `usage.jsonl`.
fn discover_usage_records(session_dir: &Path, is_root_session: bool) -> Result<Vec<UsageRecord>> {
    let resolved_dir = std::fs::canonicalize(session_dir)
        .or_else(|_| std::env::current_dir().map(|cwd| cwd.join(session_dir)))
        .unwrap_or_else(|_| session_dir.to_path_buf());
    let local_usage = resolved_dir.join("usage.jsonl");
    if local_usage.is_file() {
        return SessionReader::new(&resolved_dir).usage_records();
    }
    if is_root_session {
        return SessionReader::new(&resolved_dir).usage_records();
    }
    let mut cursor: PathBuf = resolved_dir;
    for _ in 0..MAX_SESSION_TREE_DEPTH {
        let Some(subagents_dir) = cursor.parent() else {
            break;
        };
        if subagents_dir.file_name().and_then(|n| n.to_str()) != Some("subagents") {
            break;
        }
        let Some(parent_session_dir) = subagents_dir.parent() else {
            break;
        };
        if parent_session_dir.join("usage.jsonl").is_file() {
            return SessionReader::new(parent_session_dir).usage_records();
        }
        cursor = parent_session_dir.to_path_buf();
    }
    Ok(Vec::new())
}

struct ParentAnchors {
    container_span_id: String,
    container_start_ms: u64,
    container_end_ms: u64,
    tool_spans_by_use_id: HashMap<String, Vec<(String, u64, u64)>>,
    turn_spans_by_billing_id: HashMap<String, Vec<TurnInterval>>,
    projection_span_by_curator_id: BTreeMap<String, String>,
}

#[derive(Clone)]
struct TurnInterval {
    span_id: String,
    billing_turn_id: String,
    start_ms: u64,
    end_ms: u64,
}

fn build_node_spans(
    node: &SessionTreeNode,
    parent_anchors: Option<&ParentAnchors>,
    tree_depth: u32,
    opts: &LoadOptions,
    usage_by_session: &mut HashMap<String, Vec<UsageRecord>>,
    attributed_tokens: &mut TokenUsage,
    out_spans: &mut Vec<TraceSpan>,
) -> Result<()> {
    let reader = SessionReader::new(&node.dir);
    let turns = reader.turns()?;
    let mut events = reader.events_timestamped()?;
    for ev in &mut events {
        ev.ts_ms = ev.ts_ms.filter(|&ts| ts > 0);
    }
    let session_usage = usage_by_session
        .remove(&node.session_id)
        .unwrap_or_default();

    let is_child = parent_anchors.is_some();
    let depth = node
        .metadata
        .subagent
        .as_ref()
        .map(|s| s.depth)
        .unwrap_or(tree_depth);

    let (container_kind, container_span_id, container_name, container_parent_id) =
        match parent_anchors {
            None => (
                SpanKind::Session,
                derive_span_id(&["session", &node.session_id]),
                node.metadata
                    .title
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| format!("session:{}", node.session_id)),
                None,
            ),
            Some(anchors) => {
                let sub = node.metadata.subagent.as_ref();
                let parent_id = anchors
                    .projection_span_by_curator_id
                    .get(&node.session_id)
                    .cloned()
                    .or_else(|| {
                        let created = parse_rfc3339_ms(&node.metadata.created_at);
                        sub.and_then(|s| s.parent_tool_use_id.as_deref())
                            .and_then(|id| anchors.tool_spans_by_use_id.get(id))
                            .and_then(|candidates| pick_tool_span_by_use_id(candidates, created))
                    })
                    .or_else(|| {
                        sub.and_then(|s| s.parent_turn_id.as_deref())
                            .and_then(|tid| {
                                let created = parse_rfc3339_ms(&node.metadata.created_at);
                                pick_turn_by_billing_id(
                                    anchors.turn_spans_by_billing_id.get(tid)?,
                                    created,
                                )
                            })
                    })
                    .unwrap_or_else(|| anchors.container_span_id.clone());
                let label = sub
                    .and_then(|s| s.label.clone())
                    .filter(|l| !l.trim().is_empty())
                    .unwrap_or_else(|| node.session_id.clone());
                (
                    SpanKind::SubAgent,
                    derive_span_id(&["subagent", &node.session_id]),
                    format!("SubAgent:{label}"),
                    Some(parent_id),
                )
            }
        };

    let (container_start_ms, container_end_ms, container_timing) = derive_container_bounds(
        &node.metadata.created_at,
        &node.metadata.updated_at,
        &turns,
        &events,
        &session_usage,
        parent_anchors.map(|a| (a.container_start_ms, a.container_end_ms)),
    );

    let container_status = if is_child {
        derive_child_status(&turns, &events)
    } else {
        derive_root_status(&turns)
    };

    let mut container_attrs = BTreeMap::new();
    container_attrs.insert(
        GEN_AI_OPERATION_NAME.into(),
        Value::String(OP_INVOKE_AGENT.into()),
    );
    container_attrs.insert(
        MINK_SESSION_ID.into(),
        Value::String(node.session_id.clone()),
    );
    if let Some(title) = &node.metadata.title {
        container_attrs.insert(MINK_SESSION_TITLE.into(), Value::String(title.clone()));
    }
    if let Some(sub) = &node.metadata.subagent {
        container_attrs.insert(
            MINK_SUBAGENT_ORIGIN.into(),
            Value::String(sub.origin.clone()),
        );
        container_attrs.insert(MINK_SUBAGENT_MODE.into(), Value::String(sub.mode.clone()));
        if let Some(label) = &sub.label {
            container_attrs.insert(MINK_SUBAGENT_LABEL.into(), Value::String(label.clone()));
        }
        if let Some(pt) = &sub.parent_turn_id {
            container_attrs.insert(MINK_PARENT_TURN_ID.into(), Value::String(pt.clone()));
        }
        if let Some(ptu) = &sub.parent_tool_use_id {
            container_attrs.insert(MINK_PARENT_TOOL_USE_ID.into(), Value::String(ptu.clone()));
        }
    }

    out_spans.push(TraceSpan {
        span_id: container_span_id.clone(),
        parent_span_id: container_parent_id,
        session_id: node.session_id.clone(),
        billing_turn_id: None,
        depth,
        kind: container_kind,
        name: container_name,
        start_ms: container_start_ms,
        end_ms: container_end_ms,
        timing_source: container_timing,
        status: container_status,
        attributes: container_attrs,
    });

    // 1. Build Turn spans (from turns.jsonl + any TurnFinal missing from turns.jsonl)
    let turn_intervals = build_turn_spans(
        &node.session_id,
        &container_span_id,
        depth,
        container_start_ms,
        container_end_ms,
        &turns,
        &events,
        &session_usage,
        out_spans,
    );

    let mut turn_spans_by_billing_id: HashMap<String, Vec<TurnInterval>> = HashMap::new();
    for ti in &turn_intervals {
        if !ti.billing_turn_id.is_empty() {
            turn_spans_by_billing_id
                .entry(ti.billing_turn_id.clone())
                .or_default()
                .push(ti.clone());
        }
    }

    // 2. Build ToolCall & PtcCall spans from events.jsonl
    let tool_spans_by_use_id = build_tool_and_ptc_spans(
        &node.session_id,
        &container_span_id,
        depth,
        container_start_ms,
        container_end_ms,
        &turn_intervals,
        &events,
        opts,
        out_spans,
    );

    // 3. Build LlmRequest spans (at-most-once per UsageRecord)
    let compaction_usages = build_llm_request_spans(
        &node.session_id,
        &container_span_id,
        depth,
        container_start_ms,
        container_end_ms,
        &turn_intervals,
        &turn_spans_by_billing_id,
        &session_usage,
        attributed_tokens,
        out_spans,
    );

    // 4. Build Compaction & ContextProjection spans
    let projection_span_by_curator_id = build_compaction_spans(
        &node.session_id,
        &container_span_id,
        depth,
        container_start_ms,
        container_end_ms,
        &turn_intervals,
        &events,
        &compaction_usages,
        out_spans,
    );

    // Annotate child SubAgent statuses from parent's events when child turns/events lacked status.
    let mut catalog_by_id: HashMap<&str, (&str, Option<&str>)> = HashMap::new();
    for ev in &events {
        if let SessionEvent::SubAgent {
            session_id,
            status,
            stop_reason,
            ..
        } = &ev.event
        {
            let entry = catalog_by_id
                .entry(session_id.as_str())
                .or_insert((status.as_str(), None));
            entry.0 = status.as_str();
            if let Some(reason) = stop_reason.as_deref() {
                entry.1 = Some(reason);
            }
        }
    }

    let anchors = ParentAnchors {
        container_span_id,
        container_start_ms,
        container_end_ms,
        tool_spans_by_use_id,
        turn_spans_by_billing_id,
        projection_span_by_curator_id,
    };

    for child in &node.children {
        let child_span_idx = out_spans.len();
        build_node_spans(
            child,
            Some(&anchors),
            depth + 1,
            opts,
            usage_by_session,
            attributed_tokens,
            out_spans,
        )?;
        if let Some(child_span) = out_spans.get_mut(child_span_idx)
            && child_span.kind == SpanKind::SubAgent
            && let Some(&(entry_status, entry_reason)) =
                catalog_by_id.get(child.session_id.as_str())
        {
            if matches!(
                entry_status,
                subagent_status::LAUNCHED | subagent_status::RUNNING
            ) {
                child_span
                    .attributes
                    .insert(MINK_SUBAGENT_INCOMPLETE.into(), Value::Bool(true));
            }
            if child_span.status == SpanStatus::Ok && entry_status != subagent_status::OK {
                child_span.status = map_catalog_status(entry_status);
            }
            if let Some(reason) = entry_reason {
                child_span
                    .attributes
                    .entry(MINK_SUBAGENT_STOP_REASON.into())
                    .or_insert_with(|| Value::String(reason.to_string()));
            }
        }
    }

    Ok(())
}

fn pick_turn_by_billing_id(turns: &[TurnInterval], target_ms: Option<u64>) -> Option<String> {
    if turns.is_empty() {
        return None;
    }
    if turns.len() == 1 || target_ms.is_none() {
        return Some(turns[0].span_id.clone());
    }
    let ts = target_ms.unwrap();
    if let Some(hit) = turns
        .iter()
        .find(|t| ts >= t.start_ms.saturating_sub(50) && ts <= t.end_ms.saturating_add(50))
    {
        return Some(hit.span_id.clone());
    }
    turns
        .iter()
        .min_by_key(|t| {
            let mid = t.start_ms.saturating_add(t.end_ms) / 2;
            mid.abs_diff(ts)
        })
        .map(|t| t.span_id.clone())
}

fn derive_container_bounds(
    created_at: &str,
    updated_at: &str,
    turns: &[TurnRecord],
    events: &[TimestampedEvent],
    usages: &[UsageRecord],
    parent_bounds: Option<(u64, u64)>,
) -> (u64, u64, TimingSource) {
    let created = parse_rfc3339_ms(created_at);
    let updated = parse_rfc3339_ms(updated_at);
    let mut min_obs: Option<u64> = created;
    let mut max_obs: Option<u64> = updated;

    let mut observe = |ts: u64| {
        if ts == 0 {
            return;
        }
        min_obs = Some(min_obs.map_or(ts, |m| m.min(ts)));
        max_obs = Some(max_obs.map_or(ts, |m| m.max(ts)));
    };

    for t in turns {
        if let Some(s) = parse_rfc3339_ms(&t.started_at) {
            observe(s);
            observe(s.saturating_add(t.elapsed_ms));
        }
        if let Some(c) = parse_rfc3339_ms(&t.completed_at) {
            observe(c);
        }
    }
    for ev in events {
        if let Some(ts) = ev.ts_ms {
            observe(ts);
        }
    }
    for u in usages {
        if let Some(c) = parse_rfc3339_ms(&u.completed_at) {
            observe(c);
            if let Some(d) = u.duration_ms {
                observe(c.saturating_sub(d));
            }
        }
    }

    match (min_obs, max_obs) {
        (Some(s), Some(e)) => (s, e.max(s), TimingSource::Observed),
        (Some(s), None) => (s, s, TimingSource::Observed),
        (None, Some(e)) => (e, e, TimingSource::Observed),
        (None, None) => {
            let fallback = parent_bounds.map_or(0, |(ps, _)| ps);
            (fallback, fallback, TimingSource::Estimated)
        }
    }
}

fn derive_root_status(turns: &[TurnRecord]) -> SpanStatus {
    match turns.last().map(|t| t.status) {
        Some(TurnStatus::Interrupted) => SpanStatus::Cancelled,
        Some(TurnStatus::Failed | TurnStatus::MaxTurnsExceeded) => SpanStatus::Error,
        _ => SpanStatus::Ok,
    }
}

fn derive_child_status(turns: &[TurnRecord], events: &[TimestampedEvent]) -> SpanStatus {
    if let Some(last) = turns.last() {
        return map_turn_status(last.status);
    }
    for ev in events.iter().rev() {
        match &ev.event {
            SessionEvent::TurnFinal { status, .. } => return map_catalog_status(status),
            SessionEvent::TurnError { .. } => return SpanStatus::Error,
            SessionEvent::Stop { reason } if reason == "interrupted" => {
                return SpanStatus::Cancelled;
            }
            _ => {}
        }
    }
    SpanStatus::Ok
}

fn map_turn_status(status: TurnStatus) -> SpanStatus {
    match status {
        TurnStatus::Ok => SpanStatus::Ok,
        TurnStatus::Interrupted => SpanStatus::Cancelled,
        TurnStatus::Failed | TurnStatus::MaxTurnsExceeded => SpanStatus::Error,
    }
}

fn map_catalog_status(status: &str) -> SpanStatus {
    match status {
        subagent_status::OK | subagent_status::SUCCEEDED | subagent_status::COMPLETED => {
            SpanStatus::Ok
        }
        subagent_status::CANCELLED
        | subagent_status::INTERRUPTED
        | subagent_status::LAUNCHED
        | subagent_status::RUNNING => SpanStatus::Cancelled,
        _ => SpanStatus::Error,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_turn_spans(
    session_id: &str,
    container_span_id: &str,
    depth: u32,
    container_start_ms: u64,
    container_end_ms: u64,
    turns: &[TurnRecord],
    events: &[TimestampedEvent],
    session_usage: &[UsageRecord],
    out_spans: &mut Vec<TraceSpan>,
) -> Vec<TurnInterval> {
    struct RawTurn {
        billing_turn_id: String,
        start_ms: Option<u64>,
        end_ms: Option<u64>,
        elapsed_ms: u64,
        status: SpanStatus,
        internal: bool,
        tool_call_count: u32,
        tool_error_count: u32,
        touched_files: Vec<String>,
        user_preview: Option<String>,
    }

    let mut raw_turns: Vec<RawTurn> = turns
        .iter()
        .map(|t| {
            let start_ms = parse_rfc3339_ms(&t.started_at);
            let completed_ms = parse_rfc3339_ms(&t.completed_at);
            let end_ms = completed_ms.or_else(|| start_ms.map(|s| s.saturating_add(t.elapsed_ms)));
            RawTurn {
                billing_turn_id: t.billing_turn_id.clone(),
                start_ms,
                end_ms,
                elapsed_ms: t.elapsed_ms,
                status: map_turn_status(t.status),
                internal: t.internal,
                tool_call_count: t.tool_call_count,
                tool_error_count: t.tool_error_count,
                touched_files: t.touched_files.clone(),
                user_preview: first_line_preview(&t.user, 120),
            }
        })
        .collect();

    let mut known_ids: HashSet<String> = raw_turns
        .iter()
        .filter(|t| !t.billing_turn_id.is_empty())
        .map(|t| t.billing_turn_id.clone())
        .collect();
    let mut empty_turn_indices: VecDeque<usize> = raw_turns
        .iter()
        .enumerate()
        .filter_map(|(idx, t)| t.billing_turn_id.is_empty().then_some(idx))
        .collect();

    // Recover TurnFinal metadata for legacy backfilled turns (in-place merge)
    // and collect genuine extra early-failed turns where `turns.jsonl` /
    // `conversation.jsonl` recorded no rows, inserting them chronologically.
    let mut extra_turns: Vec<RawTurn> = Vec::new();
    for ev in events {
        if let SessionEvent::TurnFinal {
            billing_turn_id,
            status,
            tool_call_count,
            tool_error_count,
            elapsed_ms,
            ..
        } = &ev.event
            && !billing_turn_id.is_empty()
            && !known_ids.contains(billing_turn_id)
        {
            known_ids.insert(billing_turn_id.clone());
            if let Some(idx) = empty_turn_indices.pop_front() {
                let rt = &mut raw_turns[idx];
                rt.billing_turn_id = billing_turn_id.clone();
                rt.elapsed_ms = *elapsed_ms;
                rt.status = map_catalog_status(status);
                rt.tool_call_count = *tool_call_count;
                rt.tool_error_count = *tool_error_count;
                if rt.end_ms.is_none()
                    && let Some(e) = ev.ts_ms
                {
                    rt.end_ms = Some(e);
                    if rt.start_ms.is_none() {
                        rt.start_ms = Some(e.saturating_sub(*elapsed_ms));
                    }
                }
            } else {
                let end_ms = ev.ts_ms;
                let start_ms = end_ms.map(|e| e.saturating_sub(*elapsed_ms));
                extra_turns.push(RawTurn {
                    billing_turn_id: billing_turn_id.clone(),
                    start_ms,
                    end_ms,
                    elapsed_ms: *elapsed_ms,
                    status: map_catalog_status(status),
                    internal: false,
                    tool_call_count: *tool_call_count,
                    tool_error_count: *tool_error_count,
                    touched_files: Vec::new(),
                    user_preview: None,
                });
            }
        }
    }
    if !extra_turns.is_empty() {
        extra_turns.sort_by_key(|rt| (rt.start_ms.or(rt.end_ms), rt.end_ms));
        for extra in extra_turns {
            if let Some(extra_ts) = extra.start_ms.or(extra.end_ms)
                && let Some(pos) = raw_turns.iter().position(|rt| {
                    rt.start_ms
                        .or(rt.end_ms)
                        .is_some_and(|existing_ts| existing_ts > extra_ts)
                })
            {
                raw_turns.insert(pos, extra);
            } else {
                raw_turns.push(extra);
            }
        }
    }

    let mut usage_windows: HashMap<&str, (u64, u64)> = HashMap::new();
    for record in session_usage {
        if record.billing_turn_id.is_empty() {
            continue;
        }
        if let Some(completed_ms) = parse_rfc3339_ms(&record.completed_at) {
            usage_windows
                .entry(record.billing_turn_id.as_str())
                .and_modify(|(min_c, max_c)| {
                    *min_c = (*min_c).min(completed_ms);
                    *max_c = (*max_c).max(completed_ms);
                })
                .or_insert((completed_ms, completed_ms));
        }
    }

    let has_anchored_turns = raw_turns.iter().any(|rt| {
        rt.start_ms.is_some()
            || rt.end_ms.is_some()
            || (!rt.billing_turn_id.is_empty()
                && usage_windows.contains_key(rt.billing_turn_id.as_str()))
    });

    let mut intervals = Vec::with_capacity(raw_turns.len());
    let total = raw_turns.len().max(1) as u64;
    let span_window = container_end_ms.saturating_sub(container_start_ms);
    let mut cursor_ms = container_start_ms;

    for (idx, rt) in raw_turns.into_iter().enumerate() {
        let (start_ms, end_ms, timing_source) = match (rt.start_ms, rt.end_ms) {
            (Some(s), Some(e)) => (s, e.max(s), TimingSource::Observed),
            (Some(s), None) => (s, s.saturating_add(rt.elapsed_ms), TimingSource::Observed),
            (None, Some(e)) => (e.saturating_sub(rt.elapsed_ms), e, TimingSource::Estimated),
            (None, None) => {
                if !rt.billing_turn_id.is_empty()
                    && let Some(&(min_c, max_c)) = usage_windows.get(rt.billing_turn_id.as_str())
                {
                    let end_ms = max_c;
                    let start_ms = end_ms.saturating_sub(rt.elapsed_ms).min(min_c);
                    (start_ms, end_ms, TimingSource::Estimated)
                } else {
                    let s = cursor_ms;
                    let step = if rt.elapsed_ms > 0 {
                        rt.elapsed_ms
                    } else if !has_anchored_turns {
                        span_window / total
                    } else {
                        0
                    };
                    let e = s.saturating_add(step);
                    (s, e, TimingSource::Estimated)
                }
            }
        };
        cursor_ms = cursor_ms.max(end_ms);

        let span_id = derive_span_id(&["turn", session_id, &idx.to_string(), &rt.billing_turn_id]);
        let name = if rt.billing_turn_id.is_empty() {
            format!("Turn #{}", idx + 1)
        } else {
            format!("Turn:{}", rt.billing_turn_id)
        };

        let mut attrs = BTreeMap::new();
        attrs.insert(
            GEN_AI_OPERATION_NAME.into(),
            Value::String(OP_INVOKE_AGENT.into()),
        );
        attrs.insert(MINK_TURN_INDEX.into(), Value::from(idx as u64));
        attrs.insert(MINK_TURN_INTERNAL.into(), Value::Bool(rt.internal));
        attrs.insert(
            MINK_TURN_TOOL_CALL_COUNT.into(),
            Value::from(rt.tool_call_count),
        );
        attrs.insert(
            MINK_TURN_TOOL_ERROR_COUNT.into(),
            Value::from(rt.tool_error_count),
        );
        if !rt.touched_files.is_empty() {
            attrs.insert(
                MINK_TURN_TOUCHED_FILES.into(),
                Value::Array(rt.touched_files.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(preview) = rt.user_preview {
            attrs.insert(MINK_TURN_USER_PREVIEW.into(), Value::String(preview));
        }

        let billing_turn_id = (!rt.billing_turn_id.is_empty()).then_some(rt.billing_turn_id);
        out_spans.push(TraceSpan {
            span_id: span_id.clone(),
            parent_span_id: Some(container_span_id.to_string()),
            session_id: session_id.to_string(),
            billing_turn_id: billing_turn_id.clone(),
            depth,
            kind: SpanKind::Turn,
            name,
            start_ms,
            end_ms,
            timing_source,
            status: rt.status,
            attributes: attrs,
        });

        intervals.push(TurnInterval {
            span_id,
            billing_turn_id: billing_turn_id.unwrap_or_default(),
            start_ms,
            end_ms,
        });
    }

    intervals
}

struct PendingToolCall {
    call_token: u64,
    id: String,
    name: String,
    input: Value,
    call_ts_ms: Option<u64>,
    turn_cursor: Option<usize>,
}

struct PendingToolSpan {
    tool_use_id: String,
    span_id: String,
    parent_span_id: String,
    billing_turn_id: Option<String>,
    tool_name: String,
    start_ms: Option<u64>,
    end_ms: Option<u64>,
    timing_source: TimingSource,
    status: SpanStatus,
    attributes: BTreeMap<String, Value>,
    turn_idx: Option<usize>,
}

struct PtcStartRecord {
    call_token: Option<u64>,
    tool_name: String,
    input: Value,
    ts_ms: Option<u64>,
}

struct PendingPtcEntry {
    parent_tool_use_id: String,
    sub_call_id: String,
    call_token: Option<u64>,
    start: Option<PtcStartRecord>,
    end_ev: Option<TimestampedEvent>,
}

fn pick_tool_span_by_use_id(
    candidates: &[(String, u64, u64)],
    anchor_ms: Option<u64>,
) -> Option<String> {
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 {
        return Some(candidates[0].0.clone());
    }
    let Some(ts) = anchor_ms else {
        return Some(candidates[0].0.clone());
    };
    if let Some((span_id, _, _)) = candidates
        .iter()
        .filter(|(_, s, e)| *s <= ts && ts <= *e)
        .min_by_key(|(_, s, e)| e.saturating_sub(*s))
    {
        return Some(span_id.clone());
    }
    candidates
        .iter()
        .min_by_key(|(_, s, e)| if ts < *s { s - ts } else { ts - e })
        .map(|(span_id, _, _)| span_id.clone())
}

fn next_tool_span_id(
    occurrences: &mut HashMap<String, usize>,
    session_id: &str,
    tool_use_id: &str,
) -> String {
    let count = occurrences.entry(tool_use_id.to_string()).or_insert(0);
    let idx = *count;
    *count = count.saturating_add(1);
    if idx == 0 {
        derive_span_id(&["tool", session_id, tool_use_id])
    } else {
        let idx_str = idx.to_string();
        derive_span_id(&["tool", session_id, tool_use_id, &idx_str])
    }
}

#[allow(clippy::too_many_arguments)]
fn build_tool_and_ptc_spans(
    session_id: &str,
    container_span_id: &str,
    depth: u32,
    container_start_ms: u64,
    container_end_ms: u64,
    turns: &[TurnInterval],
    events: &[TimestampedEvent],
    opts: &LoadOptions,
    out_spans: &mut Vec<TraceSpan>,
) -> HashMap<String, Vec<(String, u64, u64)>> {
    let mut pending_calls: HashMap<String, Vec<PendingToolCall>> = HashMap::new();
    let mut next_call_token: u64 = 1;
    let mut tool_spans: Vec<PendingToolSpan> = Vec::new();
    let mut tool_span_by_call_token: HashMap<u64, String> = HashMap::new();
    let mut tool_spans_by_use_id: HashMap<String, Vec<(String, u64, u64)>> = HashMap::new();
    let mut tool_span_occurrences: HashMap<String, usize> = HashMap::new();

    let mut ptc_starts: BTreeMap<(String, String), Vec<PtcStartRecord>> = BTreeMap::new();
    let mut ptc_entries: Vec<PendingPtcEntry> = Vec::new();

    let mut turn_cursor: Option<usize> = if turns.len() == 1 { Some(0) } else { None };
    let mut started_turns_seen: usize = 0;

    for ev in events {
        match &ev.event {
            SessionEvent::RuntimeTurnStarted { .. } | SessionEvent::TurnStart { .. } => {
                if !turns.is_empty() {
                    let idx = started_turns_seen.min(turns.len() - 1);
                    turn_cursor = Some(idx);
                    if matches!(ev.event, SessionEvent::TurnStart { .. }) {
                        started_turns_seen = started_turns_seen.saturating_add(1);
                    }
                }
            }
            SessionEvent::ToolCall {
                id, name, input, ..
            } => {
                let call_token = next_call_token;
                next_call_token = next_call_token.saturating_add(1);
                pending_calls
                    .entry(id.clone())
                    .or_default()
                    .push(PendingToolCall {
                        call_token,
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                        call_ts_ms: ev.ts_ms,
                        turn_cursor,
                    });
            }
            SessionEvent::ToolResult {
                tool_use_id,
                name,
                content,
                status,
                exit_code,
                started_at_ms,
                duration_ms,
                ..
            } => {
                let matched_call = pending_calls.get_mut(tool_use_id).and_then(Vec::pop);
                let call_token = matched_call.as_ref().map(|c| c.call_token);
                let call_ts = matched_call.as_ref().and_then(|c| c.call_ts_ms);
                let result_ts = ev.ts_ms;
                let sanitized_started = started_at_ms.filter(|&ms| ms > 0);
                let (start_ms, end_ms, timing_source) =
                    resolve_tool_timing(sanitized_started, *duration_ms, call_ts, result_ts);

                let anchor_ts = start_ms.or(end_ms).or(call_ts).or(result_ts);
                let fallback_cursor = matched_call
                    .as_ref()
                    .and_then(|c| c.turn_cursor)
                    .or(turn_cursor);
                let turn_idx = match_turn_index(turns, anchor_ts, fallback_cursor);
                let (parent_span_id, billing_turn_id) = match turn_idx {
                    Some(idx) => (
                        turns[idx].span_id.clone(),
                        (!turns[idx].billing_turn_id.is_empty())
                            .then(|| turns[idx].billing_turn_id.clone()),
                    ),
                    None => (container_span_id.to_string(), None),
                };

                let span_id =
                    next_tool_span_id(&mut tool_span_occurrences, session_id, tool_use_id);
                if let Some(tok) = call_token {
                    tool_span_by_call_token.insert(tok, span_id.clone());
                }

                let mut attrs = BTreeMap::new();
                attrs.insert(
                    GEN_AI_OPERATION_NAME.into(),
                    Value::String(OP_EXECUTE_TOOL.into()),
                );
                attrs.insert(GEN_AI_TOOL_NAME.into(), Value::String(name.clone()));
                attrs.insert(
                    GEN_AI_TOOL_CALL_ID.into(),
                    Value::String(tool_use_id.clone()),
                );
                if let Some(code) = exit_code {
                    attrs.insert(MINK_TOOL_EXIT_CODE.into(), Value::from(*code));
                }
                attrs.insert(
                    MINK_TOOL_STATUS.into(),
                    serde_json::to_value(status).unwrap_or(Value::Null),
                );
                if opts.include_tool_io {
                    if let Some(call) = &matched_call {
                        let input_str = serde_json::to_string(&call.input).unwrap_or_default();
                        attrs.insert(
                            MINK_TOOL_INPUT.into(),
                            Value::String(truncate_utf8_bytes(&input_str, MAX_TOOL_IO_BYTES)),
                        );
                    }
                    attrs.insert(
                        MINK_TOOL_OUTPUT.into(),
                        Value::String(truncate_utf8_bytes(content, MAX_TOOL_IO_BYTES)),
                    );
                }

                tool_spans.push(PendingToolSpan {
                    tool_use_id: tool_use_id.clone(),
                    span_id,
                    parent_span_id,
                    billing_turn_id,
                    tool_name: name.clone(),
                    start_ms,
                    end_ms,
                    timing_source,
                    status: map_tool_status(*status),
                    attributes: attrs,
                    turn_idx,
                });
            }
            SessionEvent::PtcDispatchStart {
                parent_tool_use_id,
                sub_call_id,
                tool_name,
                input,
            } => {
                let call_token = pending_calls
                    .get(parent_tool_use_id)
                    .and_then(|stack| stack.last())
                    .map(|c| c.call_token);
                ptc_starts
                    .entry((parent_tool_use_id.clone(), sub_call_id.clone()))
                    .or_default()
                    .push(PtcStartRecord {
                        call_token,
                        tool_name: tool_name.clone(),
                        input: input.clone(),
                        ts_ms: ev.ts_ms,
                    });
            }
            SessionEvent::PtcDispatchEnd {
                parent_tool_use_id,
                sub_call_id,
                ..
            } => {
                let start = ptc_starts
                    .get_mut(&(parent_tool_use_id.clone(), sub_call_id.clone()))
                    .and_then(Vec::pop);
                let end_call_token = pending_calls
                    .get(parent_tool_use_id)
                    .and_then(|stack| stack.last())
                    .map(|c| c.call_token);
                let call_token = start.as_ref().and_then(|s| s.call_token).or(end_call_token);
                ptc_entries.push(PendingPtcEntry {
                    parent_tool_use_id: parent_tool_use_id.clone(),
                    sub_call_id: sub_call_id.clone(),
                    call_token,
                    start,
                    end_ev: Some(ev.clone()),
                });
            }
            _ => {}
        }
    }

    // Any remaining ToolCall without a ToolResult (interrupted/aborted)
    let mut unclosed_calls: Vec<PendingToolCall> = pending_calls.into_values().flatten().collect();
    unclosed_calls.sort_by_key(|c| c.call_token);
    for call in unclosed_calls {
        {
            let turn_idx = match_turn_index(turns, call.call_ts_ms, call.turn_cursor);
            let (parent_span_id, billing_turn_id) = match turn_idx {
                Some(idx) => (
                    turns[idx].span_id.clone(),
                    (!turns[idx].billing_turn_id.is_empty())
                        .then(|| turns[idx].billing_turn_id.clone()),
                ),
                None => (container_span_id.to_string(), None),
            };
            let span_id = next_tool_span_id(&mut tool_span_occurrences, session_id, &call.id);
            tool_span_by_call_token.insert(call.call_token, span_id.clone());
            let mut attrs = BTreeMap::new();
            attrs.insert(
                GEN_AI_OPERATION_NAME.into(),
                Value::String(OP_EXECUTE_TOOL.into()),
            );
            attrs.insert(GEN_AI_TOOL_NAME.into(), Value::String(call.name.clone()));
            attrs.insert(GEN_AI_TOOL_CALL_ID.into(), Value::String(call.id.clone()));
            attrs.insert(MINK_TOOL_INCOMPLETE.into(), Value::Bool(true));
            if opts.include_tool_io {
                let input_str = serde_json::to_string(&call.input).unwrap_or_default();
                attrs.insert(
                    MINK_TOOL_INPUT.into(),
                    Value::String(truncate_utf8_bytes(&input_str, MAX_TOOL_IO_BYTES)),
                );
            }
            tool_spans.push(PendingToolSpan {
                tool_use_id: call.id,
                span_id,
                parent_span_id,
                billing_turn_id,
                tool_name: call.name,
                start_ms: call.call_ts_ms,
                end_ms: call.call_ts_ms,
                timing_source: if call.call_ts_ms.is_some() {
                    TimingSource::Observed
                } else {
                    TimingSource::Estimated
                },
                status: SpanStatus::Cancelled,
                attributes: attrs,
                turn_idx,
            });
        }
    }

    // Resolve estimated intervals for ToolCalls per Turn (or container)
    let mut est_groups: HashMap<Option<usize>, Vec<usize>> = HashMap::new();
    for (idx, ts) in tool_spans.iter().enumerate() {
        if ts.start_ms.is_none() || ts.end_ms.is_none() {
            est_groups.entry(ts.turn_idx).or_default().push(idx);
        }
    }
    for (turn_idx, indices) in est_groups {
        let (win_start, win_end) = match turn_idx {
            Some(idx) => (turns[idx].start_ms, turns[idx].end_ms),
            None => (container_start_ms, container_end_ms),
        };
        let count = indices.len().max(1) as u64;
        let slice = win_end.saturating_sub(win_start) / count;
        for (pos, span_idx) in indices.into_iter().enumerate() {
            let item = &mut tool_spans[span_idx];
            let s = item
                .start_ms
                .unwrap_or_else(|| win_start.saturating_add(slice.saturating_mul(pos as u64)));
            let e = item
                .end_ms
                .unwrap_or_else(|| s.saturating_add(slice))
                .max(s);
            item.start_ms = Some(s);
            item.end_ms = Some(e);
            item.timing_source = TimingSource::Estimated;
        }
    }

    let mut tool_bounds_by_id: HashMap<String, (u64, u64, Option<String>)> = HashMap::new();
    for ts in tool_spans {
        let s = ts.start_ms.unwrap_or(container_start_ms);
        let e = ts.end_ms.unwrap_or(s).max(s);
        tool_bounds_by_id.insert(ts.span_id.clone(), (s, e, ts.billing_turn_id.clone()));
        tool_spans_by_use_id
            .entry(ts.tool_use_id)
            .or_default()
            .push((ts.span_id.clone(), s, e));
        out_spans.push(TraceSpan {
            span_id: ts.span_id,
            parent_span_id: Some(ts.parent_span_id),
            session_id: session_id.to_string(),
            billing_turn_id: ts.billing_turn_id,
            depth,
            kind: SpanKind::ToolCall,
            name: ts.tool_name,
            start_ms: s,
            end_ms: e,
            timing_source: ts.timing_source,
            status: ts.status,
            attributes: ts.attributes,
        });
    }

    // Any dangling PtcDispatchStart without PtcDispatchEnd
    for ((parent_tool_use_id, sub_call_id), starts) in ptc_starts {
        for start in starts {
            let call_token = start.call_token;
            ptc_entries.push(PendingPtcEntry {
                parent_tool_use_id: parent_tool_use_id.clone(),
                sub_call_id: sub_call_id.clone(),
                call_token,
                start: Some(start),
                end_ev: None,
            });
        }
    }

    for (ptc_idx, entry) in ptc_entries.into_iter().enumerate() {
        let PendingPtcEntry {
            parent_tool_use_id,
            sub_call_id,
            call_token,
            start,
            end_ev,
        } = entry;

        let (tool_name, status, exit_code, duration_ms, summary_str, end_ts) = match &end_ev {
            Some(TimestampedEvent {
                ts_ms,
                event:
                    SessionEvent::PtcDispatchEnd {
                        tool_name,
                        status,
                        exit_code,
                        duration_ms,
                        summary,
                        ..
                    },
            }) => (
                tool_name.clone(),
                map_tool_status(*status),
                *exit_code,
                Some(*duration_ms),
                Some(summary.clone()),
                *ts_ms,
            ),
            _ => (
                start
                    .as_ref()
                    .map(|s| s.tool_name.clone())
                    .unwrap_or_else(|| "ptc_call".into()),
                SpanStatus::Cancelled,
                None,
                None,
                None,
                None,
            ),
        };

        let start_ts = start.as_ref().and_then(|s| s.ts_ms);
        let ptc_anchor_ts = start_ts.or(end_ts);
        let parent_tool_span_id = call_token
            .and_then(|tok| tool_span_by_call_token.get(&tok).cloned())
            .or_else(|| {
                tool_spans_by_use_id
                    .get(&parent_tool_use_id)
                    .and_then(|c| pick_tool_span_by_use_id(c, ptc_anchor_ts))
            })
            .unwrap_or_else(|| container_span_id.to_string());
        let (p_start, p_end, billing_turn_id) = tool_bounds_by_id
            .get(&parent_tool_span_id)
            .cloned()
            .unwrap_or((container_start_ms, container_end_ms, None));

        let (s, e, timing_source) = match (start_ts, end_ts, duration_ms) {
            (Some(st), _, Some(dur)) => (st, st.saturating_add(dur), TimingSource::Observed),
            (Some(st), Some(et), None) => (st, et.max(st), TimingSource::Observed),
            (None, Some(et), Some(dur)) => (et.saturating_sub(dur), et, TimingSource::Observed),
            (Some(st), None, None) => (st, st, TimingSource::Observed),
            (None, Some(et), None) => (et, et, TimingSource::Observed),
            (None, None, Some(dur)) => {
                let s = p_start.max(p_end.saturating_sub(dur));
                (s, s.saturating_add(dur), TimingSource::Estimated)
            }
            (None, None, None) => (p_start, p_end, TimingSource::Estimated),
        };

        let mut attrs = BTreeMap::new();
        attrs.insert(
            GEN_AI_OPERATION_NAME.into(),
            Value::String(OP_EXECUTE_TOOL.into()),
        );
        attrs.insert(GEN_AI_TOOL_NAME.into(), Value::String(tool_name.clone()));
        attrs.insert(
            GEN_AI_TOOL_CALL_ID.into(),
            Value::String(sub_call_id.clone()),
        );
        attrs.insert(
            MINK_PTC_PARENT_TOOL_USE_ID.into(),
            Value::String(parent_tool_use_id.clone()),
        );
        if let Some(code) = exit_code {
            attrs.insert(MINK_TOOL_EXIT_CODE.into(), Value::from(code));
        }
        if opts.include_tool_io {
            if let Some(st) = &start {
                let input_str = serde_json::to_string(&st.input).unwrap_or_default();
                attrs.insert(
                    MINK_TOOL_INPUT.into(),
                    Value::String(truncate_utf8_bytes(&input_str, MAX_TOOL_IO_BYTES)),
                );
            }
            if let Some(summary) = summary_str {
                attrs.insert(
                    MINK_TOOL_OUTPUT.into(),
                    Value::String(truncate_utf8_bytes(&summary, MAX_TOOL_IO_BYTES)),
                );
            }
        }

        let span_id = derive_span_id(&[
            "ptc",
            session_id,
            &parent_tool_use_id,
            &sub_call_id,
            &ptc_idx.to_string(),
        ]);
        out_spans.push(TraceSpan {
            span_id,
            parent_span_id: Some(parent_tool_span_id),
            session_id: session_id.to_string(),
            billing_turn_id,
            depth,
            kind: SpanKind::PtcCall,
            name: format!("PTC:{tool_name}"),
            start_ms: s,
            end_ms: e.max(s),
            timing_source,
            status,
            attributes: attrs,
        });
    }

    tool_spans_by_use_id
}

fn resolve_tool_timing(
    started_at_ms: Option<u64>,
    duration_ms: Option<u64>,
    call_ts: Option<u64>,
    result_ts: Option<u64>,
) -> (Option<u64>, Option<u64>, TimingSource) {
    match (started_at_ms, duration_ms, call_ts, result_ts) {
        (Some(s), Some(d), _, _) => (Some(s), Some(s.saturating_add(d)), TimingSource::Observed),
        (Some(s), None, _, Some(r)) => (Some(s), Some(r.max(s)), TimingSource::Observed),
        (Some(s), None, _, None) => (Some(s), Some(s), TimingSource::Observed),
        (None, Some(d), _, Some(r)) => (Some(r.saturating_sub(d)), Some(r), TimingSource::Observed),
        (None, Some(d), Some(c), None) => {
            (Some(c), Some(c.saturating_add(d)), TimingSource::Observed)
        }
        (None, None, Some(c), Some(r)) => (Some(c), Some(r.max(c)), TimingSource::Observed),
        (None, None, Some(c), None) => (Some(c), None, TimingSource::Estimated),
        (None, None, None, Some(r)) => (None, Some(r), TimingSource::Estimated),
        (None, _, None, None) => (None, None, TimingSource::Estimated),
    }
}

fn map_tool_status(status: ToolStatus) -> SpanStatus {
    match status {
        ToolStatus::Succeeded => SpanStatus::Ok,
        ToolStatus::Interrupted => SpanStatus::Cancelled,
        ToolStatus::Failed(_) | ToolStatus::Blocked(_) => SpanStatus::Error,
    }
}

fn match_turn_index(
    turns: &[TurnInterval],
    ts_ms: Option<u64>,
    fallback: Option<usize>,
) -> Option<usize> {
    if turns.is_empty() {
        return None;
    }
    if let Some(ts) = ts_ms {
        let mut best_in_window: Option<(usize, u64)> = None;
        for (idx, t) in turns.iter().enumerate() {
            if ts >= t.start_ms.saturating_sub(50) && ts <= t.end_ms.saturating_add(50) {
                let dur = t.end_ms.saturating_sub(t.start_ms);
                if best_in_window.is_none_or(|(_, best_dur)| dur < best_dur) {
                    best_in_window = Some((idx, dur));
                }
            }
        }
        if let Some((idx, _)) = best_in_window {
            return Some(idx);
        }
    }
    fallback.filter(|&idx| idx < turns.len())
}

#[allow(clippy::too_many_arguments)]
fn build_llm_request_spans(
    session_id: &str,
    container_span_id: &str,
    depth: u32,
    container_start_ms: u64,
    container_end_ms: u64,
    turns: &[TurnInterval],
    turn_spans_by_billing_id: &HashMap<String, Vec<TurnInterval>>,
    usage_records: &[UsageRecord],
    attributed_tokens: &mut TokenUsage,
    out_spans: &mut Vec<TraceSpan>,
) -> Vec<(u64, u64)> {
    let mut compaction_usages = Vec::new();
    let mut prev_boundary_by_parent: HashMap<String, u64> = HashMap::new();

    for (req_idx, record) in usage_records.iter().enumerate() {
        if let Some(tokens) = &record.tokens {
            add_tokens(attributed_tokens, tokens);
        }

        let completed_ms = parse_rfc3339_ms(&record.completed_at);

        // Pick at most one parent Turn (or fallback to container span)
        let matched_turn: Option<&TurnInterval> = if !record.billing_turn_id.is_empty()
            && let Some(candidates) = turn_spans_by_billing_id.get(&record.billing_turn_id)
        {
            pick_turn_interval(candidates, completed_ms)
        } else if turn_spans_by_billing_id.is_empty()
            && !turns.is_empty()
            && !record
                .billing_turn_id
                .starts_with(BILLING_OPERATION_ID_PREFIX)
        {
            // Legacy backfill turns have `billing_turn_id == ""`
            let legacy_turns: Vec<TurnInterval> = turns
                .iter()
                .filter(|t| t.billing_turn_id.is_empty())
                .cloned()
                .collect();
            if !legacy_turns.is_empty() {
                pick_turn_interval_owned(&legacy_turns, completed_ms)
                    .and_then(|id| turns.iter().find(|t| t.span_id == id))
            } else {
                None
            }
        } else {
            None
        };

        let (parent_span_id, p_start, p_end, resolved_billing_turn_id) = match matched_turn {
            Some(t) => (
                t.span_id.clone(),
                t.start_ms,
                t.end_ms,
                (!t.billing_turn_id.is_empty())
                    .then(|| t.billing_turn_id.clone())
                    .or_else(|| {
                        (!record.billing_turn_id.is_empty()).then(|| record.billing_turn_id.clone())
                    }),
            ),
            None => (
                container_span_id.to_string(),
                container_start_ms,
                container_end_ms,
                (!record.billing_turn_id.is_empty()).then(|| record.billing_turn_id.clone()),
            ),
        };

        let prev_end_opt = prev_boundary_by_parent.get(&parent_span_id).copied();
        let prev_end = prev_end_opt.unwrap_or(p_start);

        let (start_ms, end_ms, timing_source) = match (completed_ms, record.duration_ms) {
            (Some(c), Some(d)) => (c.saturating_sub(d), c, TimingSource::Observed),
            (Some(c), None) => {
                let s = if matched_turn.is_some() {
                    match prev_end_opt {
                        None => p_start.min(c),
                        Some(prev) => prev.max(p_start).min(c),
                    }
                } else {
                    c
                };
                (s, c, TimingSource::Estimated)
            }
            (None, Some(d)) => {
                let s = prev_end.max(p_start);
                (s, s.saturating_add(d), TimingSource::Estimated)
            }
            (None, None) => (prev_end, p_end.max(prev_end), TimingSource::Estimated),
        };
        prev_boundary_by_parent.insert(
            parent_span_id.clone(),
            prev_end_opt.map_or(end_ms, |prev| prev.max(end_ms)),
        );

        if record.kind == UsageKind::Compaction && record.duration_ms.is_some() {
            compaction_usages.push((end_ms, record.duration_ms.unwrap_or(0)));
        }

        let status = match record.status {
            UsageStatus::Reported => SpanStatus::Ok,
            UsageStatus::Unreported => {
                let is_cancel = record.reason.as_deref().is_some_and(|r| {
                    let lower = r.to_ascii_lowercase();
                    lower.contains("cancel") || lower.contains("interrupt")
                });
                if is_cancel {
                    SpanStatus::Cancelled
                } else {
                    SpanStatus::Error
                }
            }
        };

        let mut attrs = BTreeMap::new();
        attrs.insert(GEN_AI_OPERATION_NAME.into(), Value::String(OP_CHAT.into()));
        attrs.insert(
            GEN_AI_REQUEST_MODEL.into(),
            Value::String(record.model.clone()),
        );
        attrs.insert(
            MINK_REQUEST_ID.into(),
            Value::String(record.request_id.clone()),
        );
        attrs.insert(
            MINK_USAGE_KIND.into(),
            Value::String(usage_kind_str(record.kind).into()),
        );
        attrs.insert(
            MINK_USAGE_STATUS.into(),
            Value::String(usage_status_str(record.status).into()),
        );
        attrs.insert(MINK_ATTEMPT_COUNT.into(), Value::from(record.attempt_count));
        if let Some(reason) = &record.reason {
            attrs.insert(MINK_USAGE_REASON.into(), Value::String(reason.clone()));
        }
        if let Some(tokens) = &record.tokens {
            attrs.insert(
                GEN_AI_USAGE_INPUT_TOKENS.into(),
                Value::from(tokens.input_tokens),
            );
            attrs.insert(
                GEN_AI_USAGE_OUTPUT_TOKENS.into(),
                Value::from(tokens.output_tokens),
            );
            attrs.insert(
                GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS.into(),
                Value::from(tokens.cache_read_tokens),
            );
            attrs.insert(
                GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS.into(),
                Value::from(tokens.cache_creation_tokens),
            );
            if let Some(ratio) = compute_cache_hit_ratio(tokens) {
                attrs.insert(MINK_CACHE_HIT_RATIO.into(), Value::from(ratio));
            }
        }

        let span_id =
            derive_span_id(&["llm", session_id, &record.request_id, &req_idx.to_string()]);

        out_spans.push(TraceSpan {
            span_id,
            parent_span_id: Some(parent_span_id),
            session_id: session_id.to_string(),
            billing_turn_id: resolved_billing_turn_id,
            depth,
            kind: SpanKind::LlmRequest,
            name: format!("LLM:{}", record.model),
            start_ms,
            end_ms: end_ms.max(start_ms),
            timing_source,
            status,
            attributes: attrs,
        });
    }

    compaction_usages
}

fn pick_turn_interval(
    candidates: &[TurnInterval],
    target_ms: Option<u64>,
) -> Option<&TurnInterval> {
    if candidates.is_empty() {
        return None;
    }
    if candidates.len() == 1 || target_ms.is_none() {
        return Some(&candidates[0]);
    }
    let ts = target_ms.unwrap();
    if let Some(hit) = candidates
        .iter()
        .find(|t| ts >= t.start_ms.saturating_sub(50) && ts <= t.end_ms.saturating_add(50))
    {
        return Some(hit);
    }
    candidates.iter().min_by_key(|t| {
        let mid = t.start_ms.saturating_add(t.end_ms) / 2;
        mid.abs_diff(ts)
    })
}

fn pick_turn_interval_owned(candidates: &[TurnInterval], target_ms: Option<u64>) -> Option<String> {
    pick_turn_interval(candidates, target_ms).map(|t| t.span_id.clone())
}

#[allow(clippy::too_many_arguments)]
fn build_compaction_spans(
    session_id: &str,
    container_span_id: &str,
    depth: u32,
    container_start_ms: u64,
    container_end_ms: u64,
    turns: &[TurnInterval],
    events: &[TimestampedEvent],
    compaction_usages: &[(u64, u64)],
    out_spans: &mut Vec<TraceSpan>,
) -> BTreeMap<String, String> {
    let mut last_check_ts: Option<u64> = None;
    let mut compact_idx: usize = 0;
    let mut projection_idx: usize = 0;
    let mut consumed_usages = vec![false; compaction_usages.len()];
    let mut projection_span_by_curator_id = BTreeMap::new();

    for ev in events {
        match &ev.event {
            SessionEvent::TurnStart { .. } | SessionEvent::RuntimeTurnStarted { .. } => {
                last_check_ts = None;
            }
            SessionEvent::CompactionCheck { .. } => {
                last_check_ts = ev.ts_ms;
            }
            SessionEvent::Compact {
                trigger, result, ..
            } => {
                let compact_ts = ev.ts_ms;
                let matched_turn = if compaction_trigger::is_session_scoped(trigger) {
                    None
                } else {
                    match_turn_index(turns, compact_ts, None)
                };
                let (parent_span_id, billing_turn_id, p_start, p_end) = match matched_turn {
                    Some(idx) => (
                        turns[idx].span_id.clone(),
                        (!turns[idx].billing_turn_id.is_empty())
                            .then(|| turns[idx].billing_turn_id.clone()),
                        turns[idx].start_ms,
                        turns[idx].end_ms,
                    ),
                    None => (
                        container_span_id.to_string(),
                        None,
                        container_start_ms,
                        container_end_ms,
                    ),
                };

                let is_skipped = result.starts_with("skipped:");
                let (start_ms, end_ms, timing_source) = if let Some(ts) = compact_ts {
                    if is_skipped {
                        (ts, ts, TimingSource::Observed)
                    } else if let Some((usage_idx, &(_, dur))) = compaction_usages
                        .iter()
                        .enumerate()
                        .filter(|(idx, (completed, _))| {
                            !consumed_usages[*idx] && completed.abs_diff(ts) <= 5_000
                        })
                        .min_by_key(|(_, (completed, _))| completed.abs_diff(ts))
                    {
                        consumed_usages[usage_idx] = true;
                        (ts.saturating_sub(dur), ts, TimingSource::Observed)
                    } else if let Some(chk) = last_check_ts
                        && chk <= ts
                        && ts.saturating_sub(chk) <= 60_000
                    {
                        (chk, ts, TimingSource::Estimated)
                    } else {
                        (ts, ts, TimingSource::Observed)
                    }
                } else {
                    let mid = p_start.saturating_add(p_end) / 2;
                    (mid, mid, TimingSource::Estimated)
                };
                last_check_ts = None;

                let status = if result.starts_with("failed:") {
                    SpanStatus::Error
                } else {
                    SpanStatus::Ok
                };

                let mut attrs = BTreeMap::new();
                attrs.insert(
                    GEN_AI_OPERATION_NAME.into(),
                    Value::String(OP_INVOKE_AGENT.into()),
                );
                attrs.insert(
                    MINK_COMPACTION_TRIGGER.into(),
                    Value::String(trigger.clone()),
                );
                attrs.insert(
                    MINK_COMPACTION_RESULT.into(),
                    Value::String(truncate_utf8_bytes(result, MAX_TOOL_IO_BYTES)),
                );

                let span_id =
                    derive_span_id(&["compact", session_id, &compact_idx.to_string(), trigger]);
                compact_idx = compact_idx.saturating_add(1);

                out_spans.push(TraceSpan {
                    span_id,
                    parent_span_id: Some(parent_span_id),
                    session_id: session_id.to_string(),
                    billing_turn_id,
                    depth,
                    kind: SpanKind::Compaction,
                    name: format!("Compaction:{trigger}"),
                    start_ms,
                    end_ms: end_ms.max(start_ms),
                    timing_source,
                    status,
                    attributes: attrs,
                });
            }
            SessionEvent::ContextProjection {
                trigger,
                outcome,
                view_generation,
                before_tokens,
                after_tokens,
                omitted_ranges,
                curator_session_id,
                duration_ms,
                detail,
            } => {
                last_check_ts = None;
                let matched_turn = match_turn_index(turns, ev.ts_ms, None);
                let (parent_span_id, billing_turn_id, p_start, p_end) = match matched_turn {
                    Some(idx) => (
                        turns[idx].span_id.clone(),
                        (!turns[idx].billing_turn_id.is_empty())
                            .then(|| turns[idx].billing_turn_id.clone()),
                        turns[idx].start_ms,
                        turns[idx].end_ms,
                    ),
                    None => (
                        container_span_id.to_string(),
                        None,
                        container_start_ms,
                        container_end_ms,
                    ),
                };

                let (start_ms, end_ms, timing_source) = if let Some(ts) = ev.ts_ms {
                    (
                        ts.saturating_sub(duration_ms.unwrap_or(0)),
                        ts,
                        TimingSource::Observed,
                    )
                } else {
                    let mid = p_start.saturating_add(p_end) / 2;
                    (mid, mid, TimingSource::Estimated)
                };

                let status = if outcome == projection_outcome::FAILED
                    || outcome == projection_outcome::TIMED_OUT
                {
                    SpanStatus::Error
                } else {
                    SpanStatus::Ok
                };

                let mut attrs = BTreeMap::new();
                attrs.insert(
                    GEN_AI_OPERATION_NAME.into(),
                    Value::String(OP_INVOKE_AGENT.into()),
                );
                attrs.insert(
                    MINK_PROJECTION_TRIGGER.into(),
                    Value::String(trigger.clone()),
                );
                attrs.insert(
                    MINK_PROJECTION_OUTCOME.into(),
                    Value::String(outcome.clone()),
                );
                attrs.insert(
                    MINK_PROJECTION_VIEW_GENERATION.into(),
                    Value::from(*view_generation),
                );
                attrs.insert(
                    MINK_PROJECTION_BEFORE_TOKENS.into(),
                    Value::from(*before_tokens as u64),
                );
                attrs.insert(
                    MINK_PROJECTION_AFTER_TOKENS.into(),
                    Value::from(*after_tokens as u64),
                );
                attrs.insert(
                    MINK_PROJECTION_OMITTED_COUNT.into(),
                    Value::from(omitted_ranges.len() as u64),
                );
                if !omitted_ranges.is_empty() {
                    let spans = omitted_ranges
                        .iter()
                        .map(|[s, e]| format!("[#{s},#{e})"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    attrs.insert(MINK_PROJECTION_OMITTED_RANGES.into(), Value::String(spans));
                }
                if let Some(cid) = curator_session_id {
                    attrs.insert(
                        MINK_PROJECTION_CURATOR_SESSION_ID.into(),
                        Value::String(cid.clone()),
                    );
                }
                if let Some(d) = detail {
                    attrs.insert(
                        MINK_PROJECTION_DETAIL.into(),
                        Value::String(truncate_utf8_bytes(d, MAX_TOOL_IO_BYTES)),
                    );
                }

                let span_id = derive_span_id(&[
                    "projection",
                    session_id,
                    &projection_idx.to_string(),
                    trigger,
                ]);
                projection_idx = projection_idx.saturating_add(1);

                if let Some(cid) = curator_session_id {
                    projection_span_by_curator_id.insert(cid.clone(), span_id.clone());
                }

                out_spans.push(TraceSpan {
                    span_id,
                    parent_span_id: Some(parent_span_id),
                    session_id: session_id.to_string(),
                    billing_turn_id,
                    depth,
                    kind: SpanKind::Compaction,
                    name: format!("ContextProjection:{trigger}"),
                    start_ms,
                    end_ms: end_ms.max(start_ms),
                    timing_source,
                    status,
                    attributes: attrs,
                });
            }
            _ => {}
        }
    }

    projection_span_by_curator_id
}

/// Ensure `end_ms >= start_ms`, expand parent intervals bottom-up so every
/// parent encloses all descendants, and verify zero dangling `parent_span_id`.
fn finalize_spans(spans: &mut [TraceSpan]) -> Result<()> {
    let mut index_by_id: HashMap<String, usize> = HashMap::with_capacity(spans.len());
    for (idx, span) in spans.iter_mut().enumerate() {
        if span.end_ms < span.start_ms {
            span.end_ms = span.start_ms;
        }
        anyhow::ensure!(
            index_by_id.insert(span.span_id.clone(), idx).is_none(),
            "duplicate span_id {}",
            span.span_id
        );
    }

    for span in spans.iter() {
        if let Some(pid) = &span.parent_span_id {
            anyhow::ensure!(
                index_by_id.contains_key(pid),
                "dangling parent_span_id {pid} on span {}",
                span.span_id
            );
        }
    }

    // Verify parent chains are acyclic before fixed-point envelope expansion.
    for start_idx in 0..spans.len() {
        let mut cur = start_idx;
        for _ in 0..=spans.len() {
            let Some(pid) = spans[cur].parent_span_id.as_ref() else {
                break;
            };
            let pidx = index_by_id[pid];
            anyhow::ensure!(
                pidx != start_idx && pidx != cur,
                "cycle detected in span parent chain involving {}",
                spans[start_idx].span_id
            );
            cur = pidx;
        }
        anyhow::ensure!(
            spans[cur].parent_span_id.is_none(),
            "cycle detected in span parent chain involving {}",
            spans[start_idx].span_id
        );
    }

    // Fixed-point envelope expansion up the tree (max depth bounded by tree + span nesting).
    for _ in 0..=spans.len() {
        let mut changed = false;
        for idx in 0..spans.len() {
            let (child_start, child_end, parent_idx) = {
                let s = &spans[idx];
                let pidx = s
                    .parent_span_id
                    .as_ref()
                    .and_then(|pid| index_by_id.get(pid).copied());
                (s.start_ms, s.end_ms, pidx)
            };
            if let Some(pidx) = parent_idx {
                let parent = &mut spans[pidx];
                if child_start < parent.start_ms {
                    parent.start_ms = child_start;
                    changed = true;
                }
                if child_end > parent.end_ms {
                    parent.end_ms = child_end;
                    changed = true;
                }
            }
        }
        if !changed {
            break;
        }
    }

    Ok(())
}

fn build_summary(
    spans: &[TraceSpan],
    tokens: TokenUsage,
    unattributed_tokens: Option<TokenUsage>,
) -> TraceSummary {
    let mut summary = TraceSummary {
        cache_hit_ratio: compute_cache_hit_ratio(&tokens),
        tokens,
        unattributed_tokens,
        ..TraceSummary::default()
    };

    for span in spans {
        match span.kind {
            SpanKind::Session => summary.session_count += 1,
            SpanKind::Turn => summary.turn_count += 1,
            SpanKind::LlmRequest => summary.llm_request_count += 1,
            SpanKind::ToolCall => summary.tool_call_count += 1,
            SpanKind::PtcCall => summary.ptc_call_count += 1,
            SpanKind::Compaction => summary.compaction_count += 1,
            SpanKind::SubAgent => summary.subagent_count += 1,
        }
        if span.status == SpanStatus::Error {
            summary.error_count += 1;
        }
        if span.timing_source == TimingSource::Estimated {
            summary.estimated_span_count += 1;
        }
    }

    if let Some(root) = spans.first() {
        summary.total_duration_ms = root.end_ms.saturating_sub(root.start_ms);
    }

    summary
}

fn unattributed_token_sum(tokens: &TokenUsage) -> u64 {
    tokens
        .input_tokens
        .saturating_add(tokens.output_tokens)
        .saturating_add(tokens.cache_read_tokens)
        .saturating_add(tokens.cache_creation_tokens)
}

fn add_tokens(acc: &mut TokenUsage, other: &TokenUsage) {
    acc.input_tokens = acc.input_tokens.saturating_add(other.input_tokens);
    acc.cache_read_tokens = acc
        .cache_read_tokens
        .saturating_add(other.cache_read_tokens);
    acc.cache_creation_tokens = acc
        .cache_creation_tokens
        .saturating_add(other.cache_creation_tokens);
    acc.output_tokens = acc.output_tokens.saturating_add(other.output_tokens);
}

fn usage_kind_str(kind: UsageKind) -> &'static str {
    match kind {
        UsageKind::Agent => "agent",
        UsageKind::Compaction => "compaction",
        UsageKind::SubAgent => "sub_agent",
    }
}

fn usage_status_str(status: UsageStatus) -> &'static str {
    match status {
        UsageStatus::Reported => "reported",
        UsageStatus::Unreported => "unreported",
    }
}

pub(crate) fn parse_rfc3339_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dt = OffsetDateTime::parse(trimmed, &Rfc3339).ok()?;
    let nanos = dt.unix_timestamp_nanos();
    u64::try_from(nanos / 1_000_000).ok().filter(|&ms| ms > 0)
}

pub(crate) fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> String {
    const MARKER: &str = "… [truncated]";
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let budget = max_bytes.saturating_sub(MARKER.len());
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = text[..end].to_string();
    out.push_str(MARKER);
    out
}

fn first_line_preview(raw: &str, max_chars: usize) -> Option<String> {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || max_chars == 0 {
        return None;
    }
    if collapsed.chars().nth(max_chars).is_none() {
        return Some(collapsed);
    }
    let keep = collapsed
        .char_indices()
        .nth(max_chars.saturating_sub(1))
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    let mut out = collapsed[..keep].to_string();
    out.push('…');
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::discover_usage_records;
    use std::path::PathBuf;

    #[test]
    fn discover_usage_records_resolves_relative_subagent_path() {
        let cwd = std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
        let temp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = temp.join(format!("mink-trace-rel-{}", std::process::id()));
        let sub_dir = root.join("subagents").join("sub-1");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(
            root.join("usage.jsonl"),
            serde_json::json!({
                "version": 1,
                "origin_session_id": "sub-1",
                "billing_turn_id": "turn-1",
                "request_id": "req-1",
                "kind": "sub_agent",
                "attempt_count": 1,
                "model": "deepseek-chat",
                "status": "reported",
                "completed_at": "2025-12-06T00:00:01Z",
                "cost_nano_cny": 0,
                "reason": null,
                "tokens": {"input_tokens": 5, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 2}
            })
            .to_string()
                + "\n",
        )
        .unwrap();

        let cwd_comps: Vec<_> = cwd.components().collect();
        let sub_comps: Vec<_> = sub_dir.components().collect();
        let common = cwd_comps
            .iter()
            .zip(sub_comps.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let mut rel = PathBuf::new();
        for _ in common..cwd_comps.len() {
            rel.push("..");
        }
        for c in &sub_comps[common..] {
            rel.push(c.as_os_str());
        }
        assert!(rel.is_relative());
        let records = discover_usage_records(&rel, false).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].origin_session_id, "sub-1");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn emergency_compaction_attaches_to_session_container_span() {
        let temp = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = temp.join(format!("mink-trace-emergency-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        std::fs::write(
            root.join("session.json"),
            serde_json::json!({
                "id": "root_emergency",
                "created_at": "2025-12-06T00:00:00.000Z",
                "updated_at": "2025-12-06T00:00:10.000Z",
                "cwd": "/workspace"
            })
            .to_string(),
        )
        .unwrap();

        let t0 = 1_764_979_200_000_u64;
        std::fs::write(
            root.join("turns.jsonl"),
            serde_json::json!({
                "version": 1,
                "billing_turn_id": "turn-1",
                "started_at": "2025-12-06T00:00:00.000Z",
                "completed_at": "2025-12-06T00:00:10.000Z",
                "elapsed_ms": 10_000,
                "status": "ok",
                "user": "hi",
                "assistant": "done",
                "tool_call_count": 0,
                "tool_error_count": 0,
                "start_seq": 0,
                "end_seq": 1
            })
            .to_string()
                + "\n",
        )
        .unwrap();

        std::fs::write(
            root.join("events.jsonl"),
            serde_json::json!({
                "type": "compact",
                "version": 2,
                "trigger": mink::runtime::session::compaction_trigger::EMERGENCY,
                "result": "compacted_at_trigger=emergency_kept=0",
                "ts_ms": t0 + 5_000
            })
            .to_string()
                + "\n",
        )
        .unwrap();

        let graph = super::load_trace(&root, &crate::model::LoadOptions::default()).unwrap();
        let compaction = graph
            .spans
            .iter()
            .find(|span| span.kind == crate::model::SpanKind::Compaction)
            .expect("compaction span");
        assert_eq!(
            compaction.parent_span_id.as_deref(),
            Some(graph.root_span_id.as_str())
        );
        assert_eq!(
            compaction.attributes[super::MINK_COMPACTION_TRIGGER],
            serde_json::json!(mink::runtime::session::compaction_trigger::EMERGENCY)
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn finalize_spans_rejects_duplicate_ids_and_parent_cycles() {
        let mk = |id: &str, parent: Option<&str>| super::TraceSpan {
            span_id: id.into(),
            parent_span_id: parent.map(str::to_string),
            session_id: "s1".into(),
            billing_turn_id: None,
            depth: 0,
            kind: crate::model::SpanKind::Session,
            name: id.into(),
            start_ms: 100,
            end_ms: 200,
            timing_source: crate::model::TimingSource::Observed,
            status: crate::model::SpanStatus::Ok,
            attributes: Default::default(),
        };

        let mut dup = vec![mk("dup", None), mk("dup", None)];
        assert!(super::finalize_spans(&mut dup).is_err());

        let mut cycle = vec![mk("a", Some("b")), mk("b", Some("a"))];
        assert!(super::finalize_spans(&mut cycle).is_err());
    }

    #[test]
    fn reused_tool_use_id_after_unclosed_call_preserves_both_and_binds_ptc() {
        let root = std::env::temp_dir().join(format!(
            "mink-trace-stack-calls-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("session.json"),
            r#"{"id":"s1","created_at":"2025-12-06T00:00:00Z","updated_at":"2025-12-06T00:00:10Z","cwd":"/"}"#,
        )
        .unwrap();
        let t0 = 1_764_979_200_000_u64;
        let events = [
            serde_json::json!({"type":"tool_call","id":"call_dup","name":"RunCode","input":{},"ts_ms":t0 + 100}),
            // First RunCode was interrupted without ToolResult; second call reuses call_dup.
            serde_json::json!({"type":"tool_call","id":"call_dup","name":"RunCode","input":{},"ts_ms":t0 + 1000}),
            serde_json::json!({"type":"ptc_dispatch_start","parent_tool_use_id":"call_dup","sub_call_id":"sub1","tool_name":"Read","input":{},"ts_ms":t0 + 1100}),
            serde_json::json!({"type":"ptc_dispatch_end","parent_tool_use_id":"call_dup","sub_call_id":"sub1","tool_name":"Read","status":"succeeded","output_summary":"ok","duration_ms":50,"ts_ms":t0 + 1150}),
            serde_json::json!({"type":"tool_result","tool_use_id":"call_dup","name":"RunCode","content":"done","status":"succeeded","duration_ms":200,"started_at_ms":t0 + 1000,"ts_ms":t0 + 1200}),
        ];
        std::fs::write(
            root.join("events.jsonl"),
            events
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let graph = super::load_trace(&root, &crate::model::LoadOptions::default()).unwrap();
        let tool_spans: Vec<_> = graph
            .spans
            .iter()
            .filter(|s| s.kind == crate::model::SpanKind::ToolCall)
            .collect();
        assert_eq!(tool_spans.len(), 2, "{tool_spans:?}");
        let incomplete = tool_spans
            .iter()
            .find(|s| {
                s.attributes.get(super::MINK_TOOL_INCOMPLETE) == Some(&serde_json::json!(true))
            })
            .expect("first unclosed RunCode preserved");
        let completed = tool_spans
            .iter()
            .find(|s| s.span_id != incomplete.span_id)
            .expect("second completed RunCode preserved");
        let ptc = graph
            .spans
            .iter()
            .find(|s| s.kind == crate::model::SpanKind::PtcCall)
            .expect("ptc span");
        assert_eq!(
            ptc.parent_span_id.as_deref(),
            Some(completed.span_id.as_str())
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn compaction_check_fallback_is_estimated_and_extra_turns_sort_and_zero_ts_ignored() {
        let root = std::env::temp_dir().join(format!(
            "mink-trace-batch43-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sub_dir = root.join("subagents/sub_run");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(
            root.join("session.json"),
            r#"{"id":"root_b43","created_at":"2025-12-06T00:00:00Z","updated_at":"2025-12-06T00:00:20Z","cwd":"/"}"#,
        )
        .unwrap();
        std::fs::write(
            sub_dir.join("session.json"),
            r#"{"id":"sub_run","created_at":"1970-01-01T00:00:00Z","updated_at":"2025-12-06T00:00:15Z","cwd":"/","subagent":{"version":1,"origin":"agent_tool","mode":"fresh","label":"worker","root_session_id":"root_b43","depth":1}}"#,
        )
        .unwrap();

        let t0 = 1_764_979_200_000_u64;
        // Persisted Turn 2 sits after an early-failed Turn 1 recorded only via TurnFinal.
        std::fs::write(
            root.join("turns.jsonl"),
            serde_json::json!({
                "version": 1,
                "billing_turn_id": "turn-2",
                "started_at": "2025-12-06T00:00:10.000Z",
                "completed_at": "2025-12-06T00:00:20.000Z",
                "elapsed_ms": 10_000,
                "status": "ok",
                "user": "second",
                "assistant": "ok",
                "tool_call_count": 0,
                "tool_error_count": 0,
                "start_seq": 0,
                "end_seq": 1
            })
            .to_string()
                + "\n",
        )
        .unwrap();
        let mut ev_turn_fail = serde_json::to_value(super::SessionEvent::TurnFinal {
            billing_turn_id: "turn-early-fail".into(),
            status: "failed".into(),
            failure: None,
            tool_call_count: 0,
            tool_error_count: 0,
            elapsed_ms: 500,
            error: None,
            usage: Default::default(),
        })
        .unwrap();
        ev_turn_fail["ts_ms"] = serde_json::json!(t0 + 2000);
        let mut ev_check = serde_json::to_value(super::SessionEvent::CompactionCheck {
            trigger: "preflight".into(),
            pressure_source: "local".into(),
            local_tokens: 1000,
            provider_baseline_tokens: None,
            calibrated_tokens: None,
            threshold_tokens: 500,
            projection_generation: 0,
        })
        .unwrap();
        ev_check["ts_ms"] = serde_json::json!(t0 + 11_000);
        let events = [
            ev_turn_fail,
            ev_check,
            serde_json::json!({"type":"compact","version":2,"trigger":"preflight","result":"compacted","ts_ms":t0 + 12_000}),
            serde_json::json!({"type":"sub_agent","session_id":"sub_run","status":"launched","label":"worker","ts_ms":0}),
        ];
        std::fs::write(
            root.join("events.jsonl"),
            events
                .iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let graph = super::load_trace(&root, &crate::model::LoadOptions::default()).unwrap();
        let turns: Vec<_> = graph
            .spans
            .iter()
            .filter(|s| s.kind == crate::model::SpanKind::Turn)
            .collect();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].billing_turn_id.as_deref(), Some("turn-early-fail"));
        assert_eq!(turns[1].billing_turn_id.as_deref(), Some("turn-2"));

        let compact = graph
            .spans
            .iter()
            .find(|s| s.kind == crate::model::SpanKind::Compaction)
            .unwrap();
        assert_eq!(compact.timing_source, crate::model::TimingSource::Estimated);

        let sub = graph
            .spans
            .iter()
            .find(|s| s.kind == crate::model::SpanKind::SubAgent)
            .unwrap();
        assert_eq!(sub.status, crate::model::SpanStatus::Cancelled);
        assert_eq!(
            sub.attributes.get(super::MINK_SUBAGENT_INCOMPLETE),
            Some(&serde_json::json!(true))
        );
        assert!(
            graph.spans[0].start_ms >= t0,
            "zero timestamps must not pull root start_ms to 1970: {}",
            graph.spans[0].start_ms
        );

        let _ = std::fs::remove_dir_all(root);
    }
}
