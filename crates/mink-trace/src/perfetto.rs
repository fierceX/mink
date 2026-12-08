use crate::model::{SpanKind, TraceGraph, TraceSpan};
use crate::schema::MINK_SUBAGENT_LABEL;
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

const BASE_TID_TURNS: u64 = 1;
const BASE_TID_LLM: u64 = 2;
const BASE_TID_TOOLS: u64 = 3;
const BASE_TID_PTC_COMPACT: u64 = 4;
const SUBLANE_TID_MULTIPLIER: u64 = 1_000_000;

/// Serialize a [`TraceGraph`] to a Chrome Trace / Perfetto JSON value.
///
/// Timestamps (`ts`) are microseconds relative to `trace_start_ms` (stored in
/// `metadata.trace_start_ms`). Concurrent overlapping spans on non-stack lanes
/// are automatically split across dynamic sub-lanes (`Tools`, `Tools #2`, ...),
/// complete events are sorted by `(ts, Reverse(dur))`, and cross-process
/// `SubAgent` spawns emit flow events (`ph: "s"` -> `ph: "f", bp: "e"`).
pub fn to_perfetto_value(graph: &TraceGraph) -> Result<Value> {
    let trace_start_ms = graph.spans.iter().map(|s| s.start_ms).min().unwrap_or(0);

    // Assign deterministic process IDs in pre-order (root = 1, children = 2, 3, ...).
    let mut pid_by_session: HashMap<&str, u64> = HashMap::new();
    let mut process_meta: Vec<(u64, String)> = Vec::new();
    let mut next_pid = 1u64;
    for span in &graph.spans {
        if !pid_by_session.contains_key(span.session_id.as_str()) {
            let pid = next_pid;
            next_pid += 1;
            pid_by_session.insert(span.session_id.as_str(), pid);
            let label = process_label(span);
            process_meta.push((pid, label));
        }
    }

    let mut events: Vec<Value> = Vec::new();
    for (idx, (pid, label)) in process_meta.iter().enumerate() {
        events.push(json!({
            "ph": "M",
            "pid": pid,
            "tid": 0,
            "name": "process_name",
            "args": { "name": label }
        }));
        events.push(json!({
            "ph": "M",
            "pid": pid,
            "tid": 0,
            "name": "process_sort_index",
            "args": { "sort_index": idx + 1 }
        }));
    }

    // Track per-(pid, base_tid) sub-lane end timestamps (in relative us) so
    // non-nesting concurrent siblings never produce invalid overlapping `X` slices.
    let mut sublane_ends: HashMap<(u64, u64), Vec<u64>> = HashMap::new();
    let mut emitted_threads: HashSet<(u64, u64)> = HashSet::new();
    let mut thread_meta_events: Vec<Value> = Vec::new();

    // Sort spans before lane allocation by `(start_ms, Reverse(duration),
    // nesting_priority, depth, span_id)` so enclosing containers always precede
    // equal-interval Turn children.
    let mut ordered: Vec<&TraceSpan> = graph.spans.iter().collect();
    ordered.sort_by(|a, b| {
        a.start_ms
            .cmp(&b.start_ms)
            .then_with(|| {
                let da = a.end_ms.saturating_sub(a.start_ms);
                let db = b.end_ms.saturating_sub(b.start_ms);
                db.cmp(&da)
            })
            .then_with(|| nesting_priority(a.kind).cmp(&nesting_priority(b.kind)))
            .then_with(|| a.depth.cmp(&b.depth))
            .then_with(|| a.span_id.cmp(&b.span_id))
    });

    let mut placed_by_span_id: HashMap<&str, (u64, u64, u64)> = HashMap::new();
    let mut complete_events: Vec<(u64, u64, u8, u32, Value)> = Vec::with_capacity(ordered.len());

    for span in ordered {
        let pid = pid_by_session[span.session_id.as_str()];
        let base_tid = base_tid_for_kind(span.kind);
        let ts_us = span
            .start_ms
            .saturating_sub(trace_start_ms)
            .saturating_mul(1000);
        let dur_us = span
            .end_ms
            .saturating_sub(span.start_ms)
            .saturating_mul(1000);
        let end_us = ts_us.saturating_add(dur_us);

        let tid = if matches!(span.kind, SpanKind::Session | SpanKind::SubAgent) {
            // Container spans always live on the primary Turns lane so nested
            // sequential turns can stack cleanly inside them without blocking
            // turn-vs-turn overlap detection.
            ensure_thread_meta(
                pid,
                base_tid,
                base_lane_name(base_tid),
                base_tid * SUBLANE_TID_MULTIPLIER,
                &mut emitted_threads,
                &mut thread_meta_events,
            );
            base_tid
        } else {
            let lanes = sublane_ends.entry((pid, base_tid)).or_default();
            let lane_idx = lanes
                .iter()
                .position(|&lane_end| ts_us >= lane_end)
                .unwrap_or_else(|| {
                    lanes.push(0);
                    lanes.len() - 1
                });
            lanes[lane_idx] = end_us;
            let tid = if lane_idx == 0 {
                base_tid
            } else {
                base_tid * SUBLANE_TID_MULTIPLIER + (lane_idx as u64)
            };
            let lane_name = if lane_idx == 0 {
                base_lane_name(base_tid).to_string()
            } else {
                format!("{} #{}", base_lane_name(base_tid), lane_idx + 1)
            };
            ensure_thread_meta(
                pid,
                tid,
                &lane_name,
                base_tid * SUBLANE_TID_MULTIPLIER + (lane_idx as u64),
                &mut emitted_threads,
                &mut thread_meta_events,
            );
            tid
        };

        placed_by_span_id.insert(span.span_id.as_str(), (pid, tid, ts_us));

        let mut args = span.attributes.clone();
        args.insert("span_id".into(), Value::String(span.span_id.clone()));
        if let Some(pid_span) = &span.parent_span_id {
            args.insert("parent_span_id".into(), Value::String(pid_span.clone()));
        }
        args.insert("session_id".into(), Value::String(span.session_id.clone()));
        if let Some(btid) = &span.billing_turn_id {
            args.insert("billing_turn_id".into(), Value::String(btid.clone()));
        }
        args.insert(
            "status".into(),
            Value::String(span.status.as_str().to_string()),
        );
        args.insert(
            "timing_source".into(),
            Value::String(span.timing_source.as_str().to_string()),
        );
        args.insert("depth".into(), Value::from(span.depth));

        complete_events.push((
            ts_us,
            dur_us,
            nesting_priority(span.kind),
            span.depth,
            json!({
                "ph": "X",
                "cat": span.kind.as_str(),
                "name": span.name,
                "pid": pid,
                "tid": tid,
                "ts": ts_us,
                "dur": dur_us,
                "args": args,
            }),
        ));
    }

    complete_events.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.3.cmp(&b.3))
    });

    events.extend(thread_meta_events);
    events.extend(complete_events.into_iter().map(|(_, _, _, _, ev)| ev));

    // Cross-process flow events linking parent span -> child SubAgent span
    let mut flow_id = 1u64;
    for span in &graph.spans {
        if span.kind != SpanKind::SubAgent {
            continue;
        }
        let Some(parent_id) = span.parent_span_id.as_deref() else {
            continue;
        };
        let (Some(&(p_pid, p_tid, p_ts)), Some(&(c_pid, c_tid, c_ts))) = (
            placed_by_span_id.get(parent_id),
            placed_by_span_id.get(span.span_id.as_str()),
        ) else {
            continue;
        };
        if p_pid == c_pid {
            continue;
        }
        let current_flow = flow_id;
        flow_id += 1;
        events.push(json!({
            "ph": "s",
            "cat": "subagent_flow",
            "name": "spawn_subagent",
            "id": current_flow,
            "pid": p_pid,
            "tid": p_tid,
            "ts": p_ts,
        }));
        events.push(json!({
            "ph": "f",
            "bp": "e",
            "cat": "subagent_flow",
            "name": "spawn_subagent",
            "id": current_flow,
            "pid": c_pid,
            "tid": c_tid,
            "ts": c_ts,
        }));
    }

    Ok(json!({
        "traceEvents": events,
        "displayTimeUnit": "ms",
        "metadata": {
            "trace_id": graph.trace_id,
            "root_session_id": graph.root_session_id,
            "trace_start_ms": trace_start_ms,
            "summary": graph.summary,
        }
    }))
}

