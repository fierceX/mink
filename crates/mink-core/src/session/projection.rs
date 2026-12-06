//! Pure projection helpers for context view rendering, range normalization,
//! unforgettable-set protection, and tool_use/tool_result protocol closure.

use crate::session::compaction::{FrozenProjectionHeader, MsgRange};
use crate::session::compaction_cut::is_real_user_message;
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};

/// Clamp ranges to `[min_index, max_index]`, discard empty ranges, sort by
/// `(start, end)`, and merge overlapping or adjacent spans.
pub(crate) fn normalize_ranges(
    ranges: &[MsgRange],
    min_index: usize,
    max_index: usize,
) -> Vec<MsgRange> {
    if min_index >= max_index || ranges.is_empty() {
        return Vec::new();
    }
    let mut cleaned: Vec<MsgRange> = ranges
        .iter()
        .filter_map(|range| {
            let start = range.start.max(min_index);
            let end = range.end.min(max_index);
            (start < end).then_some(MsgRange::new(start, end))
        })
        .collect();
    if cleaned.is_empty() {
        return cleaned;
    }
    cleaned.sort_unstable();
    let mut merged = Vec::with_capacity(cleaned.len());
    let mut current = cleaned[0];
    for next in cleaned.into_iter().skip(1) {
        if next.start <= current.end {
            current.end = current.end.max(next.end);
        } else {
            merged.push(current);
            current = next;
        }
    }
    merged.push(current);
    merged
}

/// True when `msg` carries plan state transitions or plan tool exchanges whose
/// omission at `active_start == 0` requires mounting `<active-plan-checkpoint>`.
pub(crate) fn is_plan_source_message(msg: &Value) -> bool {
    if msg
        .get("_mink")
        .and_then(|meta| meta.get("plan_transaction_id"))
        .and_then(Value::as_str)
        .is_some()
    {
        return true;
    }
    let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
        return false;
    };
    blocks.iter().any(|block| {
        let block_type = block.get("type").and_then(Value::as_str);
        match block_type {
            Some("tool_use") => block
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(is_plan_tool_name),
            Some("tool_result") => block
                .get("_mink")
                .and_then(|meta| meta.get("tool_name"))
                .and_then(Value::as_str)
                .is_some_and(is_plan_tool_name),
            _ => false,
        }
    })
}

fn is_plan_tool_name(name: &str) -> bool {
    matches!(name, "PlanDraft" | "PlanConfirm" | "PlanClear")
}

/// Logical index of the latest message in `messages` carrying the highest
/// `_mink.todo_revision > 0`.
pub(crate) fn highest_todo_revision_index(messages: &[Value], base_index: usize) -> Option<usize> {
    let mut best_rev = 0u64;
    let mut best_idx = None;
    for (idx, message) in messages.iter().enumerate() {
        let rev = crate::session::todo::visible_revision(std::slice::from_ref(message))
            .ok()
            .unwrap_or(0);
        if rev > 0 && rev >= best_rev {
            best_rev = rev;
            best_idx = Some(base_index.saturating_add(idx));
        }
    }
    best_idx
}

/// True when `msg` belongs to the unforgettable set: real user messages,
/// plan state/tool messages, or the message carrying the latest todo revision.
pub(crate) fn is_unforgettable_message(
    msg: &Value,
    msg_index: usize,
    highest_todo_idx: Option<usize>,
) -> bool {
    is_real_user_message(msg) || is_plan_source_message(msg) || highest_todo_idx == Some(msg_index)
}

/// True when any message in `raw_tail` covered by `omitted` is a plan source
/// message. Used to decide whether `<active-plan-checkpoint>` must be mounted
/// even when `active_start == 0`.
pub(crate) fn omitted_covers_plan_source(
    raw_tail: &[Value],
    active_start: usize,
    omitted: &[MsgRange],
) -> bool {
    if omitted.is_empty() || raw_tail.is_empty() {
        return false;
    }
    let max_index = active_start.saturating_add(raw_tail.len());
    let normalized = normalize_ranges(omitted, active_start, max_index);
    normalized.into_iter().any(|range| {
        let rel_start = range.start - active_start;
        let rel_end = range.end - active_start;
        raw_tail[rel_start..rel_end]
            .iter()
            .any(is_plan_source_message)
    })
}

/// How many of the active turn's newest tool results stay protected.
pub(crate) const EVIDENCE_TAIL_RESULTS: usize = 3;
/// Upper bound on the estimated tokens the evidence tail guard may add.
pub(crate) const EVIDENCE_TAIL_TOKEN_CAP: usize = 8_000;