/// Serialize a [`TraceGraph`] to a Chrome Trace / Perfetto JSON string.
pub fn to_perfetto_json(graph: &TraceGraph) -> Result<String> {
    Ok(serde_json::to_string_pretty(&to_perfetto_value(graph)?)?)
}

fn process_label(span: &TraceSpan) -> String {
    if span.depth == 0 {
        format!("root ({})", span.session_id)
    } else {
        let label = span
            .attributes
            .get(MINK_SUBAGENT_LABEL)
            .and_then(Value::as_str)
            .unwrap_or(&span.session_id);
        format!("sub[d={}] {}", span.depth, label)
    }
}

fn nesting_priority(kind: SpanKind) -> u8 {
    match kind {
        SpanKind::Session | SpanKind::SubAgent => 0,
        SpanKind::Turn => 1,
        _ => 2,
    }
}

fn base_tid_for_kind(kind: SpanKind) -> u64 {
    match kind {
        SpanKind::Session | SpanKind::SubAgent | SpanKind::Turn => BASE_TID_TURNS,
        SpanKind::LlmRequest => BASE_TID_LLM,
        SpanKind::ToolCall => BASE_TID_TOOLS,
        SpanKind::PtcCall | SpanKind::Compaction => BASE_TID_PTC_COMPACT,
    }
}

fn base_lane_name(base_tid: u64) -> &'static str {
    match base_tid {
        BASE_TID_TURNS => "Turns",
        BASE_TID_LLM => "LLM",
        BASE_TID_TOOLS => "Tools",
        _ => "PTC & Compaction",
    }
}

fn ensure_thread_meta(
    pid: u64,
    tid: u64,
    name: &str,
    sort_index: u64,
    emitted: &mut HashSet<(u64, u64)>,
    out: &mut Vec<Value>,
) {
    if !emitted.insert((pid, tid)) {
        return;
    }
    out.push(json!({
        "ph": "M",
        "pid": pid,
        "tid": tid,
        "name": "thread_name",
        "args": { "name": name }
    }));
    out.push(json!({
        "ph": "M",
        "pid": pid,
        "tid": tid,
        "name": "thread_sort_index",
        "args": { "sort_index": sort_index }
    }));
}