/// Extend the protected tail back over the active turn's newest tool results.
///
/// A wrap-up projection otherwise folds the very outputs the next step still
/// has to cite, and the model re-runs the verification it had already done.
/// The guard is bounded on both sides: at most [`EVIDENCE_TAIL_RESULTS`] results
/// and [`EVIDENCE_TAIL_TOKEN_CAP`] estimated tokens (the newest unit is always
/// kept), and it never reaches past the active turn's own first message. A unit
/// is one result plus the assistant call that produced it, because pair
/// alignment keeps that call too.
pub(crate) fn evidence_tail_start(
    raw_tail: &[Value],
    active_start: usize,
    default_tail_start: usize,
    omitted_ranges: &[MsgRange],
) -> usize {
    let history_end = active_start.saturating_add(raw_tail.len());
    let default_tail_start = default_tail_start.min(history_end);
    if raw_tail.is_empty() || default_tail_start <= active_start {
        return default_tail_start;
    }
    let default_rel = default_tail_start.saturating_sub(active_start);
    let turn_rel = raw_tail[..default_rel]
        .iter()
        .rposition(is_real_user_message)
        .unwrap_or(0);
    let normalized_omitted = normalize_ranges(omitted_ranges, active_start, history_end);
    let mut start = default_tail_start;
    let mut kept = 0usize;
    let mut tokens = 0usize;
    let mut counted_indices: Vec<usize> = Vec::new();
    let mut rel = default_rel;
    while rel > turn_rel {
        rel -= 1;
        let abs_idx = active_start.saturating_add(rel);
        if normalized_omitted.iter().any(|r| r.contains(abs_idx)) {
            // Never expand the scalar protected tail into or past an already
            // omitted interval, or those messages would be un-omitted.
            break;
        }
        let message = &raw_tail[rel];
        if !carries_tool_result(message) {
            continue;
        }
        // Pair alignment pulls the calling assistant message and any intervening
        // messages between `rel` and the previous protected start into the
        // protected tail, so count all newly covered messages against the cap.
        let prev_rel = start.saturating_sub(active_start);
        let mut newly_covered: Vec<usize> = (rel..prev_rel)
            .filter(|index| !counted_indices.contains(index))
            .collect();
        for call_idx in paired_call_indices(raw_tail, turn_rel, rel, &counted_indices) {
            if !newly_covered.contains(&call_idx) {
                newly_covered.push(call_idx);
            }
        }
        let mut unit = 0usize;
        for index in &newly_covered {
            unit = unit.saturating_add(crate::session::compaction_cut::estimate_messages_tokens(
                std::slice::from_ref(&raw_tail[*index]),
            ));
        }
        if kept > 0 && tokens.saturating_add(unit) > EVIDENCE_TAIL_TOKEN_CAP {
            break;
        }
        tokens = tokens.saturating_add(unit);
        counted_indices.extend(newly_covered);
        kept += 1;
        start = abs_idx;
        if kept >= EVIDENCE_TAIL_RESULTS {
            break;
        }
    }
    start
}

/// Assistant messages (relative indices) whose `tool_use` blocks produced the
/// results in `raw_tail[rel]`, restricted to the active turn and to messages not
/// already accounted for.
fn paired_call_indices(
    raw_tail: &[Value],
    turn_rel: usize,
    rel: usize,
    already_counted: &[usize],
) -> Vec<usize> {
    let mut ids: HashSet<&str> = HashSet::new();
    if let Some(blocks) = raw_tail[rel].get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("tool_result")
                && let Some(id) = block.get("tool_use_id").and_then(Value::as_str)
                && !id.is_empty()
            {
                ids.insert(id);
            }
        }
    }
    if ids.is_empty() {
        return Vec::new();
    }
    (turn_rel..rel)
        .rev()
        .filter(|index| !already_counted.contains(index))
        .filter(|index| {
            let message = &raw_tail[*index];
            message.get("role").and_then(Value::as_str) == Some("assistant")
                && message
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            block.get("type").and_then(Value::as_str) == Some("tool_use")
                                && block
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .is_some_and(|id| ids.contains(id))
                        })
                    })
        })
        .collect()
}

fn carries_tool_result(message: &Value) -> bool {
    message
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        })
}

/// Filter `proposed` ranges against `protected_tail_start`, remove any
/// unforgettable messages from omission, and expand retention across connected
/// `tool_use`/`tool_result` groups until a fixed point so tool exchanges are
/// never split.
pub(crate) fn filter_unforgettable_and_align(
    raw_tail: &[Value],
    active_start: usize,
    proposed: &[MsgRange],
    protected_tail_start: usize,
) -> Vec<MsgRange> {
    if raw_tail.is_empty() || proposed.is_empty() {
        return Vec::new();
    }
    let history_end = active_start.saturating_add(raw_tail.len());
    let clamp_end = protected_tail_start.min(history_end);
    let normalized = normalize_ranges(proposed, active_start, clamp_end);
    if normalized.is_empty() {
        return Vec::new();
    }

    let mut omit = vec![false; raw_tail.len()];
    for range in &normalized {
        let rel_start = range.start - active_start;
        let rel_end = range.end - active_start;
        omit[rel_start..rel_end].fill(true);
    }

    let highest_todo_idx = highest_todo_revision_index(raw_tail, active_start);
    for (rel_idx, msg) in raw_tail.iter().enumerate() {
        let abs_idx = active_start.saturating_add(rel_idx);
        if abs_idx >= clamp_end || is_unforgettable_message(msg, abs_idx, highest_todo_idx) {
            omit[rel_idx] = false;
        }
    }

    // Build bidirectional mappings between tool_use ids and tool_result ids.
    let mut use_indices_by_id: HashMap<String, Vec<usize>> = HashMap::new();
    let mut result_indices_by_id: HashMap<String, Vec<usize>> = HashMap::new();
    for (rel_idx, msg) in raw_tail.iter().enumerate() {
        let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                    if id.is_empty() {
                        omit[rel_idx] = false;
                    } else {
                        use_indices_by_id
                            .entry(id.to_string())
                            .or_default()
                            .push(rel_idx);
                    }
                }
                Some("tool_result") => {
                    let id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if id.is_empty() {
                        omit[rel_idx] = false;
                    } else {
                        result_indices_by_id
                            .entry(id.to_string())
                            .or_default()
                            .push(rel_idx);
                    }
                }
                _ => {}
            }
        }
    }

    // Unpaired tool_use or tool_result messages cannot be safely omitted away
    // from their callers/in-flight state.
    for (id, use_msgs) in &use_indices_by_id {
        if !result_indices_by_id.contains_key(id) {
            for &idx in use_msgs {
                omit[idx] = false;
            }
        }
    }
    for (id, result_msgs) in &result_indices_by_id {
        if !use_indices_by_id.contains_key(id) {
            for &idx in result_msgs {
                omit[idx] = false;
            }
        }
    }

    // Propagate retention across connected tool_use <-> tool_result components.
    loop {
        let mut changed = false;
        for (id, use_msgs) in &use_indices_by_id {
            let Some(result_msgs) = result_indices_by_id.get(id) else {
                continue;
            };
            let any_kept =
                use_msgs.iter().any(|&i| !omit[i]) || result_msgs.iter().any(|&i| !omit[i]);
            if any_kept {
                for &idx in use_msgs.iter().chain(result_msgs.iter()) {
                    if omit[idx] {
                        omit[idx] = false;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            break;
        }
    }

    // Convert retained `omit[i] == true` runs back into normalized ranges.
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (rel_idx, &is_omitted) in omit.iter().enumerate() {
        match (is_omitted, start) {
            (true, None) => start = Some(active_start.saturating_add(rel_idx)),
            (false, Some(s)) => {
                out.push(MsgRange::new(s, active_start.saturating_add(rel_idx)));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push(MsgRange::new(s, history_end));
    }
    out
}

/// Verify that the kept messages (after subtracting `omitted`) have no unpaired
/// `tool_use` or `tool_result` blocks.
pub(crate) fn validate_protocol_closure(
    raw_tail: &[Value],
    active_start: usize,
    omitted: &[MsgRange],
) -> Result<()> {
    let history_end = active_start.saturating_add(raw_tail.len());
    let normalized = normalize_ranges(omitted, active_start, history_end);
    let mut omitted_set = HashSet::new();
    for range in &normalized {
        for abs_idx in range.start..range.end {
            omitted_set.insert(abs_idx);
        }
    }

    let mut slots: Vec<Option<String>> = Vec::new();
    let mut pending_by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
    for (rel_idx, message) in raw_tail.iter().enumerate() {
        let abs_idx = active_start.saturating_add(rel_idx);
        if omitted_set.contains(&abs_idx) {
            continue;
        }
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let id = block.get("id").and_then(Value::as_str).unwrap_or_default();
                    if id.is_empty() {
                        bail!("kept projection contains tool call without id at msg #{abs_idx}");
                    }
                    let slot_idx = slots.len();
                    let owned = id.to_string();
                    slots.push(Some(owned.clone()));
                    pending_by_id.entry(owned).or_default().push_back(slot_idx);
                }
                Some("tool_result") => {
                    let id = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let matched = pending_by_id
                        .get_mut(id)
                        .and_then(|indices| indices.pop_front());
                    match matched {
                        Some(slot_idx) => {
                            slots[slot_idx] = None;
                        }
                        None => {
                            bail!(
                                "kept projection contains orphaned tool_result '{id}' at msg #{abs_idx}"
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(dangling_id) = slots.into_iter().flatten().next() {
        bail!("kept projection contains unpaired tool_use '{dangling_id}'");
    }
    Ok(())
}

/// Format a self-describing `internal: true` marker collapsing one contiguous
/// omitted range `[range.start, range.end)` into a single message.
pub(crate) fn format_omission_marker(range: MsgRange, slice: &[Value]) -> Value {
    let mut tool_results = 0usize;
    let mut assistants = 0usize;
    let mut users = 0usize;
    let mut others = 0usize;

    for msg in slice {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "assistant" => assistants += 1,
            "user" => {
                let has_tool_result =
                    msg.get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|blocks| {
                            blocks.iter().any(|b| {
                                b.get("type").and_then(Value::as_str) == Some("tool_result")
                            })
                        });
                if has_tool_result {
                    tool_results += 1;
                } else {
                    users += 1;
                }
            }
            _ => others += 1,
        }
    }

    let mut parts = Vec::new();
    if tool_results > 0 {
        parts.push(format!("{tool_results} tool_result"));
    }
    if assistants > 0 {
        parts.push(format!("{assistants} assistant"));
    }
    if users > 0 {
        parts.push(format!("{users} user"));
    }
    if others > 0 {
        parts.push(format!("{others} other"));
    }
    let breakdown = if parts.is_empty() {
        "0 messages".to_string()
    } else {
        parts.join(", ")
    };

    let count = slice.len();
    json!({
        "role": "user",
        "internal": true,
        "content": format!(
            "[... omitted msgs [#{},#{}) ({} message{}: {}); read raw via session://current/message/<idx> or clean summary via session://current/turns ...]",
            range.start,
            range.end,
            count,
            if count == 1 { "" } else { "s" },
            breakdown,
        )
    })
}

pub(crate) const COMPACT_SPANS_THRESHOLD: usize = 8;

/// Format `[start, end)` ranges concisely: up to [`COMPACT_SPANS_THRESHOLD`] spans
/// are listed verbatim (`[#1,#3), [#5,#8)`), while longer lists collapse into
/// `N spans ([#first,#last))` so headers and single-line tool results stay bounded.
/// The half-open bracket is deliberate: `#3..#250` read as "through 250" costs an
/// off-by-one when the model re-reads a message by index.
pub(crate) fn format_compact_spans(ranges: &[MsgRange]) -> String {
    if ranges.is_empty() {
        return "none".to_string();
    }
    if ranges.len() <= COMPACT_SPANS_THRESHOLD {
        return ranges
            .iter()
            .map(|r| format!("[#{},#{})", r.start, r.end))
            .collect::<Vec<_>>()
            .join(", ");
    }
    let first = ranges.first().expect("non-empty ranges");
    let last = ranges.last().expect("non-empty ranges");
    format!("{} spans ([#{},#{}))", ranges.len(), first.start, last.end)
}

/// Build the deterministic `<projected-window>` metadata header frozen at a view
/// state change so ordinary turns preserve byte-identical prefixes.
pub(crate) fn build_frozen_header(
    generation: u64,
    active_start: usize,
    visible_messages: usize,
    estimated_tokens: usize,
    context_limit: usize,
    omitted_ranges: &[MsgRange],
    pinned_ranges: &[MsgRange],
) -> FrozenProjectionHeader {
    let view_line = if context_limit > 0 && context_limit != usize::MAX {
        let pct = estimated_tokens.saturating_mul(100) / context_limit;
        format!(
            "view: {visible_messages} messages, ~{estimated_tokens} tokens (~{pct}% of {context_limit})"
        )
    } else {
        format!("view: {visible_messages} messages, ~{estimated_tokens} tokens")
    };

    let omitted_line = if omitted_ranges.is_empty() {
        "omitted: none".to_string()
    } else {
        let total_omitted: usize = omitted_ranges.iter().map(MsgRange::len).sum();
        let spans = format_compact_spans(omitted_ranges);
        format!(
            "omitted: {spans} ({total_omitted} message{})",
            if total_omitted == 1 { "" } else { "s" }
        )
    };

    let mut lines = vec![
        format!("<projected-window generation={generation} from=msg-{active_start}>"),
        view_line,
        omitted_line,
    ];

    if !pinned_ranges.is_empty() {
        let spans = format_compact_spans(pinned_ranges);
        lines.push(format!("pinned: {spans}"));
    }

    lines.push("sources: session://current/turns · session://current/message/<idx>".to_string());
    lines.push("</projected-window>".to_string());

    FrozenProjectionHeader {
        generation,
        rendered: lines.join("\n"),
    }
}

pub(crate) fn frozen_header_message(header: &FrozenProjectionHeader) -> Value {
    json!({
        "role": "user",
        "internal": true,
        "content": header.rendered,
    })
}

/// Single authoritative projection assembly for `CompactionEngine::active_messages()`.
/// Preserves timeline order strictly: checkpoints -> frozen header -> active tail
/// with contiguous omitted spans folded into self-describing markers.
pub(crate) fn project_active_messages(
    checkpoints: Vec<Value>,
    frozen_header: Option<&FrozenProjectionHeader>,
    active_start: usize,
    raw_tail: &[Value],
    omitted_ranges: &[MsgRange],
) -> Vec<Value> {
    project_active_messages_with_cut(
        checkpoints,
        frozen_header,
        active_start,
        raw_tail,
        omitted_ranges,
        0,
    )
    .0
}

/// Variant of [`project_active_messages`] that also computes the projected
/// index corresponding to `raw_cut` inside `raw_tail`, so summary cache
/// alignment aligns directly against the projected active window.
pub(crate) fn project_active_messages_with_cut(
    checkpoints: Vec<Value>,
    frozen_header: Option<&FrozenProjectionHeader>,
    active_start: usize,
    raw_tail: &[Value],
    omitted_ranges: &[MsgRange],
    raw_cut: usize,
) -> (Vec<Value>, usize) {
    let mut out = checkpoints;
    if let Some(header) = frozen_header {
        out.push(frozen_header_message(header));
    }
    let cut_limit = raw_cut.min(raw_tail.len());
    if omitted_ranges.is_empty() {
        let prefix_len = out.len().saturating_add(cut_limit);
        out.extend_from_slice(raw_tail);
        return (out, prefix_len);
    }

    let history_end = active_start.saturating_add(raw_tail.len());
    let normalized = normalize_ranges(omitted_ranges, active_start, history_end);
    if normalized.is_empty() {
        let prefix_len = out.len().saturating_add(cut_limit);
        out.extend_from_slice(raw_tail);
        return (out, prefix_len);
    }

    let mut prefix_len = out.len();
    let mut rel_idx = 0usize;
    let mut range_idx = 0usize;
    while rel_idx < raw_tail.len() {
        let abs_idx = active_start.saturating_add(rel_idx);
        let starting_rel = rel_idx;
        if let Some(range) = normalized.get(range_idx)
            && abs_idx == range.start
        {
            let rel_end = (range.end - active_start).min(raw_tail.len());
            out.push(format_omission_marker(
                MsgRange::new(range.start, active_start.saturating_add(rel_end)),
                &raw_tail[rel_idx..rel_end],
            ));
            rel_idx = rel_end;
            range_idx += 1;
        } else {
            out.push(raw_tail[rel_idx].clone());
            rel_idx += 1;
        }
        if starting_rel < cut_limit {
            prefix_len = out.len();
        }
    }
    (out, prefix_len)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_msg(text: &str) -> Value {
        json!({"role": "user", "content": text})
    }

    fn assistant_text(text: &str) -> Value {
        json!({"role": "assistant", "content": [{"type": "text", "text": text}]})
    }

    fn assistant_call(id: &str, name: &str) -> Value {
        json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": id, "name": name, "input": {}}]
        })
    }

    fn assistant_call_with_input(id: &str, name: &str, body: &str) -> Value {
        json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": id, "name": name, "input": {"content": body}}]
        })
    }

    fn tool_result_msg(id: &str, tool_name: &str, body: &str) -> Value {
        json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": id,
                "content": body,
                "_mink": {"tool_name": tool_name}
            }]
        })
    }

    #[test]
    fn normalize_ranges_clamps_sorts_and_merges() {
        let ranges = vec![
            MsgRange::new(10, 15),
            MsgRange::new(2, 6),
            MsgRange::new(6, 8),
            MsgRange::new(7, 11),
            MsgRange::new(20, 18),
            MsgRange::new(25, 40),
        ];
        let normalized = normalize_ranges(&ranges, 4, 30);
        assert_eq!(
            normalized,
            vec![MsgRange::new(4, 15), MsgRange::new(25, 30)]
        );
        assert!(normalize_ranges(&[MsgRange::new(0, 3)], 5, 5).is_empty());
    }

    #[test]
    fn project_active_messages_fast_path_returns_raw_tail() {
        let tail = vec![user_msg("hi"), assistant_text("hello")];
        let projected = project_active_messages(Vec::new(), None, 0, &tail, &[]);
        assert_eq!(projected, tail);
    }

    #[test]
    fn project_active_messages_folds_contiguous_spans_and_keeps_header_stable() {
        let tail = vec![
            user_msg("task"),
            assistant_call("c1", "Read"),
            tool_result_msg("c1", "Read", "file content"),
            assistant_call("c2", "Bash"),
            tool_result_msg("c2", "Bash", "ok"),
            assistant_text("summary of step"),
        ];
        let omitted = vec![MsgRange::new(11, 15)];
        let header = build_frozen_header(3, 10, 3, 1200, 10_000, &omitted, &[]);
        let projected = project_active_messages(Vec::new(), Some(&header), 10, &tail, &omitted);

        assert_eq!(projected.len(), 4);
        assert_eq!(projected[0]["internal"], true);
        assert!(
            projected[0]["content"]
                .as_str()
                .unwrap()
                .contains("<projected-window generation=3 from=msg-10>")
        );
        assert_eq!(projected[1], tail[0]);
        let marker = projected[2]["content"].as_str().unwrap();
        assert_eq!(projected[2]["internal"], true);
        assert!(
            marker.contains("omitted msgs [#11,#15) (4 messages: 2 tool_result, 2 assistant)"),
            "{marker}"
        );
        assert_eq!(projected[3], tail[5]);

        // Appending a new message keeps the frozen header byte-identical.
        let mut extended = tail.clone();
        extended.push(user_msg("next"));
        let projected2 =
            project_active_messages(Vec::new(), Some(&header), 10, &extended, &omitted);
        assert_eq!(projected2[0], projected[0]);
        assert_eq!(projected2[2], projected[2]);
        assert_eq!(projected2[4], extended[6]);
    }

    #[test]
    fn filter_unforgettable_protects_real_users_plan_todo_and_tail() {
        let tail = vec![
            user_msg("initial constraint"),                    // 0: real user
            assistant_call("p1", "PlanConfirm"),               // 1: plan source
            tool_result_msg("p1", "PlanConfirm", "confirmed"), // 2: plan source
            json!({"role":"user","content":"plan active","internal":true,"_mink":{"plan_transaction_id":"tx1"}}), // 3: plan transition
            assistant_call("t1", "TodoWrite"), // 4: paired with 5
            json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"ok","_mink":{"tool_name":"TodoWrite","todo_revision":4}}]}), // 5: highest todo rev
            assistant_call("b1", "Bash"), // 6: forgettable
            tool_result_msg("b1", "Bash", "long output"), // 7: forgettable
            user_msg("second real user"), // 8: real user
            assistant_text("recent tail"), // 9: protected tail
        ];

        let filtered = filter_unforgettable_and_align(&tail, 0, &[MsgRange::new(0, 10)], 9);
        assert_eq!(filtered, vec![MsgRange::new(6, 8)]);
        validate_protocol_closure(&tail, 0, &filtered).unwrap();
    }

    #[test]
    fn filter_unforgettable_preserves_non_adjacent_tool_pairs_and_inflight_calls() {
        let tail = vec![
            assistant_call("c_repair", "Read"),                           // 0
            json!({"role": "user", "internal": true, "content": "note"}), // 1 (between call & repaired result)
            tool_result_msg("c_repair", "Read", "repaired"),              // 2
            assistant_call("c_ok", "Bash"),                               // 3
            tool_result_msg("c_ok", "Bash", "ok"),                        // 4
            assistant_call("c_inflight", "Grep"),                         // 5: no result yet
        ];

        // Proposing to omit [0..2) and [3..6):
        // - msg 2 is kept, so msg 0 must be kept (non-adjacent closure).
        // - msg 1 is not paired, so [1..2) can still be omitted.
        // - msg 5 has no result (in-flight), so it must be kept.
        let filtered = filter_unforgettable_and_align(
            &tail,
            0,
            &[MsgRange::new(0, 2), MsgRange::new(3, 6)],
            6,
        );
        assert_eq!(filtered, vec![MsgRange::new(1, 2), MsgRange::new(3, 5)]);
        validate_protocol_closure(&tail[..5], 0, &filtered).unwrap();
    }

    #[test]
    fn validate_protocol_closure_rejects_split_exchanges() {
        let tail = vec![
            assistant_call("c1", "Read"),
            tool_result_msg("c1", "Read", "content"),
        ];
        assert!(validate_protocol_closure(&tail, 0, &[MsgRange::new(1, 2)]).is_err());
        assert!(validate_protocol_closure(&tail, 0, &[MsgRange::new(0, 1)]).is_err());
        assert!(validate_protocol_closure(&tail, 0, &[MsgRange::new(0, 2)]).is_ok());
    }

    #[test]
    fn project_active_messages_with_cut_tracks_projected_prefix_len() {
        let tail = vec![
            user_msg("u0"),
            assistant_text("a1"),
            assistant_call("c1", "Bash"),
            tool_result_msg("c1", "Bash", "out"),
            user_msg("u4"),
            assistant_text("a5"),
        ];
        // No omitted ranges: cut tracks raw index 1-for-1 (plus checkpoints/header).
        let (msgs, cut_plain) =
            project_active_messages_with_cut(vec![user_msg("cp")], None, 0, &tail, &[], 4);
        assert_eq!(msgs.len(), 7);
        assert_eq!(cut_plain, 5);

        // Omitted range [1, 4) strictly before raw_cut=4 collapses 3 messages -> 1 marker.
        let (msgs_before, cut_before) = project_active_messages_with_cut(
            vec![user_msg("cp")],
            None,
            0,
            &tail,
            &[MsgRange::new(1, 4)],
            4,
        );
        assert_eq!(msgs_before.len(), 5);
        assert_eq!(cut_before, 3); // cp + u0 + marker([1..4))

        // Omitted range [1, 4) straddling raw_cut=2 includes the marker inside the dropped prefix.
        let (_, cut_straddle) = project_active_messages_with_cut(
            vec![user_msg("cp")],
            None,
            0,
            &tail,
            &[MsgRange::new(1, 4)],
            2,
        );
        assert_eq!(cut_straddle, 3); // cp + u0 + marker([1..4))

        // Omitted range [2, 4) after raw_cut=2 does not inflate dropped prefix.
        let (msgs_after, cut_after) =
            project_active_messages_with_cut(Vec::new(), None, 0, &tail, &[MsgRange::new(2, 4)], 2);
        assert_eq!(msgs_after.len(), 5);
        assert_eq!(cut_after, 2); // u0 + a1
    }

    #[test]
    fn format_compact_spans_and_frozen_header_summarize_long_lists() {
        let short = (0..COMPACT_SPANS_THRESHOLD)
            .map(|i| MsgRange::new(i * 3, i * 3 + 2))
            .collect::<Vec<_>>();
        assert_eq!(
            format_compact_spans(&short),
            "[#0,#2), [#3,#5), [#6,#8), [#9,#11), [#12,#14), [#15,#17), [#18,#20), [#21,#23)"
        );
        let short_header = build_frozen_header(1, 0, 10, 500, 10_000, &short, &[]);
        assert!(short_header
            .rendered
            .contains("omitted: [#0,#2), [#3,#5), [#6,#8), [#9,#11), [#12,#14), [#15,#17), [#18,#20), [#21,#23) (16 messages)"));
        // Token counts in the header are estimates, and say so.
        assert!(
            short_header.rendered.contains("~500 tokens (~5% of 10000)"),
            "{}",
            short_header.rendered
        );

        let long = (0..19)
            .map(|i| MsgRange::new(i * 10 + 1, i * 10 + 4))
            .collect::<Vec<_>>();
        assert_eq!(format_compact_spans(&long), "19 spans ([#1,#184))");
        let long_header = build_frozen_header(2, 0, 12, 1200, 10_000, &long, &long);
        assert!(
            long_header
                .rendered
                .contains("omitted: 19 spans ([#1,#184)) (57 messages)"),
            "{}",
            long_header.rendered
        );
        assert!(
            long_header
                .rendered
                .contains("pinned: 19 spans ([#1,#184))"),
            "{}",
            long_header.rendered
        );
    }

    #[test]
    fn evidence_tail_start_keeps_the_newest_tool_results_of_the_active_turn() {
        let tail = vec![
            user_msg("first"),
            assistant_text("answer"),
            user_msg("second"),
            assistant_call("c1", "Bash"),
            tool_result_msg("c1", "Bash", "out-1"),
            assistant_call("c2", "Bash"),
            tool_result_msg("c2", "Bash", "out-2"),
            assistant_call("c3", "Bash"),
            tool_result_msg("c3", "Bash", "out-3"),
            assistant_call("sel", "SelectProjection"),
        ];
        // The default protection starts at the last committed message; the
        // guard reaches back over the three newest results of the active turn.
        assert_eq!(evidence_tail_start(&tail, 0, 9, &[]), 4);

        // More results than the guard keeps: only the newest three count.
        let longer = vec![
            user_msg("first"),
            assistant_text("answer"),
            user_msg("second"),
            assistant_call("c0", "Bash"),
            tool_result_msg("c0", "Bash", "out-0"),
            assistant_call("c1", "Bash"),
            tool_result_msg("c1", "Bash", "out-1"),
            assistant_call("c2", "Bash"),
            tool_result_msg("c2", "Bash", "out-2"),
            assistant_call("c3", "Bash"),
            tool_result_msg("c3", "Bash", "out-3"),
            assistant_call("sel", "SelectProjection"),
        ];
        assert_eq!(evidence_tail_start(&longer, 0, 11, &[]), 6);

        // An earlier turn's results are never reached.
        let earlier_only = vec![
            user_msg("first"),
            assistant_call("c1", "Bash"),
            tool_result_msg("c1", "Bash", "out-1"),
            assistant_text("answer"),
            user_msg("second"),
            assistant_call("sel", "SelectProjection"),
        ];
        assert_eq!(evidence_tail_start(&earlier_only, 0, 5, &[]), 5);

        // No tool result in the active turn: nothing to protect.
        let none = vec![
            user_msg("first"),
            assistant_text("answer"),
            user_msg("second"),
            assistant_call("sel", "SelectProjection"),
        ];
        assert_eq!(evidence_tail_start(&none, 0, 3, &[]), 3);
    }

    #[test]
    fn evidence_tail_start_stops_at_the_token_cap_but_keeps_the_newest_result() {
        let huge = "x".repeat(60_000); // far above the token cap
        let tail = vec![
            user_msg("second"),
            assistant_call("c1", "Bash"),
            tool_result_msg("c1", "Bash", "out-1"),
            assistant_call("c2", "Bash"),
            tool_result_msg("c2", "Bash", &huge),
            assistant_call("sel", "SelectProjection"),
        ];
        // The newest result alone already exceeds the cap, so the guard keeps
        // exactly that one instead of reaching further back.
        assert_eq!(evidence_tail_start(&tail, 0, 5, &[]), 4);

        // A tail start at or below the active window changes nothing.
        assert_eq!(evidence_tail_start(&tail, 5, 5, &[]), 5);
        assert_eq!(evidence_tail_start(&[], 0, 0, &[]), 0);
    }

    #[test]
    fn evidence_tail_start_counts_paired_call_inputs_against_the_cap() {
        // Three short results whose calls carry huge inputs: the paired tool_use
        // messages count against the cap, so only the newest unit fits.
        let big = "x".repeat(40_000);
        let tail = vec![
            user_msg("second"),
            assistant_call_with_input("c1", "Write", &big),
            tool_result_msg("c1", "Write", "ok"),
            assistant_call_with_input("c2", "Write", &big),
            tool_result_msg("c2", "Write", "ok"),
            assistant_call_with_input("c3", "Write", &big),
            tool_result_msg("c3", "Write", "ok"),
            assistant_call("sel", "SelectProjection"),
        ];
        assert_eq!(evidence_tail_start(&tail, 0, 7, &[]), 6);
    }

    #[test]
    fn evidence_tail_start_stops_at_omitted_spans_and_counts_intervening_messages() {
        // Already-omitted spans must never be entered by the evidence tail guard.
        let omitted_tail = vec![
            user_msg("turn"),
            assistant_call("c1", "Bash"),
            tool_result_msg("c1", "Bash", "out-1"),
            assistant_call("c2", "Bash"),
            tool_result_msg("c2", "Bash", "out-2"),
            assistant_call("sel", "SelectProjection"),
        ];
        assert_eq!(
            evidence_tail_start(&omitted_tail, 0, 5, &[MsgRange::new(1, 3)]),
            4
        );

        // Intervening non-tool_result prose between two tool_results counts
        // toward the 8K token cap.
        let bulky_prose = "y".repeat(30_000);
        let with_intervening = vec![
            user_msg("turn"),
            assistant_call("c1", "Bash"),
            tool_result_msg("c1", "Bash", "out-1"),
            assistant_text(&bulky_prose),
            assistant_call("c2", "Bash"),
            tool_result_msg("c2", "Bash", "out-2"),
            assistant_call("sel", "SelectProjection"),
        ];
        assert_eq!(evidence_tail_start(&with_intervening, 0, 6, &[]), 5);
    }
}
