use crate::agent::sub_executor::{SubAgentExecutor, SubAgentStatus};
use crate::context::AgentSharedContext;
use crate::session::compaction::{
    CompactionDeadlineExpired, CompactionInterrupted, MainRequestShape, MsgRange, OmittedLabel,
    ProjectionGate, ProjectionProposalResult, TodoCandidateState, estimate_messages_tokens,
    shared_deadline_expired,
};
use crate::session::projection::{
    COMPACT_SPANS_THRESHOLD, ConversationIndex, MULTILINE_LABEL_THRESHOLD,
    filter_unforgettable_and_align, format_compact_spans, label_entries_for_range,
    normalize_ranges, sanitize_omission_label,
};
use crate::tools::rim_hooks::{ToolExecutionGate, ToolGateDecision, ToolGateRequest};
use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CURATOR_MAX_TURNS: i32 = 5;
const CURATOR_TIMEOUT_SECS: i32 = 60;
static CURATOR_SEQ: AtomicU64 = AtomicU64::new(1);

/// Single wording for the curator's read-only restriction, shared by the
/// resource gate and the tool mask so the model sees one consistent reason.
pub(crate) const CURATOR_READ_ONLY_REASON: &str = "context curator is read-only and may only inspect session://current/* via Read or Grep (do not run task, plan, todo tools, or SelectProjection); output <projection-proposal>{...}</projection-proposal> directly";

/// Restricts the Fork Curator child session to read-only `session://current*`
/// queries via `Read` or `Grep` without altering the wire `tools.json` prefix.
pub(crate) struct CuratorSessionResourceGate;

impl CuratorSessionResourceGate {
    fn is_allowed_session_path(raw_path: &str) -> bool {
        let trimmed = raw_path.trim();
        let stripped = trimmed.strip_prefix("raw:").unwrap_or(trimmed);
        stripped == "session://current"
            || stripped.starts_with("session://current/")
            || stripped.starts_with("session://current:")
    }
}

#[async_trait::async_trait]
impl ToolExecutionGate for CuratorSessionResourceGate {
    fn id(&self) -> &str {
        "context_curator_session_only"
    }

    async fn check(
        &self,
        req: &ToolGateRequest<'_>,
        _cancel: &crate::cancel::CancellationToken,
    ) -> anyhow::Result<ToolGateDecision> {
        if matches!(req.tool_name, "Read" | "Grep")
            && req
                .input
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(Self::is_allowed_session_path)
        {
            return Ok(ToolGateDecision::Allow);
        }
        Ok(ToolGateDecision::Deny {
            code: "CURATOR_SESSION_ONLY".to_string(),
            reason: CURATOR_READ_ONLY_REASON.to_string(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OmitSpec {
    pub span: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedProposal {
    pub omit: Vec<OmitSpec>,
    pub restore: Vec<String>,
    pub omit_ranges: Vec<MsgRange>,
    pub rationale: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedProposal {
    pub omit_ranges: Vec<MsgRange>,
    pub restore_ranges: Vec<MsgRange>,
    pub omitted_labels: Vec<OmittedLabel>,
    /// References or portions of legacy ranges outside the available history.
    /// They are dropped rather than failing the whole proposal: curator output
    /// is model text and regularly contains a hallucinated or stale reference,
    /// and discarding the sibling valid spans wastes an entire sub-agent round.
    pub skipped: Vec<String>,
    pub skipped_omit: bool,
    pub clamped: Vec<String>,
}

pub(crate) fn resolve_proposal(
    proposal: &ParsedProposal,
    index: &ConversationIndex,
    active: MsgRange,
) -> Result<ResolvedProposal> {
    let mut omit_ranges = Vec::with_capacity(proposal.omit_ranges.len() + proposal.omit.len());
    let mut restore_ranges = Vec::with_capacity(proposal.restore.len());
    let mut omitted_labels = Vec::new();
    let mut skipped = Vec::new();
    let mut clamped = Vec::new();

    // Legacy indices are absolute. Older logs can require a full-history index
    // even when the active window starts later. Protection is a separate gate.
    for &range in &proposal.omit_ranges {
        let start = range.start.max(active.start);
        let end = range.end.min(active.end);
        if start >= end {
            skipped.push(format!(
                "omit [{},{}): outside active history",
                range.start, range.end
            ));
            continue;
        }
        let available = MsgRange::new(start, end);
        if available != range {
            skipped.push(format!(
                "omit [{},{}) clipped to [{start},{end})",
                range.start, range.end
            ));
        }
        omit_ranges.push(available);
    }
    for spec in &proposal.omit {
        match index.resolve_omit(&spec.span) {
            Ok((range, corrected)) => {
                if let Some(corrected) = corrected {
                    clamped.push(format!("{} -> {corrected}", spec.span));
                }
                let start = range.start.max(active.start);
                let end = range.end.min(active.end);
                if start >= end {
                    skipped.push(format!("omit {}: outside active history", spec.span));
                    continue;
                }
                let available = MsgRange::new(start, end);
                if available != range {
                    skipped.push(format!("omit {} clipped to [{start},{end})", spec.span));
                }
                omit_ranges.push(available);
                if let Some(label) = spec.label.as_deref().and_then(sanitize_omission_label) {
                    omitted_labels.push(OmittedLabel {
                        range: available,
                        label,
                    });
                }
            }
            Err(error) => skipped.push(format!("omit {}: {error}", spec.span)),
        }
    }
    let skipped_omit = !skipped.is_empty();
    for span in &proposal.restore {
        match index.resolve_span_ref(span) {
            Ok(range) => {
                let start = range.start.max(active.start);
                let end = range.end.min(active.end);
                if start >= end {
                    skipped.push(format!("restore {span}: outside active history"));
                    continue;
                }
                let available = MsgRange::new(start, end);
                if available != range {
                    skipped.push(format!("restore {span} clipped to [{start},{end})"));
                }
                restore_ranges.push(available);
            }
            Err(error) => skipped.push(format!("restore {span}: {error}")),
        }
    }

    if omit_ranges.is_empty() && restore_ranges.is_empty() {
        bail!(
            "no span in the proposal addresses this conversation{}",
            if skipped.is_empty() {
                String::new()
            } else {
                format!(": {}", skipped.join("; "))
            }
        );
    }

    Ok(ResolvedProposal {
        omit_ranges,
        restore_ranges,
        omitted_labels,
        skipped,
        skipped_omit,
        clamped,
    })
}

pub(crate) fn parse_projection_proposal(text: &str) -> Result<ParsedProposal> {
    const OPEN: &str = "<projection-proposal>";
    const CLOSE: &str = "</projection-proposal>";

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawOmitItem {
        Span(String),
        Labeled {
            span: String,
            #[serde(default)]
            label: Option<String>,
        },
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RawProposal {
        #[serde(default)]
        omit: Vec<RawOmitItem>,
        #[serde(default)]
        restore: Vec<String>,
        #[serde(default)]
        omit_ranges: Vec<[usize; 2]>,
        #[serde(default)]
        rationale: Option<String>,
    }

    let validate_parsed = |parsed: RawProposal| -> Result<ParsedProposal> {
        let mut omit = Vec::with_capacity(parsed.omit.len());
        for item in parsed.omit {
            let (span, label) = match item {
                RawOmitItem::Span(s) => (s, None),
                RawOmitItem::Labeled { span, label } => (span, label),
            };
            let trimmed = span.trim();
            if trimmed.is_empty() {
                bail!("proposal omit span must not be empty");
            }
            let cleaned_label = label.as_deref().and_then(sanitize_omission_label);
            omit.push(OmitSpec {
                span: trimmed.to_string(),
                label: cleaned_label,
            });
        }

        let mut restore = Vec::with_capacity(parsed.restore.len());
        for span in parsed.restore {
            let trimmed = span.trim();
            if trimmed.is_empty() {
                bail!("proposal restore span must not be empty");
            }
            restore.push(trimmed.to_string());
        }

        let mut ranges = Vec::with_capacity(parsed.omit_ranges.len());
        for [start, end] in parsed.omit_ranges {
            if start > end {
                bail!("invalid range [{start}, {end}): start must be < end");
            }
            if start == end {
                // Half-open [x, x) is empty; skip instead of rejecting sibling valid ranges.
                continue;
            }
            ranges.push(MsgRange::new(start, end));
        }
        if omit.is_empty() && restore.is_empty() && ranges.is_empty() {
            bail!(
                "proposal must specify at least one non-empty omit, restore, or omit_ranges entry"
            );
        }
        Ok(ParsedProposal {
            omit,
            restore,
            omit_ranges: ranges,
            rationale: parsed.rationale,
        })
    };

    fn strip_leading_fence(body: &str) -> &str {
        let trimmed = body.trim();
        if let Some(after_fence) = trimmed.strip_prefix("```") {
            after_fence
                .split_once('\n')
                .map(|(_, tail)| tail)
                .unwrap_or(after_fence)
                .trim_start()
        } else {
            trimmed
        }
    }

    let validate_block = |body: &str| -> Result<ParsedProposal> {
        let raw = strip_leading_fence(body);
        let raw = raw.trim().strip_suffix("```").unwrap_or(raw).trim();
        let parsed: RawProposal = serde_json::from_str(raw)?;
        validate_parsed(parsed)
    };

    // Only accept an unclosed `<projection-proposal>` when the JSON object
    // itself is complete and followed solely by closing-tag-like noise
    // (e.g. `</proposal>` or leaked DSML closing tags) or a closing code fence.
    let is_closing_tag_tail = |tail: &str| -> bool {
        let mut rest = tail.trim();
        if let Some(after_fence) = rest.strip_prefix("```") {
            rest = after_fence.trim();
        }
        if rest.is_empty() {
            return false;
        }
        while !rest.is_empty() {
            let Some(after_open) = rest.strip_prefix("</") else {
                return false;
            };
            let Some(end_idx) = after_open.find('>') else {
                return false;
            };
            let inner = &after_open[..end_idx];
            if inner.trim().is_empty() || inner.contains('<') {
                return false;
            }
            rest = after_open[end_idx + 1..].trim();
        }
        true
    };

    let close_positions: Vec<usize> = text.match_indices(CLOSE).map(|(idx, _)| idx).collect();
    for (i, &close_idx) in close_positions.iter().enumerate().rev() {
        let segment_start = if i > 0 {
            close_positions[i - 1] + CLOSE.len()
        } else {
            0
        };
        let segment = &text[segment_start..close_idx];
        let mut segment_error: Option<anyhow::Error> = None;
        for (open_rel, _) in segment.rmatch_indices(OPEN) {
            let body = &segment[open_rel + OPEN.len()..];
            match validate_block(body) {
                Ok(proposal) => return Ok(proposal),
                Err(err) => {
                    if segment_error.is_none() {
                        segment_error = Some(err);
                    }
                }
            }
        }
        if let Some(err) = segment_error {
            return Err(err);
        }
    }

    if let Some((open_idx, _)) = text.rmatch_indices(OPEN).next() {
        let raw = strip_leading_fence(&text[open_idx + OPEN.len()..]);
        let mut stream = serde_json::Deserializer::from_str(raw).into_iter::<RawProposal>();
        if let Some(Ok(parsed)) = stream.next() {
            let tail = &raw[stream.byte_offset()..];
            if is_closing_tag_tail(tail) {
                return validate_parsed(parsed);
            }
        }
        bail!("unclosed <projection-proposal> tag");
    }
    bail!("missing <projection-proposal> tag")
}

pub(crate) fn format_omitted_spans(ranges: &[MsgRange]) -> String {
    if ranges.is_empty() {
        return "none".to_string();
    }
    if ranges.len() <= COMPACT_SPANS_THRESHOLD {
        return format_compact_spans(ranges);
    }
    let total_omitted: usize = ranges.iter().map(MsgRange::len).sum();
    let first = ranges.first().expect("non-empty ranges");
    let last = ranges.last().expect("non-empty ranges");
    format!(
        "{} spans ([#{},#{}), {} message{})",
        ranges.len(),
        first.start,
        last.end,
        total_omitted,
        if total_omitted == 1 { "" } else { "s" }
    )
}

pub(crate) struct ActiveWindowCatalog {
    pub text: String,
    pub candidate_count: usize,
    compact_blocks: Option<usize>,
    pub max_combined_omitted: Vec<MsgRange>,
}

#[cfg(test)]
pub(crate) fn build_active_window_catalog(
    raw_tail: &[Value],
    active_start: usize,
    omitted: &[MsgRange],
    omitted_labels: &[OmittedLabel],
    protected_tail_start: usize,
    confirmed_plan: bool,
) -> ActiveWindowCatalog {
    let index = ConversationIndex::build_with_base(raw_tail, active_start);
    build_active_window_catalog_with_index(
        raw_tail,
        active_start,
        omitted,
        omitted_labels,
        protected_tail_start,
        confirmed_plan,
        false,
        &index,
    )
}

#[allow(clippy::too_many_arguments)] // 投影区间、标签、触发器与预算各自独立，合并成结构体会掩盖调用方差异
pub(crate) fn build_active_window_catalog_with_index(
    raw_tail: &[Value],
    active_start: usize,
    omitted: &[MsgRange],
    omitted_labels: &[OmittedLabel],
    protected_tail_start: usize,
    confirmed_plan: bool,
    show_restorable_omitted: bool,
    index: &ConversationIndex,
) -> ActiveWindowCatalog {
    const DETAIL_MAX_ENTRIES: usize = 256;
    const DETAIL_MAX_CHARS: usize = 24_000;
    const COMPACT_MAX_CHARS: usize = 64_000;

    let history_end = active_start.saturating_add(raw_tail.len());
    let normalized_omitted = normalize_ranges(omitted, active_start, history_end);
    let gate1_eligible = if active_start < history_end {
        filter_unforgettable_and_align(
            raw_tail,
            active_start,
            &[MsgRange::new(active_start, history_end)],
            protected_tail_start,
            confirmed_plan,
        )
    } else {
        Vec::new()
    };
    let mut combined = normalized_omitted.clone();
    combined.extend_from_slice(&gate1_eligible);
    let max_combined_omitted = normalize_ranges(&combined, active_start, history_end);

    let mut out = String::new();
    let mut out_chars = 0usize;
    let mut rendered_entries = 0usize;
    let mut truncated_entries = 0usize;
    let mut candidate_count = 0usize;
    let mut rel_idx = 0usize;
    let mut range_idx = 0usize;
    let mut eligible_idx = 0usize;

    while rel_idx < raw_tail.len() {
        let abs_idx = active_start.saturating_add(rel_idx);
        if let Some(range) = normalized_omitted.get(range_idx)
            && abs_idx == range.start
        {
            let rel_end = (range.end - active_start).min(raw_tail.len());
            let abs_end = active_start.saturating_add(rel_end);
            let count = rel_end.saturating_sub(rel_idx);
            let lines = format_omitted_catalog_lines(
                index,
                MsgRange::new(abs_idx, abs_end),
                count,
                omitted_labels,
                show_restorable_omitted,
            );
            let mut rendered_any = false;
            let mut range_truncated = false;
            for line in lines {
                let line_chars = line.chars().count();
                if rendered_entries < DETAIL_MAX_ENTRIES
                    && out_chars + line_chars <= DETAIL_MAX_CHARS
                {
                    out.push_str(&line);
                    out_chars += line_chars;
                    rendered_any = true;
                } else {
                    range_truncated = true;
                    break;
                }
            }
            if rendered_any {
                rendered_entries += 1;
            } else {
                truncated_entries += 1;
            }
            if range_truncated {
                truncated_entries += 1;
            }
            rel_idx = rel_end;
            range_idx += 1;
            continue;
        }

        let msg = &raw_tail[rel_idx];
        while gate1_eligible
            .get(eligible_idx)
            .is_some_and(|r| r.end <= abs_idx)
        {
            eligible_idx += 1;
        }
        let is_candidate = gate1_eligible
            .get(eligible_idx)
            .is_some_and(|r| r.contains(abs_idx));
        if is_candidate {
            candidate_count += 1;
        }
        if rendered_entries < DETAIL_MAX_ENTRIES {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("unknown");
            let tag = if is_candidate {
                "candidate"
            } else {
                "protected"
            };
            let tokens = estimate_messages_tokens(std::slice::from_ref(msg));
            let max_preview = if is_candidate { 96 } else { 48 };
            let summary = summarize_catalog_entry(msg, max_preview);
            let id_prefix = index
                .id_at(abs_idx)
                .map(|id| format!("{id} "))
                .unwrap_or_default();
            let line = format!("{id_prefix}#{abs_idx} {role} [{tag}] ~{tokens}tok: {summary}\n");
            let line_chars = line.chars().count();
            if out_chars + line_chars <= DETAIL_MAX_CHARS {
                out.push_str(&line);
                out_chars += line_chars;
                rendered_entries += 1;
            } else {
                truncated_entries += 1;
            }
        } else {
            truncated_entries += 1;
        }
        rel_idx += 1;
    }

    if truncated_entries == 0 {
        return ActiveWindowCatalog {
            text: out,
            compact_blocks: None,
            candidate_count,
            max_combined_omitted,
        };
    }

    // Compact range-anchor catalog: when the per-message listing exceeds the
    // detail threshold (256 entries / 24KB), collapse non-candidate history
    // stretches and group contiguous candidate runs into pair-safe
    // `T<n>.<m>` / `[#start,#end)` chunks within the 64KB hard ceiling.
    let (compact, blocks) = build_compact_range_catalog(
        raw_tail,
        active_start,
        index,
        &normalized_omitted,
        omitted_labels,
        &gate1_eligible,
        candidate_count,
        show_restorable_omitted,
        COMPACT_MAX_CHARS,
    );
    ActiveWindowCatalog {
        text: compact,
        compact_blocks: Some(blocks),
        candidate_count,
        max_combined_omitted,
    }
}

fn format_omitted_catalog_lines(
    index: &ConversationIndex,
    range: MsgRange,
    count: usize,
    omitted_labels: &[OmittedLabel],
    show_restorable_omitted: bool,
) -> Vec<String> {
    let timeline = label_entries_for_range(omitted_labels, range);
    let restorable = if show_restorable_omitted {
        ", restorable"
    } else {
        ""
    };
    let span_prefix = index
        .format_range(range)
        .map(|span| format!("{span} "))
        .unwrap_or_default();
    let header = format!(
        "{span_prefix}[#{},#{}) [omitted{restorable}] ({count} message{})",
        range.start,
        range.end,
        if count == 1 { "" } else { "s" }
    );
    if timeline.entries.len() <= MULTILINE_LABEL_THRESHOLD {
        let mut unique: Vec<&str> = Vec::new();
        for entry in &timeline.entries {
            if !unique.contains(&entry.label.as_str()) {
                unique.push(&entry.label);
            }
        }
        let suffix = if unique.is_empty() {
            String::new()
        } else {
            format!(" — {}", unique.join("; "))
        };
        return vec![format!("{header}{suffix}\n")];
    }

    let mut lines = vec![format!("{header}\n")];
    for entry in &timeline.entries {
        let span = index
            .format_range(entry.range)
            .map(|span| format!("{span} "))
            .unwrap_or_default();
        lines.push(format!(
            "  - {span}[#{},#{}) — {}\n",
            entry.range.start, entry.range.end, entry.label
        ));
    }
    if timeline.omitted > 0 {
        lines.push(format!("  - ... (+{} labels omitted)\n", timeline.omitted));
    }
    lines
}

fn subtract_omitted_from_runs(runs: &[MsgRange], omitted: &[MsgRange]) -> Vec<MsgRange> {
    if runs.is_empty() || omitted.is_empty() {
        return runs.to_vec();
    }
    let mut out = Vec::new();
    let mut om_idx = 0usize;
    for &run in runs {
        let mut cur = run.start;
        while om_idx < omitted.len() && omitted[om_idx].end <= cur {
            om_idx += 1;
        }
        let mut scan = om_idx;
        while scan < omitted.len() && omitted[scan].start < run.end {
            let om = omitted[scan];
            if om.start > cur {
                out.push(MsgRange::new(cur, om.start.min(run.end)));
            }
            cur = cur.max(om.end);
            if cur >= run.end {
                break;
            }
            scan += 1;
        }
        if cur < run.end {
            out.push(MsgRange::new(cur, run.end));
        }
    }
    out
}

fn split_candidate_run_pair_safe(
    raw_tail: &[Value],
    active_start: usize,
    run: MsgRange,
    target_chunk_msgs: usize,
) -> Vec<MsgRange> {
    if run.len() <= target_chunk_msgs {
        return vec![run];
    }
    let mut chunks = Vec::new();
    let mut open_tool_ids: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    let mut chunk_start = run.start;
    let mut chunk_tokens = 0usize;

    for abs_idx in run.start..run.end {
        let msg = &raw_tail[abs_idx - active_start];
        chunk_tokens =
            chunk_tokens.saturating_add(estimate_messages_tokens(std::slice::from_ref(msg)));
        let mut has_assistant_text = false;
        let is_assistant = msg.get("role").and_then(Value::as_str) == Some("assistant");
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("tool_use") => {
                        if let Some(id) = block.get("id").and_then(Value::as_str)
                            && !id.is_empty()
                        {
                            *open_tool_ids.entry(id.to_string()).or_insert(0) += 1;
                        }
                    }
                    Some("tool_result") => {
                        if let Some(id) = block.get("tool_use_id").and_then(Value::as_str)
                            && let Some(count) = open_tool_ids.get_mut(id)
                        {
                            if *count <= 1 {
                                open_tool_ids.remove(id);
                            } else {
                                *count -= 1;
                            }
                        }
                    }
                    Some("text")
                        if is_assistant
                            && block
                                .get("text")
                                .and_then(Value::as_str)
                                .is_some_and(|t| !t.trim().is_empty()) =>
                    {
                        has_assistant_text = true;
                    }
                    _ => {}
                }
            }
        } else if is_assistant
            && msg
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.trim().is_empty())
        {
            has_assistant_text = true;
        }

        let next_idx = abs_idx + 1;
        let chunk_len = next_idx - chunk_start;
        let at_milestone = has_assistant_text && chunk_len >= 4 && chunk_tokens >= 6_000;
        if open_tool_ids.is_empty() && (chunk_len >= target_chunk_msgs || at_milestone) {
            chunks.push(MsgRange::new(chunk_start, next_idx));
            chunk_start = next_idx;
            chunk_tokens = 0;
        }
    }

    if chunk_start < run.end {
        chunks.push(MsgRange::new(chunk_start, run.end));
    }
    chunks
}

fn extract_anchor_preview(msg: &Value, max_chars: usize) -> String {
    match msg.get("content") {
        Some(Value::String(text)) if !text.trim().is_empty() => compact_preview(text, max_chars),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    return compact_preview(text, max_chars);
                }
            }
            summarize_catalog_entry(msg, max_chars)
        }
        _ => summarize_catalog_entry(msg, max_chars),
    }
}

fn render_candidate_chunk(
    raw_tail: &[Value],
    active_start: usize,
    index: &ConversationIndex,
    chunk: MsgRange,
) -> String {
    let rel_start = chunk.start - active_start;
    let rel_end = chunk.end - active_start;
    let slice = &raw_tail[rel_start..rel_end];
    let tokens = estimate_messages_tokens(slice);
    let span_prefix = index
        .format_range(chunk)
        .map(|span| format!("{span} "))
        .unwrap_or_default();
    if slice.len() == 1 {
        let msg = &slice[0];
        let summary = summarize_catalog_entry(msg, 72);
        return format!(
            "{span_prefix}[#{},#{}) [candidate] (1 msg, ~{tokens}tok): {summary}\n",
            chunk.start, chunk.end
        );
    }

    let mut tool_counts: std::collections::BTreeMap<&str, usize> =
        std::collections::BTreeMap::new();
    for msg in slice {
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && let Some(name) = block.get("name").and_then(Value::as_str)
                {
                    *tool_counts.entry(name).or_insert(0) += 1;
                }
            }
        }
    }
    let mut top_tools: Vec<(&str, usize)> = tool_counts.into_iter().collect();
    top_tools.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let tools_suffix = if top_tools.is_empty() {
        String::new()
    } else {
        let rendered = top_tools
            .into_iter()
            .take(3)
            .map(|(name, count)| format!("{name}x{count}"))
            .collect::<Vec<_>>()
            .join(" ");
        format!(", {rendered}")
    };

    let first_anchor = extract_anchor_preview(&slice[0], 36);
    let last_anchor = extract_anchor_preview(&slice[slice.len() - 1], 36);
    if first_anchor == last_anchor {
        format!(
            "{span_prefix}[#{},#{}) [candidate] ({} msgs, ~{tokens}tok{tools_suffix}): {first_anchor}\n",
            chunk.start,
            chunk.end,
            slice.len()
        )
    } else {
        format!(
            "{span_prefix}[#{},#{}) [candidate] ({} msgs, ~{tokens}tok{tools_suffix}): {first_anchor} -> {last_anchor}\n",
            chunk.start,
            chunk.end,
            slice.len()
        )
    }
}

#[derive(Debug, Clone)]
struct CatalogBlock {
    start: usize,
    end: usize,
    text: String,
    /// 0 = candidate, 1 = labeled omitted/protected anchor, 2 = aggregate.
    priority: u8,
    chars: usize,
}

impl CatalogBlock {
    fn new(start: usize, end: usize, text: String, priority: u8) -> Self {
        let chars = text.chars().count();
        Self {
            start,
            end: end.max(start.saturating_add(1)),
            text,
            priority,
            chars,
        }
    }
}

fn catalog_message_block(
    raw_tail: &[Value],
    active_start: usize,
    index: &ConversationIndex,
    idx: usize,
) -> CatalogBlock {
    CatalogBlock::new(
        idx,
        idx + 1,
        catalog_message_line(raw_tail, active_start, index, idx),
        1,
    )
}

fn push_protected_run(
    blocks: &mut Vec<CatalogBlock>,
    raw_tail: &[Value],
    active_start: usize,
    index: &ConversationIndex,
    start: usize,
    end: usize,
) {
    if start >= end {
        return;
    }
    if end == start + 1 {
        blocks.push(catalog_message_block(raw_tail, active_start, index, start));
        return;
    }
    let prefix = index
        .format_range(MsgRange::new(start, end))
        .map(|span| format!("{span} "))
        .unwrap_or_default();
    blocks.push(CatalogBlock::new(
        start,
        end,
        format!(
            "{prefix}[#{start},#{end}) [protected history] ({} protected msgs)\n",
            end - start
        ),
        2,
    ));
}

fn catalog_message_line(
    raw_tail: &[Value],
    active_start: usize,
    index: &ConversationIndex,
    idx: usize,
) -> String {
    let msg = &raw_tail[idx - active_start];
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("unknown");
    let tokens = estimate_messages_tokens(std::slice::from_ref(msg));
    let summary = summarize_catalog_entry(msg, 48);
    let id_prefix = index
        .id_at(idx)
        .map(|id| format!("{id} "))
        .unwrap_or_default();
    format!("{id_prefix}#{idx} {role} [protected] ~{tokens}tok: {summary}\n")
}

#[allow(clippy::too_many_arguments)] // gap 渲染需要完整投影上下文与标签/预算开关
fn render_non_candidate_gap(
    raw_tail: &[Value],
    active_start: usize,
    index: &ConversationIndex,
    gap_start: usize,
    gap_end: usize,
    normalized_omitted: &[MsgRange],
    omitted_labels: &[OmittedLabel],
    show_restorable_omitted: bool,
    keep_anchor: bool,
) -> Vec<CatalogBlock> {
    if gap_start >= gap_end {
        return Vec::new();
    }
    let mut omitted_ranges = Vec::new();
    let mut protected_indices = Vec::new();
    let mut abs = gap_start;
    let mut om_idx = normalized_omitted.partition_point(|r| r.end <= gap_start);
    while abs < gap_end {
        if let Some(om) = normalized_omitted.get(om_idx)
            && abs >= om.start
            && abs < om.end
        {
            let end = om.end.min(gap_end);
            omitted_ranges.push(MsgRange::new(abs, end));
            abs = end;
            om_idx += 1;
            continue;
        }
        protected_indices.push(abs);
        abs += 1;
    }

    let mut blocks = Vec::new();
    for range in &omitted_ranges {
        let timeline = label_entries_for_range(omitted_labels, *range);
        let priority = if timeline.entries.is_empty() { 2 } else { 1 };
        let text = format_omitted_catalog_lines(
            index,
            *range,
            range.len(),
            omitted_labels,
            show_restorable_omitted,
        )
        .concat();
        if !text.is_empty() {
            blocks.push(CatalogBlock::new(range.start, range.end, text, priority));
        }
    }

    let anchor_idx = if keep_anchor {
        protected_indices
            .iter()
            .rev()
            .copied()
            .find(|&idx| {
                crate::session::compaction_cut::is_real_user_message(&raw_tail[idx - active_start])
            })
            .or_else(|| protected_indices.last().copied())
    } else {
        None
    };
    let push_protected_group = |blocks: &mut Vec<CatalogBlock>, indices: &[usize]| {
        if indices.is_empty() {
            return;
        }
        let mut run_start = indices[0];
        let mut run_end = run_start + 1;
        for &idx in &indices[1..] {
            if idx == run_end {
                run_end += 1;
            } else {
                push_protected_run(blocks, raw_tail, active_start, index, run_start, run_end);
                run_start = idx;
                run_end = idx + 1;
            }
        }
        push_protected_run(blocks, raw_tail, active_start, index, run_start, run_end);
    };

    let before_end = anchor_idx.unwrap_or(gap_end);
    let before: Vec<usize> = protected_indices
        .iter()
        .copied()
        .filter(|&idx| idx < before_end)
        .collect();
    push_protected_group(&mut blocks, &before);

    if let Some(idx) = anchor_idx {
        blocks.push(catalog_message_block(raw_tail, active_start, index, idx));
    }

    let after: Vec<usize> = protected_indices
        .iter()
        .copied()
        .filter(|&idx| anchor_idx.is_none_or(|anchor| idx > anchor))
        .collect();
    push_protected_group(&mut blocks, &after);
    blocks
}

fn render_candidate_lines(
    raw_tail: &[Value],
    active_start: usize,
    index: &ConversationIndex,
    active_runs: &[MsgRange],
    target_chunk_msgs: usize,
) -> Vec<CatalogBlock> {
    let mut blocks = Vec::new();
    for run in active_runs {
        for chunk in split_candidate_run_pair_safe(raw_tail, active_start, *run, target_chunk_msgs)
        {
            blocks.push(CatalogBlock::new(
                chunk.start,
                chunk.end,
                render_candidate_chunk(raw_tail, active_start, index, chunk),
                0,
            ));
        }
    }
    blocks
}

#[allow(clippy::too_many_arguments)] // compact 预算、标签与候选区间都是独立输入
fn build_compact_range_catalog(
    raw_tail: &[Value],
    active_start: usize,
    index: &ConversationIndex,
    normalized_omitted: &[MsgRange],
    omitted_labels: &[OmittedLabel],
    gate1_eligible: &[MsgRange],
    candidate_count: usize,
    show_restorable_omitted: bool,
    max_chars: usize,
) -> (String, usize) {
    let history_end = active_start.saturating_add(raw_tail.len());
    let active_runs = subtract_omitted_from_runs(gate1_eligible, normalized_omitted);
    let line_budget = max_chars.saturating_sub(256).max(1);
    let candidate_budget = line_budget.saturating_mul(2) / 3;

    let mut target_chunk_msgs = (candidate_count / 256).max(12);
    let mut candidate_blocks = render_candidate_lines(
        raw_tail,
        active_start,
        index,
        &active_runs,
        target_chunk_msgs,
    );
    loop {
        let candidate_chars: usize = candidate_blocks.iter().map(|block| block.chars).sum();
        if candidate_chars <= candidate_budget || target_chunk_msgs >= candidate_count.max(1) {
            break;
        }
        target_chunk_msgs = target_chunk_msgs.saturating_mul(2);
        candidate_blocks = render_candidate_lines(
            raw_tail,
            active_start,
            index,
            &active_runs,
            target_chunk_msgs,
        );
    }

    let total_candidates = candidate_blocks.len();
    let mut all_blocks = candidate_blocks;
    let mut cursor = active_start;
    for run in &active_runs {
        if cursor < run.start {
            all_blocks.extend(render_non_candidate_gap(
                raw_tail,
                active_start,
                index,
                cursor,
                run.start,
                normalized_omitted,
                omitted_labels,
                show_restorable_omitted,
                true,
            ));
        }
        cursor = run.end;
    }
    if cursor < history_end {
        all_blocks.extend(render_non_candidate_gap(
            raw_tail,
            active_start,
            index,
            cursor,
            history_end,
            normalized_omitted,
            omitted_labels,
            show_restorable_omitted,
            true,
        ));
    }

    let mut selected: Vec<CatalogBlock> = Vec::new();
    let mut used_chars = 0usize;
    let mut dropped_blocks = 0usize;
    let mut dropped_candidates = 0usize;
    let mut dropped_range: Option<(usize, usize)> = None;
    for priority in [0u8, 1, 2] {
        let mut candidates: Vec<&CatalogBlock> = all_blocks
            .iter()
            .filter(|block| block.priority == priority)
            .collect();
        // Prefer the newest context when a priority class cannot fit: the
        // catalog exists so the curator can reason about the current stage,
        // and dropping the latest chunks would invert that purpose. Blocks
        // stay atomic, so a multi-line omitted timeline is selected or
        // dropped as a whole and never reversed internally.
        candidates.reverse();
        for block in candidates {
            let limit = if priority == 0 {
                candidate_budget
            } else {
                line_budget
            };
            if used_chars.saturating_add(block.chars) <= limit {
                selected.push(block.clone());
                used_chars += block.chars;
            } else {
                dropped_blocks += 1;
                if priority == 0 {
                    dropped_candidates += 1;
                }
                dropped_range = Some(match dropped_range {
                    Some((start, end)) => (start.min(block.start), end.max(block.end)),
                    None => (block.start, block.end),
                });
            }
        }
    }
    selected.sort_by_key(|block| (block.start, block.priority));

    let mut out = String::new();
    for block in selected {
        out.push_str(&block.text);
    }
    if dropped_blocks > 0 {
        let (first, last) = dropped_range.unwrap_or((active_start, active_start));
        out.push_str(&format!(
            "...[catalog truncated: {dropped_blocks} blocks omitted ({dropped_candidates} candidate blocks); {candidate_count} candidates total; dropped range [#{first},#{last})]...\n"
        ));
    }
    (out, total_candidates - dropped_candidates)
}

fn summarize_catalog_entry(msg: &Value, max_chars: usize) -> String {
    match msg.get("content") {
        Some(Value::String(text)) => compact_preview(text, max_chars),
        Some(Value::Array(blocks)) => {
            let text_limit = max_chars.min(48);
            let mut parts = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                        if !text.trim().is_empty() {
                            parts.push(format!("text({})", compact_preview(text, text_limit)));
                        }
                    }
                    Some("tool_use") => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                        parts.push(format!("call:{name}"));
                    }
                    Some("tool_result") => {
                        let tool_name = block
                            .get("_mink")
                            .and_then(|m| m.get("tool_name"))
                            .and_then(Value::as_str)
                            .unwrap_or("result");
                        let len = block
                            .get("content")
                            .and_then(Value::as_str)
                            .map_or(0, str::len);
                        parts.push(format!("result:{tool_name}({len}B)"));
                    }
                    Some("tool_attachment") => parts.push("image".to_string()),
                    _ => {}
                }
            }
            if parts.is_empty() {
                "<empty>".to_string()
            } else {
                compact_preview(&parts.join(", "), max_chars)
            }
        }
        _ => "<empty>".to_string(),
    }
}

fn compact_preview(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = single_line.chars().take(max_chars).collect();
    if single_line.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

pub(crate) fn build_curator_prompt(
    trigger: &str,
    reason: &str,
    focus: Option<&str>,
    catalog: &str,
    can_use_session_read_tools: bool,
) -> String {
    let focus_line = focus
        .filter(|f| !f.trim().is_empty())
        .map(|f| format!("\nFocus constraint: {f}"))
        .unwrap_or_default();
    let inspection_rule = if can_use_session_read_tools {
        "Prefer a direct one-turn proposal. Only call `Read` or `Grep` to resolve material uncertainty via `session://current/turns`, `session://current/turn/<id>`, `session://current/history` or `session://current/plan`. For ambiguous [omitted, restorable] history, locate the precise `T<n>` span first."
    } else {
        "Do NOT call any tools; directly output `<projection-proposal>...</projection-proposal>` in 1 turn based on the catalog below."
    };
    let restore_rule = if trigger == "auto_threshold" {
        "Do NOT emit `restore`: this pass may only shrink the view. Folded history comes back only on an explicit SelectProjection request."
    } else {
        "Use `restore` only when Reason/Focus explicitly needs previously `[omitted]` / `[omitted, restorable]` details brought back verbatim into active context (inspect `session://current/turn/<id>` first if unsure). Restore the narrowest useful span; do not restore a wide range just because it carries a label."
    };

    format!(
        "<context-curator-request trigger=\"{trigger}\">\n\
        Select history spans to omit or restore in the active view.\n\
        Reason: {reason}{focus_line}\n\n\
        Addressing:\n\
        - `T<turn>` addresses an entire completed turn (the user prompt `T<turn>.0` plus all its steps). `T<turn>.<step>` addresses one protocol-atomic step (paired `tool_use` + `tool_result` share the same step ID).\n\
        - Copy exact endpoints from the catalog or inspected history. Spans are inclusive: e.g. `\"T1..T3\"`, `\"T4.1..T4.6\"`, `\"T2\"`.\n\
        - Each `omit` entry may be a span string (`\"T1..T3\"`) or a labeled object (`{{\"span\":\"T1..T3\",\"label\":\"short topic summary\"}}`). Label the phase topic plus its key output or conclusion. Avoid vague labels like `continue fixing`.\n\n\
        Rules:\n\
        - You are only selecting spans to omit or restore; do NOT execute tasks mentioned in Reason/Focus, do NOT call plan/todo tools, and do NOT call SelectProjection.\n\
        - Choose only `[candidate]` spans whose conclusions are superseded or already captured in later messages. Earlier completed turns (`T1`, `T2`, ...) may be folded in full when no longer needed; never omit `[protected]` entries or split a `call:*`/`result:*` pair.\n\
        - {restore_rule}\n\
        - Do not treat \"the next step will report it\" as \"already recorded\": if the Reason or Focus constraint promises numbers, paths, or verification results that exist only inside a `[candidate]` range, keep that range.\n\
        - Prefer folding large leftover `[candidate]` runs from earlier finished turns. Group adjacent candidates by completed phase, usually 1-3 spans. Do not recap the catalog. Limit rationale to one sentence.\n\
        - {inspection_rule}\n\
        - Respond with one `<projection-proposal>{{\"omit\":[{{\"span\":\"T1..T2\",\"label\":\"brief summary\"}}],\"restore\":[],\"rationale\":\"...\"}}</projection-proposal>` block (`restore` may be omitted when empty).\n\n\
        Active window catalog:\n\
        {catalog}\
        </context-curator-request>"
    )
}

#[derive(Debug, Clone)]
pub(crate) enum CuratorOutcome {
    Updated(ProjectionProposalResult),
    Unchanged { reason: String },
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_fork_projection_curator(
    parent_ctx: &Arc<AgentSharedContext>,
    trigger: &str,
    reason: &str,
    focus: Option<&str>,
    parent_prefix: Arc<(String, Vec<Value>)>,
    inflight_tool_results: Option<Value>,
    protected_tail_start: usize,
    closure_check_end: usize,
    before_tokens: usize,
    main_request: MainRequestShape<'_>,
    todo_state: Option<&TodoCandidateState<'_>>,
    model: &str,
    round_deadline: Option<Instant>,
    budget_check: Option<Arc<dyn Fn() -> Result<()> + Send + Sync>>,
) -> Result<CuratorOutcome> {
    if parent_ctx.cancel.is_cancelled() || parent_ctx.interrupt.is_set() {
        return Err(CompactionInterrupted::error());
    }
    if shared_deadline_expired(round_deadline) {
        return Err(CompactionDeadlineExpired::error());
    }
    if let Some(check) = &budget_check {
        check()?;
    }

    let state = parent_ctx.stores.compaction.current_state()?;
    let raw_tail = parent_ctx
        .stores
        .store
        .lines_from(state.active_start)
        .await?;
    let history_end = state.active_start.saturating_add(raw_tail.len());
    let effective_tail = protected_tail_start.clamp(state.active_start, history_end);
    let index = parent_ctx
        .stores
        .compaction
        .build_conversation_index(state.active_start, &raw_tail)
        .await?;
    let confirmed_plan = parent_ctx.stores.plan_store.has_confirmed_plan()?;
    let show_restorable_omitted = trigger == "model_tool";
    let catalog = build_active_window_catalog_with_index(
        &raw_tail,
        state.active_start,
        &state.omitted_ranges,
        &state.omitted_labels,
        effective_tail,
        confirmed_plan,
        show_restorable_omitted,
        &index,
    );
    let (mode, blocks) = match catalog.compact_blocks {
        Some(blocks) => ("compact", blocks),
        None => ("detail", catalog.candidate_count),
    };
    let describe = |reason: &str| {
        format!(
            "{reason}; catalog={mode}, candidates={}, blocks={blocks}",
            catalog.candidate_count
        )
    };
    let emit_guard_unchanged = |reason: &str| {
        parent_ctx.log_event(crate::events::EventLog::ContextProjection {
            trigger: trigger.to_string(),
            outcome: crate::events::projection_outcome::UNCHANGED.to_string(),
            view_generation: state.view_generation,
            before_tokens,
            after_tokens: before_tokens,
            omitted_ranges: Vec::new(),
            curator_session_id: None,
            duration_ms: Some(0),
            detail: Some(describe(reason)),
        });
    };
    // When `model_tool` runs with existing omitted spans, the curator may
    // explicitly `restore` history verbatim even if no new candidates shrink
    // the window, so skip the shrink-only pre-fork short-circuits.
    let can_restore_omitted = trigger == "model_tool" && !state.omitted_ranges.is_empty();
    if catalog.candidate_count == 0 && !can_restore_omitted {
        let reason = "no eligible candidate messages".to_string();
        emit_guard_unchanged(&reason);
        return Ok(CuratorOutcome::Unchanged { reason });
    }
    if !can_restore_omitted {
        let floor = crate::session::compaction::projection_token_floor(
            state.active_start,
            &raw_tail,
            &catalog.max_combined_omitted,
            main_request,
        )?;
        if let Some(reason) =
            ProjectionGate::for_proposal(trigger, false).rejection(before_tokens, floor, true)
        {
            emit_guard_unchanged(&reason);
            return Ok(CuratorOutcome::Unchanged { reason });
        }
    }

    let can_use_session_read_tools = parent_ctx.tools.tool_surface.has_wire("Read")
        || parent_ctx.tools.tool_surface.has_wire("Grep");
    let prompt = build_curator_prompt(
        trigger,
        reason,
        focus,
        &catalog.text,
        can_use_session_read_tools,
    );

    let seq = CURATOR_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let child_session_id = format!("curator-{nanos:x}-{seq}");

    let started_at = Instant::now();
    let now = started_at;
    let curator_cap = now + Duration::from_secs(CURATOR_TIMEOUT_SECS as u64);
    let child_deadline = round_deadline.map_or(curator_cap, |d| d.min(curator_cap));
    let child_cancel = parent_ctx.cancel.linked_child_token();

    let emit_projection_event = |outcome: &str,
                                 view_generation: u64,
                                 before_tokens: usize,
                                 after_tokens: usize,
                                 omitted_ranges: Vec<[usize; 2]>,
                                 detail: Option<String>| {
        let event = crate::events::EventLog::ContextProjection {
            trigger: trigger.to_string(),
            outcome: outcome.to_string(),
            view_generation,
            before_tokens,
            after_tokens,
            omitted_ranges,
            curator_session_id: Some(child_session_id.clone()),
            duration_ms: Some(u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)),
            detail: detail.map(|reason| describe(&reason)),
        };
        parent_ctx.log_event(event.clone());
        if outcome == crate::events::projection_outcome::COMMITTED
            && !parent_ctx.delegation.is_sub_agent
            && let Ok(payload) = serde_json::to_value(&event)
        {
            parent_ctx
                .io
                .display
                .render_extension("context_projection", payload);
        }
    };

    let watcher_cancel = child_cancel.clone();
    let cleanup_cancel = child_cancel.clone();
    let interrupt = parent_ctx.interrupt.clone();
    let watcher = tokio::spawn(async move {
        tokio::select! {
            _ = interrupt.notified() => {
                watcher_cancel.cancel();
            }
            _ = watcher_cancel.cancelled() => {}
        }
    });
    struct CuratorWatcherGuard {
        watcher: tokio::task::JoinHandle<()>,
        cancel: crate::cancel::CancellationToken,
    }
    impl Drop for CuratorWatcherGuard {
        fn drop(&mut self) {
            self.watcher.abort();
            self.cancel.cancel();
        }
    }
    let _watcher_guard = CuratorWatcherGuard {
        watcher,
        cancel: cleanup_cancel,
    };

    let deadline_instant = tokio::time::Instant::from_std(child_deadline);
    let executor = match tokio::time::timeout_at(
        deadline_instant,
        SubAgentExecutor::new_fork_curator(
            parent_ctx.clone(),
            child_session_id.clone(),
            child_cancel,
            parent_prefix,
            Arc::new(CuratorSessionResourceGate),
            inflight_tool_results.into_iter().collect(),
            CURATOR_MAX_TURNS,
            CURATOR_TIMEOUT_SECS,
            budget_check,
        ),
    )
    .await
    {
        Ok(Ok(executor)) => executor,
        Ok(Err(error)) => {
            if parent_ctx.cancel.is_cancelled() || parent_ctx.interrupt.is_set() {
                return Err(CompactionInterrupted::error());
            }
            if shared_deadline_expired(round_deadline) {
                return Err(CompactionDeadlineExpired::error());
            }
            return Err(error);
        }
        Err(_elapsed) => {
            if parent_ctx.cancel.is_cancelled() || parent_ctx.interrupt.is_set() {
                return Err(CompactionInterrupted::error());
            }
            if shared_deadline_expired(round_deadline) {
                return Err(CompactionDeadlineExpired::error());
            }
            emit_projection_event(
                "timed_out",
                state.view_generation,
                before_tokens,
                before_tokens,
                Vec::new(),
                Some("curator setup timed out".to_string()),
            );
            return Ok(CuratorOutcome::Unchanged {
                reason: "curator setup timed out".to_string(),
            });
        }
    };

    let result = executor
        .execute_curator_turn(prompt, Some(deadline_instant))
        .await;

    // The curator's requests already land in the parent's usage journal
    // (`UsageKind::SubAgent`); mirror them into stats.json so `/status` and the
    // web diagnostics do not under-report the session total.
    if result.usage_known {
        parent_ctx
            .stores
            .stats
            .record_sub_agent(
                result.usage.agent_request_count,
                result.usage.total_input_tokens,
                result.usage.total_output_tokens,
                result.usage.total_cache_read_tokens,
                result.usage.total_cache_creation_tokens,
            )
            .await;
    }

    if parent_ctx.cancel.is_cancelled() || parent_ctx.interrupt.is_set() {
        return Err(CompactionInterrupted::error());
    }
    if shared_deadline_expired(round_deadline) {
        return Err(CompactionDeadlineExpired::error());
    }

    match result.status {
        SubAgentStatus::Interrupted => return Err(CompactionInterrupted::error()),
        SubAgentStatus::TimedOut => {
            emit_projection_event(
                crate::events::projection_outcome::TIMED_OUT,
                state.view_generation,
                before_tokens,
                before_tokens,
                Vec::new(),
                Some("curator timed out".to_string()),
            );
            return Ok(CuratorOutcome::Unchanged {
                reason: "curator timed out".to_string(),
            });
        }
        SubAgentStatus::Failed => {
            let reason = result
                .diagnostic
                .unwrap_or_else(|| "curator execution failed".to_string());
            emit_projection_event(
                crate::events::projection_outcome::FAILED,
                state.view_generation,
                before_tokens,
                before_tokens,
                Vec::new(),
                Some(reason.clone()),
            );
            return Ok(CuratorOutcome::Unchanged { reason });
        }
        SubAgentStatus::Succeeded => {}
    }

    let proposal = match parse_projection_proposal(&result.text) {
        Ok(proposal) => proposal,
        Err(error) => {
            let reason = format!("invalid curator proposal: {error}");
            emit_projection_event(
                "unchanged",
                state.view_generation,
                before_tokens,
                before_tokens,
                Vec::new(),
                Some(reason.clone()),
            );
            return Ok(CuratorOutcome::Unchanged { reason });
        }
    };
    let resolved = match resolve_proposal(
        &proposal,
        &index,
        MsgRange::new(state.active_start, history_end),
    ) {
        Ok(resolved) => resolved,
        Err(error) => {
            let reason = format!("invalid curator span reference: {error}");
            emit_projection_event(
                "unchanged",
                state.view_generation,
                before_tokens,
                before_tokens,
                Vec::new(),
                Some(reason.clone()),
            );
            return Ok(CuratorOutcome::Unchanged { reason });
        }
    };
    let mut skipped_note = if resolved.skipped.is_empty() {
        String::new()
    } else {
        format!(
            "; unresolved or clipped spans: {}",
            resolved.skipped.join(", ")
        )
    };

    if !resolved.clamped.is_empty() {
        skipped_note.push_str(&format!("; clamped omit: {}", resolved.clamped.join(", ")));
    }
    let commit = parent_ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::for_proposal(trigger, resolved.skipped_omit),
            &resolved.omit_ranges,
            &resolved.restore_ranges,
            &resolved.omitted_labels,
            effective_tail,
            closure_check_end,
            before_tokens,
            main_request,
            todo_state,
            model,
        )
        .await?;

    if commit.committed {
        emit_projection_event(
            crate::events::projection_outcome::COMMITTED,
            commit.generation,
            commit.before_tokens,
            commit.after_tokens,
            commit
                .omitted_ranges
                .iter()
                .map(|r| [r.start, r.end])
                .collect(),
            Some(format!("{}{}", commit.detail, skipped_note)),
        );
        Ok(CuratorOutcome::Updated(commit))
    } else {
        let reason = format!("{}{}", commit.detail, skipped_note);
        emit_projection_event(
            crate::events::projection_outcome::UNCHANGED,
            commit.generation,
            commit.before_tokens,
            commit.after_tokens,
            Vec::new(),
            Some(reason.clone()),
        );
        Ok(CuratorOutcome::Unchanged { reason })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_projection_proposal_handles_fences_last_tag_and_rejects_bad_shapes() {
        let valid = "Thinking...\n<projection-proposal>\n```json\n{\"omit_ranges\":[[1,4],[6,9]],\"rationale\":\"done\"}\n```\n</projection-proposal>";
        let parsed = parse_projection_proposal(valid).unwrap();
        assert_eq!(
            parsed.omit_ranges,
            vec![MsgRange::new(1, 4), MsgRange::new(6, 9)]
        );
        assert_eq!(parsed.rationale.as_deref(), Some("done"));

        // Last tag wins when an earlier example appears.
        let multi = "<projection-proposal>{\"omit_ranges\":[[0,1]]}</projection-proposal>\n<projection-proposal>{\"omit_ranges\":[[2,5]]}</projection-proposal>";
        assert_eq!(
            parse_projection_proposal(multi).unwrap().omit_ranges,
            vec![MsgRange::new(2, 5)]
        );

        // Reject invalid shapes.
        assert!(parse_projection_proposal("no tag").is_err());
        assert!(
            parse_projection_proposal(
                "<projection-proposal>{\"omit_ranges\":[]}</projection-proposal>"
            )
            .is_err()
        );
        assert!(
            parse_projection_proposal(
                "<projection-proposal>{\"omit_ranges\":[[4,4]]}</projection-proposal>"
            )
            .is_err()
        );
        assert!(
            parse_projection_proposal(
                "<projection-proposal>{\"omit_ranges\":[[5,2]]}</projection-proposal>"
            )
            .is_err()
        );
        assert!(
            parse_projection_proposal(
                "<projection-proposal>{\"omit_ranges\":[[1,2]],\"unknown\":true}</projection-proposal>"
            )
            .is_err()
        );

        let trailing_prose = "<projection-proposal>{\"omit_ranges\":[[1,3]]}</projection-proposal>\nNotice how `<projection-proposal>` tags are formatted above.";
        assert_eq!(
            parse_projection_proposal(trailing_prose)
                .unwrap()
                .omit_ranges,
            vec![MsgRange::new(1, 3)]
        );

        let rationale_mentions_tag = "<projection-proposal>{\"omit_ranges\":[[2,4]],\"rationale\":\"see <projection-proposal> guide\"}</projection-proposal>";
        assert_eq!(
            parse_projection_proposal(rationale_mentions_tag)
                .unwrap()
                .omit_ranges,
            vec![MsgRange::new(2, 4)]
        );

        let bad_final_block = "<projection-proposal>{\"omit_ranges\":[[0,1]]}</projection-proposal>\n<projection-proposal>{\"omit_ranges\":[[4,2]]}</projection-proposal>";
        assert!(parse_projection_proposal(bad_final_block).is_err());

        let trailing_stray_close = "<projection-proposal>{\"omit_ranges\":[[1,2]]}</projection-proposal>\nEnd block with </projection-proposal>.";
        assert_eq!(
            parse_projection_proposal(trailing_stray_close)
                .unwrap()
                .omit_ranges,
            vec![MsgRange::new(1, 2)]
        );
    }

    #[test]
    fn curator_repairs_only_one_past_cross_turn_omissions() {
        let rows = [(20, 0), (20, 24), (21, 0), (25, 28), (25, 28), (25, 30)]
            .map(|(turn, step)| serde_json::json!({"_mink":{"turn_seq":turn,"step_seq":step}}));
        let index = ConversationIndex::build_refs(rows.iter(), 655);
        let proposal = parse_projection_proposal(r#"<projection-proposal>{"omit":[
            {"span":"T20.25..T25.28","label":"phase"},"T20.25..T25.31","T21..T25.31",
            "T20.26..T25.28","T20.23..T25.28","T20.25","T20.1..T20.25","T21.1..T25.28","T20.25..T99"],
            "restore":["T20.25..T25.28"]}</projection-proposal>"#).unwrap();
        let r = resolve_proposal(&proposal, &index, MsgRange::new(655, 655 + rows.len())).unwrap();
        assert_eq!(
            r.omit_ranges,
            [
                MsgRange::new(657, 660),
                MsgRange::new(657, 661),
                MsgRange::new(657, 661)
            ]
        );
        assert_eq!(r.omitted_labels[0].range, r.omit_ranges[0]);
        assert_eq!(r.skipped.len(), 7);
        assert_eq!(r.clamped[1], "T20.25..T25.31 -> T21.0..T25.30");
        assert!(r.restore_ranges.is_empty());
        assert!(index.resolve_span_ref("T20.25..T25.28").is_err());
    }

    #[tokio::test]
    async fn curator_session_resource_gate_restricts_tools_and_urls() {
        let gate = CuratorSessionResourceGate;
        let cancel = crate::cancel::CancellationToken::new();
        let cwd = std::path::PathBuf::from(".");

        let allow = |tool_name: &'static str, path: &'static str| {
            let input = json!({"path": path});
            let gate = &gate;
            let cancel = &cancel;
            let cwd = &cwd;
            async move {
                gate.check(
                    &ToolGateRequest {
                        session_id: "s1",
                        call_id: "c1",
                        tool_name,
                        input: &input,
                        cwd,
                        is_sub_agent: true,
                        is_ptc_nested: false,
                        approval_tier: crate::tools::metadata::ApprovalTier::Read,
                        mutating: false,
                    },
                    cancel,
                )
                .await
                .unwrap()
            }
        };

        assert_eq!(
            allow("Read", "session://current").await,
            ToolGateDecision::Allow
        );
        assert_eq!(
            allow("Read", "session://current/turns:1-20").await,
            ToolGateDecision::Allow
        );
        assert_eq!(
            allow("Read", "raw:session://current/message/3").await,
            ToolGateDecision::Allow
        );
        assert_eq!(
            allow("Grep", "session://current/message/3").await,
            ToolGateDecision::Allow
        );
        assert!(matches!(
            allow("Read", "src/lib.rs").await,
            ToolGateDecision::Deny { .. }
        ));
        assert!(matches!(
            allow("Read", "artifact://art_1").await,
            ToolGateDecision::Deny { .. }
        ));
        assert!(matches!(
            allow("Bash", "session://current").await,
            ToolGateDecision::Deny { .. }
        ));
    }

    #[test]
    fn build_curator_prompt_adapts_for_exclusive_ptc_without_read_grep() {
        let with_tools = build_curator_prompt("model_tool", "done", None, "#0 user", true);
        assert!(
            with_tools.contains("Only call `Read` or `Grep`"),
            "{with_tools}"
        );
        assert!(with_tools.contains("[omitted, restorable]"), "{with_tools}");
        for hint in ["1-3", "one sentence", "exact endpoints", "Do not recap"] {
            assert!(with_tools.contains(hint), "{hint}");
        }
        assert!(
            with_tools.contains("locate the precise `T<n>` span first"),
            "{with_tools}"
        );
        assert!(
            with_tools.contains("Label the phase topic plus its key output or conclusion"),
            "{with_tools}"
        );

        let without_tools = build_curator_prompt("model_tool", "done", None, "#0 user", false);
        assert!(
            without_tools.contains("Do NOT call any tools"),
            "{without_tools}"
        );
    }

    #[test]
    fn build_curator_prompt_forbids_restore_on_the_automatic_threshold_pass() {
        let auto = build_curator_prompt("auto_threshold", "threshold", None, "#0 user", true);
        assert!(auto.contains("Do NOT emit `restore`"), "{auto}");
        assert!(!auto.contains("Use `restore` only when"), "{auto}");

        let explicit = build_curator_prompt("model_tool", "done", None, "#0 user", true);
        assert!(explicit.contains("Use `restore` only when"), "{explicit}");
        assert!(!explicit.contains("Do NOT emit `restore`"), "{explicit}");
    }

    #[test]
    fn build_curator_prompt_guards_pending_evidence_and_leftover_early_candidates() {
        let prompt = build_curator_prompt(
            "model_tool",
            "done",
            Some("keep the numbers"),
            "#0 user",
            true,
        );
        assert!(
            prompt
                .contains("Do not treat \"the next step will report it\" as \"already recorded\""),
            "{prompt}"
        );
        assert!(
            prompt.contains("large leftover `[candidate]` runs from earlier finished turns"),
            "{prompt}"
        );
    }

    struct StubCheckpointProvider;

    impl crate::session::compaction::CompactionCheckpointProvider for StubCheckpointProvider {
        fn render_checkpoint(
            &self,
            _max_chars: usize,
        ) -> anyhow::Result<Option<crate::session::compaction::CompactionCheckpoint>> {
            Ok(Some(crate::session::compaction::CompactionCheckpoint {
                content: "<custom-checkpoint>ok</custom-checkpoint>".into(),
                metadata: json!({"section": "custom"}),
            }))
        }
    }

    fn text_stop_events(text: &str) -> Vec<anyhow::Result<crate::protocol::Event>> {
        vec![
            Ok(crate::protocol::Event::Text(crate::protocol::TextEvent {
                content: text.to_string(),
            })),
            Ok(crate::protocol::Event::Stop(crate::protocol::StopEvent {
                reason: "stop".to_string(),
            })),
        ]
    }

    fn tool_call_stop_events(
        calls: Vec<(&str, &str, serde_json::Value)>,
    ) -> Vec<anyhow::Result<crate::protocol::Event>> {
        let mut events: Vec<anyhow::Result<crate::protocol::Event>> = calls
            .into_iter()
            .map(|(name, id, args)| {
                Ok(crate::protocol::Event::ToolCall(
                    crate::sse::toolcall::build_tool_call_event(name, id, &args.to_string())
                        .expect("valid tool call"),
                ))
            })
            .collect();
        events.push(Ok(crate::protocol::Event::Stop(
            crate::protocol::StopEvent {
                reason: "tool_calls".to_string(),
            },
        )));
        events
    }

    #[derive(Clone)]
    struct RecordedRequest {
        purpose: crate::llm::client::LlmPurpose,
        system_prompt: Arc<str>,
        tools: Arc<Vec<serde_json::Value>>,
        messages: Arc<Vec<serde_json::Value>>,
    }

    fn assert_valid_openai_tool_pairing(messages: &[Value], tools: &[Value]) {
        let converted = crate::llm::transport::convert_messages_to_openai(messages, tools)
            .expect("messages must convert cleanly to OpenAI wire format");
        let mut seen_call_ids = std::collections::HashSet::new();
        let mut seen_tool_result_ids = std::collections::HashSet::new();
        let mut pending_batch: Option<std::collections::HashSet<String>> = None;

        for msg in &converted {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "tool" {
                let id = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                assert!(!id.is_empty(), "tool message missing tool_call_id: {msg}");
                assert!(
                    seen_tool_result_ids.insert(id.to_string()),
                    "duplicate tool_call_id {id:?} in OpenAI wire messages: {converted:?}"
                );
                let removed = pending_batch.as_mut().is_some_and(|batch| batch.remove(id));
                assert!(
                    removed,
                    "unexpected tool message for {id:?} without matching open assistant tool_calls: {converted:?}"
                );
                if pending_batch.as_ref().is_some_and(|b| b.is_empty()) {
                    pending_batch = None;
                }
                continue;
            }

            assert!(
                pending_batch.is_none(),
                "unclosed assistant tool_calls {pending_batch:?} before role={role:?}: {converted:?}"
            );
            if role == "assistant"
                && let Some(calls) = msg.get("tool_calls").and_then(Value::as_array)
                && !calls.is_empty()
            {
                let mut batch = std::collections::HashSet::with_capacity(calls.len());
                for call in calls {
                    let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                    assert!(!id.is_empty(), "assistant tool_call missing id: {call}");
                    assert!(
                        seen_call_ids.insert(id.to_string()),
                        "duplicate assistant tool_call id {id:?}: {converted:?}"
                    );
                    batch.insert(id.to_string());
                }
                pending_batch = Some(batch);
            }
        }

        assert!(
            pending_batch.is_none(),
            "unclosed assistant tool_calls at end of conversation: {pending_batch:?}"
        );
    }

    #[test]
    #[should_panic(expected = "duplicate tool_call_id")]
    fn assert_valid_openai_tool_pairing_catches_duplicate_tool_result_batches() {
        let msgs = vec![
            json!({"role": "user", "content": "check"}),
            json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "call_dup_1",
                    "name": "Read",
                    "input": {"path": "a.rs"}
                }]
            }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_dup_1",
                    "content": "synthetic repair"
                }]
            }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_dup_1",
                    "content": "second inflight append"
                }]
            }),
        ];
        assert_valid_openai_tool_pairing(&msgs, &[]);
    }

    struct ScriptedCuratorBackend {
        agent_replies: std::sync::Mutex<
            std::collections::VecDeque<Vec<anyhow::Result<crate::protocol::Event>>>,
        >,
        curator_replies: std::sync::Mutex<
            std::collections::VecDeque<Vec<anyhow::Result<crate::protocol::Event>>>,
        >,
        compaction_reply: Option<String>,
        requests: std::sync::Mutex<Vec<RecordedRequest>>,
        compactions: std::sync::atomic::AtomicUsize,
    }

    impl ScriptedCuratorBackend {
        fn new(
            agent_replies: Vec<Vec<anyhow::Result<crate::protocol::Event>>>,
            curator_replies: Vec<Vec<anyhow::Result<crate::protocol::Event>>>,
            compaction_reply: Option<&str>,
        ) -> Arc<Self> {
            Arc::new(Self {
                agent_replies: std::sync::Mutex::new(agent_replies.into()),
                curator_replies: std::sync::Mutex::new(curator_replies.into()),
                compaction_reply: compaction_reply.map(ToString::to_string),
                requests: std::sync::Mutex::new(Vec::new()),
                compactions: std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn recorded(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn compaction_calls(&self) -> usize {
            self.compactions.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::llm::client::LlmBackend for ScriptedCuratorBackend {
        fn supports_wrapped_tool_calls(&self) -> bool {
            true
        }

        fn name(&self) -> &str {
            "scripted-curator-backend"
        }

        async fn stream(
            &self,
            request: crate::llm::client::LlmRequest,
        ) -> anyhow::Result<crate::llm::client::LlmResponseStream> {
            self.requests.lock().unwrap().push(RecordedRequest {
                purpose: request.purpose.clone(),
                system_prompt: request.system_prompt,
                tools: request.tools,
                messages: request.messages,
            });
            let events = match request.purpose {
                crate::llm::client::LlmPurpose::Compaction => {
                    self.compactions
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    text_stop_events(
                        self.compaction_reply
                            .as_deref()
                            .unwrap_or("Task focus: fallback summary"),
                    )
                }
                crate::llm::client::LlmPurpose::SubAgent { ref session_id }
                    if session_id.contains("curator") =>
                {
                    self.curator_replies
                        .lock()
                        .unwrap()
                        .pop_front()
                        .unwrap_or_else(|| text_stop_events("no curator reply scripted"))
                }
                _ => self
                    .agent_replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| text_stop_events("done")),
            };
            Ok(crate::llm::client::LlmResponseStream {
                events: Box::pin(futures::stream::iter(events)),
                attempt_count: 1,
            })
        }
    }

    #[tokio::test]
    async fn curator_reserves_last_round_for_proposal() -> anyhow::Result<()> {
        for response in ["proposal", "native", "wrapped"] {
            let violation = response != "proposal";
            let mut rounds: Vec<_> = (1..=4)
                .map(|i| {
                    tool_call_stop_events(vec![(
                        "Read",
                        &format!("read_{i}"),
                        json!({"path":"session://current/turns"}),
                    )])
                })
                .collect();
            rounds.push(if response=="wrapped" {
                text_stop_events(r#"<tool_call>{"name":"Read","arguments":{"path":"session://current/history"}}</tool_call>"#)
            } else if violation {
                tool_call_stop_events(vec![(
                    "Read",
                    "forbidden",
                    json!({"path":"session://current/history"}),
                )])
            } else {
                text_stop_events(r#"<projection-proposal>{"omit":["T1"]}</projection-proposal>"#)
            });
            for round in &mut rounds {
                round.insert(
                    1,
                    Ok(crate::protocol::Event::Usage(crate::protocol::UsageEvent {
                        input_tokens: 100,
                        output_tokens: 10,
                        cache_read_input_tokens: 1000,
                        cache_creation_input_tokens: 5,
                    })),
                );
            }
            let backend = ScriptedCuratorBackend::new(
                vec![
                    text_stop_events(&"large exchange ".repeat(8000)),
                    tool_call_stop_events(vec![(
                        "SelectProjection",
                        "sel",
                        json!({"reason":"fold old phase"}),
                    )]),
                    text_stop_events("done"),
                ],
                rounds,
                None,
            );
            let ctx = crate::regression::test_context_for_agent_with_extensions(
                "curator-final",
                |cfg| cfg.context_strategy = crate::config::ContextStrategy::ForkCurator,
                backend.clone(),
                vec![],
                vec![],
            )
            .await?;
            let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
            for step in ["first", "second"] {
                assert_eq!(
                    executor.execute(step, None).await?.0,
                    crate::agent::turn::TurnDecision::Stop
                );
            }
            let requests: Vec<_> = backend
                .recorded()
                .into_iter()
                .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
                .collect();
            assert_eq!(requests.len(), 5);
            assert_eq!(requests[0].tools, requests[4].tools);
            assert!(
                requests[3]
                    .messages
                    .last()
                    .unwrap()
                    .to_string()
                    .contains("last inspection")
            );
            assert!(
                requests[4]
                    .messages
                    .last()
                    .unwrap()
                    .to_string()
                    .contains("Final round")
            );
            let stats = ctx.stores.stats.snapshot().await;
            let journal =
                crate::session::usage::UsageSummary::from_records(&ctx.stores.usage.all_records()?);
            assert_eq!(journal.tokens.input_tokens, 500);
            assert_eq!(
                stats.total_input_tokens, journal.tokens.input_tokens,
                "{response}"
            );
            assert_eq!(stats.total_output_tokens, journal.tokens.output_tokens);
            assert_eq!(
                stats.total_cache_read_tokens,
                journal.tokens.cache_read_tokens
            );
            assert_eq!(
                stats.total_cache_creation_tokens,
                journal.tokens.cache_creation_tokens
            );
            let history = serde_json::to_string(&ctx.stores.store.lines().await?)?;
            assert!(
                history.contains(if violation {
                    "curator final round rejected tool calls"
                } else {
                    "Projection updated"
                }),
                "violation={violation}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn e2e_select_projection_fork_curator_cache_prefix_and_reload() -> anyhow::Result<()> {
        let large_text = "detailed intermediate log ".repeat(900);
        let backend = ScriptedCuratorBackend::new(
            vec![
                // Parent turn 1: produces bulky completed exchange [0, 2)
                text_stop_events(&large_text),
                // Parent turn 2 round 1: SelectProjection alone (a mixed batch is
                // skipped by the same-batch guard, see the dedicated test).
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "call_sel_1",
                    json!({"reason": "drop old turn", "focus": "keep latest"}),
                )]),
                // Parent turn 2 round 2 (after reload): finish
                text_stop_events("finished with projected view"),
            ],
            vec![
                // Curator round 1: read parent's session://current/turns directly via read-only pointer
                tool_call_stop_events(vec![(
                    "Read",
                    "cur_read_1",
                    json!({"path": "session://current/turns"}),
                )]),
                // Curator round 2: emit proposal omitting [0, 2)
                text_stop_events(
                    "<projection-proposal>{\"omit_ranges\":[[0,2]]}</projection-proposal>",
                ),
            ],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_extensions(
            "curator-e2e-entry-a",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            },
            backend.clone(),
            vec![Arc::new(StubCheckpointProvider)],
            Vec::new(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        let (d1, _) = executor.execute("initial heavy step", None).await?;
        assert_eq!(d1, crate::agent::turn::TurnDecision::Stop);

        let (d2, _) = executor.execute("curate and finish", None).await?;
        assert_eq!(d2, crate::agent::turn::TurnDecision::Stop);

        // 1. Conversation history on disk remains strictly append-only (never rewritten).
        // [0: u1, 1: a1, 2: u2, 3: a2(Read+SelectProjection), 4: u(tool_results), 5: a3(final text)]
        let raw_lines = ctx.stores.store.lines().await?;
        assert_eq!(raw_lines.len(), 6, "expected 6 persisted messages");
        assert!(
            serde_json::to_string(&raw_lines[1])?.contains(&large_text),
            "expected large_text preserved in disk history: {}",
            raw_lines[1]
        );

        // 2. Context state records omitted_ranges + frozen_header with real token counts.
        // Completed Turn 1 ([0, 2)) can now be folded in full.
        let state = ctx.stores.compaction.current_state()?;
        assert_eq!(state.omitted_ranges, vec![MsgRange::new(0, 2)]);
        assert!(state.view_generation >= 1);
        let header = state.frozen_header.expect("frozen_header must be set");
        assert_eq!(header.generation, state.view_generation);
        assert!(
            header.rendered.contains("<projected-window "),
            "{}",
            header.rendered
        );

        // 3. SelectProjection returned a concise single-line tool_result.
        let sel_result = raw_lines[4]["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|b| b["tool_use_id"] == "call_sel_1")
            .expect("SelectProjection tool_result persisted");
        let sel_text = sel_result["content"].as_str().unwrap();
        assert!(sel_text.starts_with("Projection updated ("), "{sel_text}");
        assert!(!sel_text.contains('\n'), "must be single-line: {sel_text}");

        // 4. Inspect recorded LLM requests for prefix alignment, closed in-flight batch, and reload.
        let recorded = backend.recorded();
        for req in &recorded {
            assert_valid_openai_tool_pairing(req.messages.as_ref(), req.tools.as_ref());
        }
        let parent_req_r1 = &recorded[1]; // parent turn 2 round 1
        let curator_req_1 = &recorded[2]; // curator round 1
        let curator_req_2 = &recorded[3]; // curator round 2
        let parent_req_r2 = &recorded[4]; // parent turn 2 round 2 (reloaded)

        // Cache prefix byte alignment between parent and curator.
        assert_eq!(
            curator_req_1.system_prompt.as_ref(),
            parent_req_r1.system_prompt.as_ref()
        );
        assert_eq!(*curator_req_1.tools, *parent_req_r1.tools);

        // Curator's copied prefix preserves earlier parent messages and closes the in-flight batch
        // with the real results (not synthetic repair messages from repair_dangling_tool_uses).
        let curator_req_1_json = serde_json::to_string(curator_req_1.messages.as_ref())?;
        assert!(
            !curator_req_1_json.contains("did not complete before the session was interrupted"),
            "inflight batch must be closed before repair_dangling_tool_uses runs: {curator_req_1_json}"
        );
        let inflight_close = curator_req_1
            .messages
            .iter()
            .rev()
            .nth(1)
            .expect("closed in-flight tool_result message before curator prompt");
        let closed_ids: Vec<&str> = inflight_close["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["tool_use_id"].as_str())
            .collect();
        assert_eq!(closed_ids, vec!["call_sel_1"]);

        // Curator Read("session://current/turns") read parent's real turns without copying turns.jsonl.
        let curator_turns_tool_result =
            curator_req_2.messages.last().unwrap()["content"][0]["content"]
                .as_str()
                .unwrap_or_default();
        assert!(
            curator_turns_tool_result.contains("initial heavy step")
                || curator_turns_tool_result.contains("turns"),
            "unexpected curator Read result: {curator_turns_tool_result}"
        );

        // Parent's reloaded request reflects the projected window, mounts checkpoint provider, and drops omitted text.
        let reloaded_json = serde_json::to_string(parent_req_r2.messages.as_ref())?;
        assert!(
            reloaded_json.contains("<projected-window "),
            "{reloaded_json}"
        );
        assert!(
            reloaded_json.contains("<custom-checkpoint>ok</custom-checkpoint>"),
            "{reloaded_json}"
        );
        assert!(!reloaded_json.contains(&large_text), "{reloaded_json}");

        // 5. Verify EventLog::ContextProjection is durably emitted to events.jsonl.
        ctx.flush_event_log().await?;
        let events_raw = tokio::fs::read_to_string(&ctx.paths.events_path).await?;
        let proj_event = events_raw
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|v| v["type"] == "context_projection")
            .expect("expected context_projection event in events.jsonl");
        assert_eq!(proj_event["trigger"], "model_tool");
        assert_eq!(proj_event["outcome"], "committed");
        assert!(proj_event["view_generation"].as_u64().unwrap_or(0) >= 1);
        assert!(
            proj_event["after_tokens"].as_u64().unwrap()
                < proj_event["before_tokens"].as_u64().unwrap()
        );
        assert_eq!(proj_event["omitted_ranges"], json!([[0, 2]]));
        assert!(
            proj_event["curator_session_id"]
                .as_str()
                .is_some_and(|s| s.starts_with("curator-"))
        );
        assert!(proj_event["duration_ms"].is_u64());
        let detail = proj_event["detail"].as_str().unwrap();
        assert!(
            detail.contains("catalog=detail") && detail.contains("candidates="),
            "{detail}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn e2e_entry_a_enforces_per_batch_skip_and_growth_cooldown() -> anyhow::Result<()> {
        let large_a = "alpha log segment ".repeat(1200);
        let large_b = "beta log segment ".repeat(80);
        let backend = ScriptedCuratorBackend::new(
            vec![
                // Turn 1 [0, 2)
                text_stop_events(&large_a),
                // Turn 2 [2, 4)
                text_stop_events(&large_b),
                // Turn 3 batch 1: two SelectProjection calls in one batch (2nd must fail inline)
                tool_call_stop_events(vec![
                    (
                        "SelectProjection",
                        "sel_b1_1",
                        json!({"reason": "omit alpha"}),
                    ),
                    (
                        "SelectProjection",
                        "sel_b1_2",
                        json!({"reason": "duplicate"}),
                    ),
                ]),
                // Turn 3 batch 2: the view has not grown 10% of the window since
                // the commit, so the cooldown skips it without calling the curator.
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "sel_b2_1",
                    json!({"reason": "omit beta"}),
                )]),
                // Turn 3 batch 3: still inside the cooldown (must skip without calling curator)
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "sel_b3_1",
                    json!({"reason": "still cooling down"}),
                )]),
                text_stop_events("capped cleanly"),
            ],
            vec![text_stop_events(
                "<projection-proposal>{\"omit_ranges\":[[0,2]]}</projection-proposal>",
            )],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-caps",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            },
            backend.clone(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        assert_eq!(
            executor.execute("step 1", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(
            executor.execute("step 2", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(
            executor.execute("step 3", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );

        // Every recorded request (parent + curator) must satisfy OpenAI/DeepSeek tool pairing.
        let recorded = backend.recorded();
        for req in &recorded {
            assert_valid_openai_tool_pairing(req.messages.as_ref(), req.tools.as_ref());
        }
        // The curator ran once: batch 1 committed, batches 2 and 3 were skipped
        // by the growth cooldown without a curator call.
        let curator_reqs = recorded
            .into_iter()
            .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
            .count();
        assert_eq!(curator_reqs, 1);

        let lines = ctx.stores.store.lines().await?;
        let all_results: Vec<(String, bool, String)> = lines
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| {
                (
                    b["tool_use_id"].as_str().unwrap_or("").to_string(),
                    b["is_error"].as_bool().unwrap_or(false),
                    b["content"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();

        assert!(
            all_results.iter().any(|(id, err, txt)| {
                id == "sel_b1_1"
                    && !err
                    && txt.starts_with("Projection updated (")
                    && txt.contains("est. ")
            }),
            "{all_results:?}"
        );
        assert!(
            all_results.iter().any(|(id, err, txt)| {
                id == "sel_b1_2"
                    && !err
                    && txt.contains("at most one SelectProjection per tool batch")
            }),
            "{all_results:?}"
        );
        assert!(
            all_results.iter().any(|(id, err, txt)| {
                id == "sel_b2_1" && !err && txt.contains("must grow at least")
            }),
            "{all_results:?}"
        );
        assert!(
            all_results.iter().any(|(id, err, txt)| {
                id == "sel_b3_1" && !err && txt.contains("must grow at least")
            }),
            "{all_results:?}"
        );
        assert_eq!(
            ctx.stores.compaction.current_state()?.omitted_ranges,
            vec![MsgRange::new(0, 2)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn e2e_entry_a_unchanged_projection_leaves_the_next_call_open() -> anyhow::Result<()> {
        check_unchanged_retry("no proposal in this reply", "invalid curator proposal").await?;
        check_unchanged_retry(
            r#"<projection-proposal>{"omit_ranges":[[0,2],[9999,10000]]}</projection-proposal>"#,
            "minimum 50% for partial proposal",
        )
        .await?;
        check_unchanged_retry(
            r#"<projection-proposal>{"omit":["T1","T99"]}</projection-proposal>"#,
            "minimum 50% for partial proposal",
        )
        .await
    }

    async fn check_unchanged_retry(initial: &str, expected: &str) -> anyhow::Result<()> {
        // T1 alone saves 30–50% of the request, both turns together clear either floor.
        let large_a = "alpha log segment ".repeat(5000);
        let large_b = "beta log segment ".repeat(5500);
        let backend = ScriptedCuratorBackend::new(
            vec![
                text_stop_events(&large_a),
                text_stop_events(&large_b),
                // Turn 3 batch 1: invalid or insufficient partial proposal.
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "sel_u1_1",
                    json!({"reason": "try once"}),
                )]),
                // Turn 3 batch 2: the same request again must still be allowed.
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "sel_u2_1",
                    json!({"reason": "try again"}),
                )]),
                text_stop_events("second attempt committed"),
            ],
            vec![
                text_stop_events(initial),
                text_stop_events(
                    "<projection-proposal>{\"omit_ranges\":[[0,8]]}</projection-proposal>",
                ),
            ],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-unchanged",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            },
            backend.clone(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        for step in ["step 1", "step 2", "step 3"] {
            assert_eq!(
                executor.execute(step, None).await?.0,
                crate::agent::turn::TurnDecision::Stop
            );
        }

        let recorded = backend.recorded();
        for req in &recorded {
            assert_valid_openai_tool_pairing(req.messages.as_ref(), req.tools.as_ref());
        }
        let curator_reqs = recorded
            .into_iter()
            .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
            .count();
        assert_eq!(
            curator_reqs, 2,
            "an unchanged outcome must not lock the next call out"
        );

        let lines = ctx.stores.store.lines().await?;
        let all_results: Vec<(String, bool, String)> = lines
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| {
                (
                    b["tool_use_id"].as_str().unwrap_or("").to_string(),
                    b["is_error"].as_bool().unwrap_or(false),
                    b["content"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();

        assert!(
            all_results.iter().any(|(id, err, txt)| {
                id == "sel_u1_1"
                    && !err
                    && txt.starts_with("Projection unchanged")
                    && txt.contains(expected)
            }),
            "{all_results:?}"
        );
        assert!(
            all_results.iter().any(|(id, err, txt)| {
                id == "sel_u2_1"
                    && !err
                    && txt.starts_with("Projection updated (")
                    && !txt.contains("Projection skipped")
            }),
            "{all_results:?}"
        );
        // The proposal asked to omit everything. The evidence tail guard keeps
        // the active turn's newest tool result (#6) and, by pair alignment, its
        // call (#5) plus the in-flight call (#7); the active-turn guard keeps the
        // prompt that turn is still answering (#4), so [0, 4) folds in full.
        assert_eq!(
            ctx.stores.compaction.current_state()?.omitted_ranges,
            vec![MsgRange::new(0, 4)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn e2e_entry_a_mixed_batch_skips_the_projection_without_a_curator_call()
    -> anyhow::Result<()> {
        let large_a = "alpha log segment ".repeat(80);
        let backend = ScriptedCuratorBackend::new(
            vec![
                text_stop_events(&large_a),
                // Turn 2 round 1: SelectProjection next to another tool call.
                tool_call_stop_events(vec![
                    ("Read", "call_read_1", json!({"path": "session://current"})),
                    (
                        "SelectProjection",
                        "call_sel_1",
                        json!({"reason": "drop old turn"}),
                    ),
                ]),
                text_stop_events("finished without projecting"),
            ],
            Vec::new(),
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-mixed-batch",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            },
            backend.clone(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        for step in ["step 1", "step 2"] {
            assert_eq!(
                executor.execute(step, None).await?.0,
                crate::agent::turn::TurnDecision::Stop
            );
        }

        let recorded = backend.recorded();
        for req in &recorded {
            assert_valid_openai_tool_pairing(req.messages.as_ref(), req.tools.as_ref());
        }
        let curator_reqs = recorded
            .into_iter()
            .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
            .count();
        assert_eq!(curator_reqs, 0, "a mixed batch must not reach the curator");

        let lines = ctx.stores.store.lines().await?;
        let all_results: Vec<(String, bool, String)> = lines
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| {
                (
                    b["tool_use_id"].as_str().unwrap_or("").to_string(),
                    b["is_error"].as_bool().unwrap_or(false),
                    b["content"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();

        assert!(
            all_results.iter().any(|(id, err, txt)| {
                id == "call_sel_1" && !err && txt.contains("call SelectProjection on its own")
            }),
            "{all_results:?}"
        );
        assert!(
            ctx.stores
                .compaction
                .current_state()?
                .omitted_ranges
                .is_empty(),
            "a skipped projection must not change the view"
        );
        Ok(())
    }

    #[tokio::test]
    async fn curator_usage_lands_in_parent_stats_like_the_usage_journal() -> anyhow::Result<()> {
        let usage = |input: i64, output: i64, read: i64, create: i64| crate::protocol::UsageEvent {
            input_tokens: input,
            output_tokens: output,
            cache_read_input_tokens: read,
            cache_creation_input_tokens: create,
        };
        let with_usage = |text: &str, event: crate::protocol::UsageEvent| {
            let mut events = text_stop_events(text);
            events.insert(1, Ok(crate::protocol::Event::Usage(event)));
            events
        };
        let backend = ScriptedCuratorBackend::new(
            vec![
                with_usage(
                    &"detailed intermediate log ".repeat(900),
                    usage(100, 10, 5, 1),
                ),
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "sel_stats_1",
                    json!({"reason": "drop the finished turn"}),
                )]),
                with_usage("finished", usage(120, 12, 6, 2)),
            ],
            vec![with_usage(
                "<projection-proposal>{\"omit_ranges\":[[0,2]]}</projection-proposal>",
                usage(300, 30, 15, 3),
            )],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-stats-merge",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            },
            backend.clone(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        for step in ["step 1", "step 2"] {
            assert_eq!(
                executor.execute(step, None).await?.0,
                crate::agent::turn::TurnDecision::Stop
            );
        }

        let stats = ctx.stores.stats.snapshot().await;
        let summary =
            crate::session::usage::UsageSummary::from_records(&ctx.stores.usage.all_records()?);
        assert_eq!(
            stats.sub_agent_request_count, 1,
            "the curator run must be counted in the parent stats"
        );
        assert_eq!(stats.total_input_tokens, summary.tokens.input_tokens);
        assert_eq!(stats.total_output_tokens, summary.tokens.output_tokens);
        assert_eq!(
            stats.total_cache_read_tokens,
            summary.tokens.cache_read_tokens
        );
        assert_eq!(
            stats.total_cache_creation_tokens,
            summary.tokens.cache_creation_tokens
        );
        // The curator's own tokens are part of both totals, not just the journal.
        assert!(summary.tokens.input_tokens >= 300);
        Ok(())
    }

    #[tokio::test]
    async fn e2e_entry_b_commit_puts_the_model_path_into_cooldown() -> anyhow::Result<()> {
        let small = "old-log-entry ".repeat(1_300); // ~5.6k tokens: enough for a 10% net drop
        let big = "keep-payload ".repeat(7_000); // ~30.3k tokens: turn 3's view crosses the 42k curator threshold
        let backend = ScriptedCuratorBackend::new(
            vec![
                // Turn 1: a small finished exchange the auto projection can drop.
                text_stop_events(&small),
                // Turn 2: bulky answer, so turn 3 crosses the curator soft threshold.
                text_stop_events(&big),
                // Turn 3 round 1: the model asks for its own projection right after
                // the auto one committed.
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "sel_after_auto",
                    json!({"reason": "drop more"}),
                )]),
                text_stop_events("finished"),
            ],
            vec![text_stop_events(
                "<projection-proposal>{\"omit_ranges\":[[1,2]]}</projection-proposal>",
            )],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-entry-b-cooldown",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
                cfg.max_context_tokens = 60_000;
                cfg.max_tokens = 2_000;
                cfg.context_reserve_tokens = 4_000;
                cfg.context_compact_pct = 90;
                cfg.context_compact_tail_tokens = 200;
            },
            backend.clone(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        for step in ["turn 1", "turn 2", "turn 3"] {
            assert_eq!(
                executor.execute(step, None).await?.0,
                crate::agent::turn::TurnDecision::Stop
            );
        }

        let recorded = backend.recorded();
        for req in &recorded {
            assert_valid_openai_tool_pairing(req.messages.as_ref(), req.tools.as_ref());
        }
        let curator_reqs = recorded
            .into_iter()
            .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
            .count();
        assert_eq!(
            curator_reqs, 1,
            "an auto_threshold commit must put the model path into cooldown"
        );

        let lines = ctx.stores.store.lines().await?;
        let all_results: Vec<(String, bool, String)> = lines
            .iter()
            .filter(|m| m["role"] == "user")
            .filter_map(|m| m["content"].as_array())
            .flatten()
            .filter(|b| b["type"] == "tool_result")
            .map(|b| {
                (
                    b["tool_use_id"].as_str().unwrap_or("").to_string(),
                    b["is_error"].as_bool().unwrap_or(false),
                    b["content"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        assert!(
            all_results.iter().any(|(id, err, txt)| {
                id == "sel_after_auto" && !err && txt.contains("must grow at least")
            }),
            "{all_results:?}"
        );
        assert_eq!(
            ctx.stores.compaction.current_state()?.omitted_ranges,
            vec![MsgRange::new(1, 2)]
        );
        Ok(())
    }

    #[tokio::test]
    async fn e2e_entry_b_threshold_cooldown_fallback_and_pressure_hint() -> anyhow::Result<()> {
        let pad_1 = "alpha padding segment ".repeat(1_773); // ~39 KB (~13,002 tokens)
        let pad_2 = "beta padding segment ".repeat(3_215); // ~67.5 KB (~22,505 tokens)
        let pad_3 = "gamma padding segment ".repeat(1_773); // ~39 KB (~13,002 tokens)
        let pad_5 = "delta padding segment ".repeat(1_091); // ~24 KB (~8,001 tokens)
        let backend = ScriptedCuratorBackend::new(
            vec![
                // Turn 1: fills >= 50% (29k) before Turn 2, stays < 70% (42k)
                text_stop_events(&pad_1),
                // Turn 2: sees ephemeral pressure hint, adds pad_2 -> 70% <= tokens <= input_limit (58k)
                text_stop_events(&pad_2),
                // Turn 3: Entry B #1 drops [1, 2) BEFORE summary.rs; returns pad_3
                text_stop_events(&pad_3),
                // Turn 4: crosses >= 70% + cooldown delta -> Entry B #2 invalid -> Unchanged (still < 82% auto)
                text_stop_events("tiny reply"),
                // Turn 5: still >= 70% but under cooldown delta -> curator skipped; returns pad_5 pushing >= 82%
                text_stop_events(&pad_5),
                // Turn 6: crosses auto threshold -> curator fallback to summary.rs
                text_stop_events("done after fallback"),
            ],
            vec![
                // Entry B #1 (Turn 3): valid reduction omitting [0, 2) -> aligned to [1, 2)
                text_stop_events(
                    "<projection-proposal>{\"omit_ranges\":[[0,2]]}</projection-proposal>",
                ),
                // Entry B #2 (Turn 4): invalid proposal -> Unchanged + records cooldown
                text_stop_events("not a valid proposal"),
                // Entry B #3 (Turn 6, in case <= input_limit): invalid proposal -> falls back to summary.rs
                text_stop_events("still invalid"),
            ],
            Some(
                "Task focus: fallback works\nLatest request: continue\nProgress: ok\nTool evidence: none\nReflections: none",
            ),
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-entry-b",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
                cfg.max_context_tokens = 60_000;
                cfg.max_tokens = 2_000;
                cfg.context_reserve_tokens = 4_000;
                cfg.context_compact_pct = 86;
                cfg.context_compact_tail_tokens = 200;
            },
            backend.clone(),
        )
        .await?;

        let curator_count = |backend: &ScriptedCuratorBackend| {
            backend
                .recorded()
                .into_iter()
                .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
                .count()
        };

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        assert_eq!(
            executor.execute("turn 1", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(
            executor.execute("turn 2", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        // Turn 3: Entry B #1 commits without summary.rs
        assert_eq!(
            executor.execute("turn 3", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(curator_count(&backend), 1);
        assert_eq!(
            backend.compaction_calls(),
            0,
            "Entry B curator should preempt summary.rs"
        );
        assert_eq!(
            ctx.stores.compaction.current_state()?.omitted_ranges,
            vec![MsgRange::new(0, 2)]
        );

        // Turn 4: cooldown delta satisfied -> Entry B #2 invalid -> Unchanged (below 90%, no summary.rs yet)
        assert_eq!(
            executor.execute("turn 4", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(curator_count(&backend), 2);
        assert_eq!(backend.compaction_calls(), 0);

        // Turn 5: token growth < 10% cooldown delta -> curator skipped
        assert_eq!(
            executor.execute("turn 5", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(
            curator_count(&backend),
            2,
            "cooldown must prevent back-to-back threshold fork"
        );
        assert_eq!(backend.compaction_calls(), 0);

        // Turn 6: crosses auto threshold -> falls back to summary.rs
        assert_eq!(
            executor.execute("turn 6", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert!(
            backend.compaction_calls() >= 1,
            "invalid/skipped curator at auto threshold must fall back to summary.rs"
        );

        // Verify ephemeral <rim-context tag="context-pressure"> appeared in model request when >= 50%,
        // and was never persisted to conversation.jsonl.
        let recorded = backend.recorded();
        for req in &recorded {
            assert_valid_openai_tool_pairing(req.messages.as_ref(), req.tools.as_ref());
        }
        let saw_pressure = recorded.iter().any(|req| {
            matches!(req.purpose, crate::llm::client::LlmPurpose::Agent)
                && req.messages.iter().any(|m| {
                    m["content"].as_str().is_some_and(|c| {
                        c.contains("tag=\"context-pressure\"")
                            && c.contains("at the start of a new phase")
                    })
                })
        });
        assert!(saw_pressure, "expected ephemeral context-pressure hint");

        let persisted = serde_json::to_string(&ctx.stores.store.lines().await?)?;
        assert!(
            !persisted.contains("context-pressure"),
            "ephemeral context-pressure block must not be persisted: {persisted}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn e2e_single_user_turn_multi_tool_rounds_entry_b_omits_early_tool_pairs()
    -> anyhow::Result<()> {
        let step1_payload = "step-1-payload ".repeat(2_800); // ~42 KB (~14k tokens)
        let step2_payload = "step-2-payload ".repeat(4_400); // ~66 KB (~22k tokens)
        let backend = ScriptedCuratorBackend::new(
            vec![
                // Single user turn: Round 1 Write step1.txt -> [1, 3)
                tool_call_stop_events(vec![(
                    "Write",
                    "call_w1",
                    json!({"path": "step1.txt", "content": step1_payload}),
                )]),
                // Round 2 Write step2.txt -> [3, 5), pushing pre-Round-3 tokens >= 42k curator threshold
                tool_call_stop_events(vec![(
                    "Write",
                    "call_w2",
                    json!({"path": "step2.txt", "content": step2_payload}),
                )]),
                // Round 3 after Entry B projection reload: finish
                text_stop_events("single-turn loop finished"),
            ],
            vec![
                // Entry B curator proposes omitting the completed step-1 exchange [1, 3)
                text_stop_events(
                    "<projection-proposal>{\"omit_ranges\":[[1,3]]}</projection-proposal>",
                ),
            ],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-single-turn-entry-b",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
                cfg.max_context_tokens = 60_000;
                cfg.max_tokens = 2_000;
                cfg.context_reserve_tokens = 4_000;
                cfg.context_compact_pct = 86;
                cfg.context_compact_tail_tokens = 200;
            },
            backend.clone(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        let (decision, _) = executor.execute("run multi-step tool loop", None).await?;
        assert_eq!(decision, crate::agent::turn::TurnDecision::Stop);

        let recorded = backend.recorded();
        for req in &recorded {
            assert_valid_openai_tool_pairing(req.messages.as_ref(), req.tools.as_ref());
        }
        let curator_reqs = recorded
            .iter()
            .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
            .count();
        assert_eq!(
            curator_reqs, 1,
            "expected Entry B to run once before Round 3"
        );
        assert_eq!(
            backend.compaction_calls(),
            0,
            "Entry B omission must preempt summary.rs"
        );
        assert_eq!(
            ctx.stores.compaction.current_state()?.omitted_ranges,
            vec![MsgRange::new(1, 3)]
        );

        let agent_reqs: Vec<RecordedRequest> = backend
            .recorded()
            .into_iter()
            .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::Agent))
            .collect();
        assert_eq!(agent_reqs.len(), 3);
        let round3_json = serde_json::to_string(agent_reqs[2].messages.as_ref())?;
        assert!(round3_json.contains("<projected-window "), "{round3_json}");
        assert!(
            round3_json.contains("run multi-step tool loop"),
            "original real user prompt must stay protected"
        );
        assert!(
            round3_json.contains("step2.txt"),
            "latest working tail must stay"
        );
        assert!(
            !round3_json.contains("step-1-payload"),
            "omitted step-1 payload must be removed from projected Round 3 request"
        );

        let persisted = serde_json::to_string(&ctx.stores.store.lines().await?)?;
        assert!(
            persisted.contains("step-1-payload"),
            "conversation.jsonl on disk must remain strictly append-only"
        );
        Ok(())
    }

    #[tokio::test]
    async fn e2e_entry_a_syncs_cooldown_preventing_immediate_entry_b_refork() -> anyhow::Result<()>
    {
        // The 30% floor leaves a committed view below the 70% soft threshold.
        // Exercise the shared cooldown directly after the parent finishes.
        let old_text = "old-log-entry ".repeat(3400);
        let keep_payload = "keep-payload ".repeat(3400);
        let backend = ScriptedCuratorBackend::new(
            vec![
                text_stop_events(&old_text),
                tool_call_stop_events(vec![(
                    "Write",
                    "call_big_w",
                    json!({"path": "big.txt", "content": keep_payload}),
                )]),
                // Turn 2 Round 2: Entry A SelectProjection alone.
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "call_sel_sync",
                    json!({"reason": "drop completed Turn 1"}),
                )]),
                // No duplicate fork before completing the turn.
                text_stop_events("finished without duplicate fork"),
            ],
            vec![text_stop_events(
                "<projection-proposal>{\"omit_ranges\":[[0,2]]}</projection-proposal>",
            )],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-entry-a-cooldown-sync",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
                cfg.max_context_tokens = 60_000;
                cfg.max_tokens = 2_000;
                cfg.context_reserve_tokens = 4_000;
                cfg.context_compact_pct = 90;
                cfg.context_compact_tail_tokens = 200;
            },
            backend.clone(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        assert_eq!(
            executor.execute("turn 1", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(
            executor.execute("turn 2", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );

        let recorded = backend.recorded();
        for req in &recorded {
            assert_valid_openai_tool_pairing(req.messages.as_ref(), req.tools.as_ref());
        }
        let curator_reqs = recorded
            .iter()
            .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
            .count();
        assert_eq!(
            curator_reqs, 1,
            "Entry B must honor cooldown baseline recorded by Entry A"
        );
        let length = ctx.stores.store.committed_len().await?;
        let tokens = backend
            .recorded()
            .last()
            .map(|req| {
                crate::session::compaction::estimate_candidate_tokens(
                    MainRequestShape {
                        system_prompt: &req.system_prompt,
                        tools: &req.tools,
                        openai_tools: None,
                    },
                    &req.messages,
                    None,
                )
            })
            .unwrap()?;
        assert!(
            !ctx.stores
                .compaction
                .should_attempt_threshold_curator(length, tokens, 60_000)
        );
        assert!(ctx.stores.compaction.should_attempt_threshold_curator(
            length,
            tokens + 6_000,
            60_000
        ));
        assert_eq!(backend.compaction_calls(), 0);
        assert_eq!(
            ctx.stores.compaction.current_state()?.omitted_ranges,
            vec![MsgRange::new(0, 2)]
        );
        Ok(())
    }

    #[test]
    fn build_active_window_catalog_folds_omitted_caps_protected_and_aligns_pairs() {
        let long_tail = "protected tail message alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi";
        let long_cand = "intermediate step summary that is intentionally longer than forty eight characters to preserve candidate detail";
        let raw_tail = vec![
            json!({"role": "user", "content": "initial ask"}), // 0: completed turn prompt -> candidate
            json!({"role": "assistant", "content": "omitted-1"}), // 1: omitted
            json!({"role": "assistant", "content": "omitted-2"}), // 2: omitted
            json!({"role": "assistant", "content": "omitted-3"}), // 3: omitted
            json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "call_todo_keep",
                    "name": "TodoWrite",
                    "input": {"items": []}
                }]
            }), // 4: paired with highest todo revision #5 -> protected via Gate 1 closure
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_todo_keep",
                    "content": "ok",
                    "_mink": {"tool_name": "TodoWrite", "todo_revision": 3}
                }]
            }), // 5: highest todo revision -> protected
            json!({"role": "assistant", "content": long_cand}), // 6: genuine candidate (96 char preview)
            json!({"role": "user", "content": "second ask"}), // 7: running turn prompt -> protected
            json!({"role": "assistant", "content": long_tail}), // 8: protected tail (48 char preview)
        ];

        let labels = vec![OmittedLabel {
            range: MsgRange::new(1, 4),
            label: "early build logs".to_string(),
        }];
        let catalog =
            build_active_window_catalog(&raw_tail, 0, &[MsgRange::new(1, 4)], &labels, 8, false);
        assert!(
            catalog
                .text
                .contains("T1.1..T1.3 [#1,#4) [omitted] (3 messages) — early build logs\n"),
            "{}",
            catalog.text
        );
        assert!(!catalog.text.contains("omitted-1"));
        assert!(!catalog.text.contains("omitted-2"));
        // A completed turn's prompt is still foldable...
        assert!(catalog.text.contains("T1.0 #0 user [candidate]"));
        assert!(catalog.text.contains("T1.4 #4 assistant [protected]"));
        assert!(catalog.text.contains("T1.5 #6 assistant [candidate]"));
        // ...but the prompt of the turn still being answered is not.
        assert!(catalog.text.contains("T2.0 #7 user [protected]"));
        assert_eq!(catalog.candidate_count, 2);
        assert_eq!(
            catalog.max_combined_omitted,
            vec![MsgRange::new(0, 4), MsgRange::new(6, 7)]
        );

        // [protected] preview capped at 48 chars + "..."; [candidate] keeps > 48 chars.
        let line8 = catalog
            .text
            .lines()
            .find(|l| l.contains("#8 assistant [protected]"))
            .unwrap();
        let preview8 = line8.split_once(": ").unwrap().1;
        assert!(preview8.ends_with("..."));
        assert!(preview8.chars().count() <= 51, "{preview8}");

        let line6 = catalog
            .text
            .lines()
            .find(|l| l.contains("#6 assistant [candidate]"))
            .unwrap();
        let preview6 = line6.split_once(": ").unwrap().1;
        assert!(preview6.chars().count() > 51, "{preview6}");
    }

    #[test]
    fn build_active_window_catalog_expands_many_labels_and_marks_restorable() {
        let raw_tail = vec![
            json!({"role":"user","content":"initial ask"}), // 0: candidate
            json!({"role":"assistant","content":"omitted-1"}), // 1
            json!({"role":"assistant","content":"omitted-2"}), // 2
            json!({"role":"assistant","content":"omitted-3"}), // 3
            json!({"role":"user","content":"second ask"}),  // 4: protected prompt
            json!({"role":"assistant","content":"tail"}),   // 5: protected tail
        ];
        let labels: Vec<OmittedLabel> = (0..5)
            .map(|i| OmittedLabel {
                range: MsgRange::new(1, 4),
                label: format!("stage {i}"),
            })
            .collect();
        let index = ConversationIndex::build_with_base(&raw_tail, 0);
        let catalog = build_active_window_catalog_with_index(
            &raw_tail,
            0,
            &[MsgRange::new(1, 4)],
            &labels,
            5,
            false,
            true,
            &index,
        );
        assert!(
            catalog.text.contains("[omitted, restorable] (3 messages)"),
            "{}",
            catalog.text
        );
        for i in 0..5 {
            assert!(
                catalog.text.contains(&format!("stage {i}")),
                "missing stage {i}: {}",
                catalog.text
            );
        }
        assert!(
            !catalog.text.contains("(stage 0; stage 1"),
            "{}",
            catalog.text
        );
    }

    #[test]
    fn compact_catalog_prefers_latest_labeled_omissions_under_budget() {
        let mut raw_tail = Vec::new();
        let mut omitted = Vec::new();
        let mut labels = Vec::new();
        for phase in 0..40 {
            let start = raw_tail.len();
            raw_tail.push(json!({"role":"user","content":format!("old phase {phase}")}));
            raw_tail.push(json!({"role":"assistant","content":format!("old answer {phase}")}));
            omitted.push(MsgRange::new(start, start + 2));
            labels.push(OmittedLabel {
                range: MsgRange::new(start, start + 2),
                label: format!("phase {phase}"),
            });
            for step in 0..5 {
                raw_tail.push(json!({
                    "role": "assistant",
                    "content": format!("candidate phase {phase} step {step}")
                }));
            }
        }
        let tail_idx = raw_tail.len();
        raw_tail.push(json!({"role":"user","content":"tail user"}));
        let index = ConversationIndex::build_with_base(&raw_tail, 0);
        let (text, _) = build_compact_range_catalog(
            &raw_tail,
            0,
            &index,
            &omitted,
            &labels,
            &[MsgRange::new(0, tail_idx)],
            200,
            true,
            2_500,
        );
        assert!(
            text.contains("[omitted, restorable]"),
            "missing restorable marker: {text}"
        );
        assert!(text.contains("phase 39"), "latest label missing: {text}");
        assert!(text.contains("[catalog truncated:"), "{text}");
        assert!(text.chars().count() <= 2_500, "{text}");
    }

    #[test]
    fn compact_catalog_keeps_multiline_omitted_block_atomic_and_ordered() {
        let raw_tail = vec![
            json!({"role":"assistant","content":"old 0"}),
            json!({"role":"assistant","content":"old 1"}),
            json!({"role":"user","content":"active ask"}),
        ];
        let labels: Vec<OmittedLabel> = (0..5)
            .map(|i| OmittedLabel {
                range: MsgRange::new(0, 2),
                label: format!("stage {i}"),
            })
            .collect();
        let index = ConversationIndex::build_with_base(&raw_tail, 0);

        let (text, _) = build_compact_range_catalog(
            &raw_tail,
            0,
            &index,
            &[MsgRange::new(0, 2)],
            &labels,
            &[],
            0,
            true,
            1_000,
        );
        let header = text
            .find("[omitted, restorable]")
            .unwrap_or_else(|| panic!("missing omitted header: {text}"));
        let mut previous = header;
        for i in 0..5 {
            let position = text
                .find(&format!("stage {i}"))
                .unwrap_or_else(|| panic!("missing stage {i}: {text}"));
            assert!(position > previous, "multiline block was reordered: {text}");
            previous = position;
        }
        assert!(!text.contains("[catalog truncated:"), "{text}");

        // The same block is atomic under a tight budget: it is dropped as a
        // whole rather than keeping its child lines and losing the header.
        let (tight, _) = build_compact_range_catalog(
            &raw_tail,
            0,
            &index,
            &[MsgRange::new(0, 2)],
            &labels,
            &[],
            0,
            true,
            400,
        );
        assert!(tight.contains("[catalog truncated:"), "{tight}");
        assert!(tight.contains("dropped range [#0,#2)"), "{tight}");
        assert!(!tight.contains("[omitted, restorable]"), "{tight}");
        assert!(!tight.contains("stage 0"), "{tight}");
    }

    #[test]
    fn compact_catalog_protected_ranges_do_not_cross_omitted_spans() {
        let mut raw_tail = Vec::new();
        for i in 0..502 {
            if i == 501 {
                raw_tail.push(json!({"role":"user","content":"anchor"}));
            } else {
                raw_tail.push(json!({"role":"assistant","content":format!("msg {i}")}));
            }
        }
        let index = ConversationIndex::build_with_base(&raw_tail, 0);
        let (text, _) = build_compact_range_catalog(
            &raw_tail,
            0,
            &index,
            &[MsgRange::new(11, 500)],
            &[],
            &[],
            0,
            false,
            64_000,
        );
        assert!(text.contains("[#0,#11) [protected history]"), "{text}");
        assert!(text.contains("#500 assistant [protected]"), "{text}");
        assert!(!text.contains("[#0,#501) [protected history]"), "{text}");
    }

    #[test]
    fn build_active_window_catalog_switches_to_compact_range_anchors_without_truncating_tail() {
        let mut raw_tail = Vec::new();
        // Simulate a long history with many already-omitted earlier turns.
        let mut omitted = Vec::new();
        for phase in 0..90 {
            let base = raw_tail.len();
            raw_tail.push(json!({"role": "user", "content": format!("old phase {phase}")}));
            raw_tail.push(json!({"role": "assistant", "content": format!("old answer {phase}")}));
            omitted.push(MsgRange::new(base, base + 2));
        }
        // Active phase + 1200 candidate messages (600 tool pairs, > 1024 entries).
        let active_user_idx = raw_tail.len();
        raw_tail.push(json!({"role": "user", "content": "current phase: rebuild contourpy"}));
        for i in 0..600 {
            let call_id = format!("c_{i}");
            raw_tail.push(json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": format!("running build step {i}")},
                    {"type": "tool_use", "id": call_id, "name": "Bash", "input": {"command": "echo ok"}}
                ]
            }));
            raw_tail.push(json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": format!("output {i} {}", "x".repeat(80)),
                    "_mink": {"tool_name": "Bash"}
                }]
            }));
        }
        let tail_idx = raw_tail.len();
        raw_tail.push(json!({"role": "user", "content": "tail user"}));

        let catalog = build_active_window_catalog(&raw_tail, 0, &omitted, &[], tail_idx, false);
        assert_eq!(catalog.candidate_count, 1_201);
        let shown = catalog.compact_blocks.expect("expected compact catalog");
        assert!(shown > 0 && shown < catalog.candidate_count);
        assert!(
            catalog.text.chars().count() <= 64_000,
            "compact catalog must stay within 64KB: {}",
            catalog.text.chars().count()
        );
        assert!(
            !catalog.text.contains("...[catalog truncated:"),
            "compact range-anchor view must cover 100% of candidates without truncating: {}",
            catalog.text
        );
        assert!(
            catalog.text.contains("[omitted]"),
            "old omitted prefix should stay visible as an explicit omitted range: {}",
            catalog.text
        );
        assert!(
            catalog.text.contains(&format!("[#{active_user_idx},")),
            "first candidate range should start at #{active_user_idx}: {}",
            catalog.text
        );
        assert!(
            catalog.text.contains(&format!(",#{tail_idx})")),
            "final candidate range must reach #{tail_idx}: {}",
            catalog.text
        );
        assert!(
            catalog
                .text
                .contains(&format!("#{tail_idx} user [protected]")),
            "protected tail should remain visible: {}",
            catalog.text
        );
    }

    #[test]
    fn format_omitted_spans_summarizes_when_exceeding_threshold() {
        let short = (0..8)
            .map(|i| MsgRange::new(i * 2, i * 2 + 1))
            .collect::<Vec<_>>();
        assert_eq!(
            format_omitted_spans(&short),
            "[#0,#1), [#2,#3), [#4,#5), [#6,#7), [#8,#9), [#10,#11), [#12,#13), [#14,#15)"
        );

        let long = (0..19)
            .map(|i| MsgRange::new(i * 3 + 1, i * 3 + 3))
            .collect::<Vec<_>>();
        assert_eq!(
            format_omitted_spans(&long),
            "19 spans ([#1,#57), 38 messages)"
        );
    }

    #[tokio::test]
    async fn pre_fork_guard_allows_profitable_subset_of_fragmented_history() -> Result<()> {
        let backend = ScriptedCuratorBackend::new(
            vec![],
            vec![text_stop_events(
                r#"<projection-proposal>{"omit":["T1"]}</projection-proposal>"#,
            )],
            None,
        );
        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-fragmented",
            |cfg| cfg.context_strategy = crate::config::ContextStrategy::ForkCurator,
            backend,
        )
        .await?;
        let store = &ctx.stores.store;
        store.add_user("previous").await?;
        store.add_assistant(&"x".repeat(3600), "", &[]).await?;
        store.add_user("current").await?;
        // Each isolated "ok" costs more as a tombstone than as plain text.
        for _ in 0..6 {
            store.add_assistant("ok", "", &[]).await?;
            store
                .append_runtime_message(
                    json!({"role":"user","content":"keep this","_mink":{"guidance":true}}),
                )
                .await?;
        }
        store.add_assistant(&"y".repeat(6000), "", &[]).await?;
        let rows = store.lines().await?;
        let shape = MainRequestShape {
            system_prompt: "",
            tools: &[],
            openai_tools: None,
        };
        let before = crate::session::compaction::estimate_candidate_tokens(shape, &rows, None)?;
        let result = run_fork_projection_curator(
            &ctx,
            "model_tool",
            "fold first turn",
            None,
            Arc::new((String::new(), vec![])),
            None,
            rows.len() - 1,
            rows.len(),
            before,
            shape,
            None,
            &ctx.config.model,
            None,
            None,
        )
        .await?;
        let CuratorOutcome::Updated(updated) = result else {
            panic!("profitable subset rejected: {result:?}")
        };
        assert_eq!(updated.omitted_ranges, vec![MsgRange::new(0, 2)]);
        assert!(updated.after_tokens * 10 <= before * 7);
        Ok(())
    }

    #[tokio::test]
    async fn pre_fork_guard_short_circuits_without_subagent_or_llm_call() -> anyhow::Result<()> {
        let backend = ScriptedCuratorBackend::new(Vec::new(), Vec::new(), None);
        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-pre-fork-guard",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            },
            backend.clone(),
        )
        .await?;

        let system = "system".to_string();
        let tools = Vec::new();
        let shape = MainRequestShape {
            system_prompt: &system,
            tools: &tools,
            openai_tools: None,
        };
        let parent_prefix = Arc::new((system.clone(), tools.clone()));
        let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);

        // Case 1: all messages inside protected tail -> candidate_count == 0
        ctx.stores.store.add_user("short user prompt").await?;
        ctx.stores
            .store
            .add_assistant("tail reply", "", &[])
            .await?;
        let active_case1 = ctx.stores.compaction.active_messages().await?;
        let before_case1 =
            crate::session::compaction::estimate_candidate_tokens(shape, &active_case1, None)?;

        let out1 = run_fork_projection_curator(
            &ctx,
            "model_tool",
            "try empty omit",
            None,
            parent_prefix.clone(),
            None,
            0,
            2,
            before_case1,
            shape,
            None,
            &resolved.actual,
            None,
            None,
        )
        .await?;
        match out1 {
            CuratorOutcome::Unchanged { reason } => {
                assert!(
                    reason.contains("no eligible candidate messages"),
                    "{reason}"
                );
            }
            CuratorOutcome::Updated(_) => panic!("expected guard short-circuit"),
        }

        // Case 2: auto_threshold where omitting tiny candidates saves < 10% of a large protected tail
        ctx.stores
            .store
            .add_assistant("tiny middle step", "", &[])
            .await?;
        ctx.stores
            .store
            .add_assistant(&"large protected tail reply ".repeat(150), "", &[])
            .await?;
        let active_case2 = ctx.stores.compaction.active_messages().await?;
        let before_case2 =
            crate::session::compaction::estimate_candidate_tokens(shape, &active_case2, None)?;

        let out2 = run_fork_projection_curator(
            &ctx,
            "auto_threshold",
            "soft threshold",
            None,
            parent_prefix.clone(),
            None,
            3,
            4,
            before_case2,
            shape,
            None,
            &resolved.actual,
            None,
            None,
        )
        .await?;
        match out2 {
            CuratorOutcome::Unchanged { reason } => {
                assert!(
                    reason.contains("insufficient eligible token reduction"),
                    "{reason}"
                );
            }
            CuratorOutcome::Updated(_) => panic!("expected <10% guard short-circuit"),
        }

        assert!(
            backend.recorded().is_empty(),
            "Pre-Fork Guard must make zero LLM calls"
        );
        let subagents_dir = ctx.stores.store.path().parent().unwrap().join("subagents");
        assert!(
            !subagents_dir.exists(),
            "Pre-Fork Guard must not create subagent directories"
        );

        ctx.flush_event_log().await?;
        let events_raw = tokio::fs::read_to_string(&ctx.paths.events_path).await?;
        let proj_events: Vec<Value> = events_raw
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["type"] == "context_projection")
            .collect();
        assert_eq!(proj_events.len(), 2);
        for ev in proj_events {
            assert_eq!(ev["outcome"], "unchanged");
            assert!(ev.get("curator_session_id").is_none());
            assert_eq!(ev["duration_ms"], 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn run_fork_projection_curator_stops_on_budget_check() -> Result<()> {
        let backend = ScriptedCuratorBackend::new(vec![], vec![], None);
        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-budget-check",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            },
            backend.clone(),
        )
        .await?;
        let parent_prefix = Arc::new(("sys".to_string(), Vec::new()));
        let shape = MainRequestShape {
            system_prompt: &parent_prefix.0,
            tools: &parent_prefix.1,
            openai_tools: None,
        };
        let exhausted: Arc<dyn Fn() -> Result<()> + Send + Sync> =
            Arc::new(|| anyhow::bail!("goal review budget exhausted"));
        let err = run_fork_projection_curator(
            &ctx,
            "auto_threshold",
            "soft threshold",
            None,
            parent_prefix.clone(),
            None,
            0,
            0,
            5_000,
            shape,
            None,
            "flash",
            None,
            Some(exhausted),
        )
        .await
        .expect_err("exhausted budget must stop curator");
        assert!(err.to_string().contains("budget exhausted"), "{err}");
        assert!(backend.recorded().is_empty());
        Ok(())
    }

    #[test]
    fn parse_projection_proposal_handles_corrupted_closing_tags_only_with_complete_json() {
        let dsml_tail = "<projection-proposal>{\"omit_ranges\":[[1,4]],\"rationale\":\"done\"}</｜｜DSML｜｜ parameter>\n</｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";
        let parsed = parse_projection_proposal(dsml_tail).unwrap();
        assert_eq!(parsed.omit_ranges, vec![MsgRange::new(1, 4)]);
        assert_eq!(parsed.rationale.as_deref(), Some("done"));

        let short_tag = "<projection-proposal>{\"omit_ranges\":[[2,6]]}</proposal>";
        assert_eq!(
            parse_projection_proposal(short_tag).unwrap().omit_ranges,
            vec![MsgRange::new(2, 6)]
        );

        let fenced_short_tag =
            "<projection-proposal>\n```json\n{\"omit_ranges\":[[3,5]]}\n```\n</proposal>";
        assert_eq!(
            parse_projection_proposal(fenced_short_tag)
                .unwrap()
                .omit_ranges,
            vec![MsgRange::new(3, 5)]
        );

        // Truly unclosed / truncated / trailing-prose inputs must still fail.
        assert!(
            parse_projection_proposal("<projection-proposal>{\"omit_ranges\":[[1,4]]}").is_err()
        );
        assert!(parse_projection_proposal("<projection-proposal>{\"omit_ranges\":[[1,4").is_err());
        assert!(
            parse_projection_proposal(
                "<projection-proposal>{\"omit_ranges\":[[1,4]]} still writing prose"
            )
            .is_err()
        );

        // Degenerate zero-width [x, x) span alongside valid ranges is skipped safely.
        let mixed_empty = "<projection-proposal>{\"omit_ranges\":[[2783,2783],[2784,3600]]}</projection-proposal>";
        assert_eq!(
            parse_projection_proposal(mixed_empty).unwrap().omit_ranges,
            vec![MsgRange::new(2784, 3600)]
        );
    }

    #[tokio::test]
    async fn e2e_select_projection_with_in_progress_todo_skips_todo_reminder() -> anyhow::Result<()>
    {
        let large_text = "detailed intermediate log ".repeat(900);
        let backend = ScriptedCuratorBackend::new(
            vec![
                text_stop_events(&large_text),
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "call_sel_todo",
                    json!({"reason": "phase 1 done", "focus": "keep phase 2 state"}),
                )]),
                text_stop_events("finished after projection"),
            ],
            vec![text_stop_events(
                "<projection-proposal>{\"omit\":[\"T1\"]}</projection-proposal>",
            )],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-in-progress-todo",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            },
            backend.clone(),
        )
        .await?;

        // Populate a persisted in_progress todo item in the parent session.
        // The forked curator retains todos.json, and must NOT be intercepted
        // by <todo-final-reminder> because its ToolExecutionMask blocks TodoAdvance.
        let added = ctx.stores.todo_store.apply_structure(
            0,
            crate::session::todo::TodoChanges {
                add: vec![crate::session::todo::TodoAdd {
                    content: "Rebuild contourpy with OHOS clang".into(),
                }],
                ..Default::default()
            },
        )?;
        ctx.stores.todo_store.advance(
            added.snapshot.revision,
            crate::session::todo::TodoTransitions {
                activate: vec!["T0001".into()],
                ..Default::default()
            },
        )?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        assert_eq!(
            executor.execute("phase 1", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(
            executor.execute("phase 2", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );

        let curator_reqs: Vec<_> = backend
            .recorded()
            .into_iter()
            .filter(|r| matches!(r.purpose, crate::llm::client::LlmPurpose::SubAgent { .. }))
            .collect();
        assert_eq!(
            curator_reqs.len(),
            1,
            "curator must finish in 1 round without <todo-final-reminder> follow-up"
        );
        // Msg #0 is the persisted <todo-sync> checkpoint (protected); T1 covers
        // [1, 4) (#1 user "phase 1", #2 assistant reply, #3 <todo-final-reminder>).
        // The projection ran inside turn 1, so #1 — the prompt that turn is still
        // answering — stays; only the consumed reply and the reminder fold.
        assert_eq!(
            ctx.stores.compaction.current_state()?.omitted_ranges,
            vec![MsgRange::new(2, 4)]
        );
        Ok(())
    }

    #[test]
    fn parse_and_resolve_hierarchical_omit_labels_and_restore() {
        let raw = vec![
            json!({"role": "user", "content": "u1"}),
            json!({
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "c1", "name": "Read", "input": {"path": "a"}}]
            }),
            json!({
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "body"}]
            }),
            json!({"role": "assistant", "content": "a1"}),
            json!({"role": "user", "content": "u2"}),
            json!({"role": "assistant", "content": "a2"}),
        ];
        let index = ConversationIndex::build(&raw);
        let text = r#"<projection-proposal>{"omit":[{"span":"T1","label":"setup & read a"},"T2.1"],"restore":["T1.1"],"rationale":"trim and recall"}</projection-proposal>"#;
        let parsed = parse_projection_proposal(text).unwrap();
        assert_eq!(parsed.omit.len(), 2);
        assert_eq!(parsed.restore, vec!["T1.1"]);

        let resolved = resolve_proposal(&parsed, &index, MsgRange::new(0, raw.len())).unwrap();
        assert_eq!(
            resolved.omit_ranges,
            vec![MsgRange::new(0, 4), MsgRange::new(5, 6)]
        );
        assert_eq!(resolved.restore_ranges, vec![MsgRange::new(1, 3)]);
        assert_eq!(
            resolved.omitted_labels,
            vec![OmittedLabel {
                range: MsgRange::new(0, 4),
                label: "setup & read a".to_string(),
            }]
        );
        assert!(resolved.skipped.is_empty());
    }

    #[test]
    fn legacy_omit_ranges_use_the_active_window_even_with_a_full_index() {
        let raw = vec![json!({"role":"user","content":"turn"}); 8];
        let index = ConversationIndex::build(&raw);
        let resolve = |ranges: &str| {
            let parsed = parse_projection_proposal(&format!(
                r#"<projection-proposal>{{"omit_ranges":{ranges}}}</projection-proposal>"#
            ))
            .unwrap();
            resolve_proposal(&parsed, &index, MsgRange::new(3, raw.len()))
        };
        let exact = resolve("[[3,8]]").unwrap();
        assert!(!exact.skipped_omit);
        assert_eq!(exact.omit_ranges, [MsgRange::new(3, 8)]);
        assert!(resolve("[[0,3],[8,9]]").is_err());
        let partial = resolve("[[1,4],[5,10]]").unwrap();
        assert!(partial.skipped_omit);
        assert_eq!(
            partial.omit_ranges,
            [MsgRange::new(3, 4), MsgRange::new(5, 8)]
        );
        assert_eq!(
            partial.skipped,
            [
                "omit [1,4) clipped to [3,4)",
                "omit [5,10) clipped to [5,8)"
            ]
        );
    }

    #[test]
    fn resolve_proposal_keeps_valid_spans_when_a_sibling_is_unresolvable() {
        let raw = vec![
            json!({"role": "user", "content": "u1"}),
            json!({"role": "assistant", "content": "a1"}),
            json!({"role": "user", "content": "u2"}),
            json!({"role": "assistant", "content": "a2"}),
        ];
        let index = ConversationIndex::build(&raw);
        let text = r#"<projection-proposal>{"omit":["T1","T99"],"restore":["T2","T1.9"],"rationale":"mixed"}</projection-proposal>"#;
        let parsed = parse_projection_proposal(text).unwrap();

        // One hallucinated reference must not discard the sibling valid spans.
        let resolved = resolve_proposal(&parsed, &index, MsgRange::new(0, raw.len())).unwrap();
        assert_eq!(resolved.omit_ranges, vec![MsgRange::new(0, 2)]);
        assert_eq!(resolved.restore_ranges, vec![MsgRange::new(2, 4)]);
        assert_eq!(resolved.skipped.len(), 2, "{:?}", resolved.skipped);
        assert!(resolved.skipped.iter().any(|s| s.contains("T99")));
        assert!(resolved.skipped.iter().any(|s| s.contains("T1.9")));
    }

    #[test]
    fn resolve_proposal_fails_only_when_nothing_addresses_the_conversation() {
        let raw = vec![json!({"role": "user", "content": "u1"})];
        let index = ConversationIndex::build(&raw);
        let text = r#"<projection-proposal>{"omit":["T99"]}</projection-proposal>"#;
        let parsed = parse_projection_proposal(text).unwrap();

        let error = resolve_proposal(&parsed, &index, MsgRange::new(0, raw.len())).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no span in the proposal addresses"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn e2e_hierarchical_omit_with_label_and_verbatim_restore() -> anyhow::Result<()> {
        let turn1_secret = "TURN1_VERBATIM_CONFIG_TOKEN ".repeat(1000);
        let turn2_noise = "TURN2_BUILD_NOISE ".repeat(60);
        let backend = ScriptedCuratorBackend::new(
            vec![
                // Turn 1: produces secret
                text_stop_events(&turn1_secret),
                // Turn 2: produces noise
                text_stop_events(&turn2_noise),
                // Turn 3 round 1: omit T1 with semantic label
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "sel_omit_t1",
                    json!({"reason": "fold completed Turn 1", "focus": "keep Turn 2"}),
                )]),
                // Turn 3 round 2: finish Turn 3
                text_stop_events("turn 3 done"),
                // Turn 4 round 1: recall T1 verbatim while folding T2
                tool_call_stop_events(vec![(
                    "SelectProjection",
                    "sel_restore_t1",
                    json!({"reason": "need Turn 1 verbatim config back", "focus": "restore T1, omit T2"}),
                )]),
                text_stop_events("restored and finished"),
            ],
            vec![
                // Curator #1: omit T1 with label
                text_stop_events(
                    "<projection-proposal>{\"omit\":[{\"span\":\"T1\",\"label\":\"initial config setup\"}]}</projection-proposal>",
                ),
                // Curator #2: restore T1 and omit T2
                text_stop_events(
                    "<projection-proposal>{\"omit\":[{\"span\":\"T2\",\"label\":\"noisy build logs\"}],\"restore\":[\"T1\"]}</projection-proposal>",
                ),
            ],
            None,
        );

        let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
            "curator-e2e-hierarchical-restore",
            |cfg| {
                cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
                // Small window so growth cooldown passes between Turn 3 and Turn 4
                cfg.max_context_tokens = 40_000;
                cfg.max_tokens = 2_000;
                cfg.context_reserve_tokens = 2_000;
            },
            backend.clone(),
        )
        .await?;

        let mut executor = crate::agent::turn::TurnExecutor::new(ctx.clone());
        assert_eq!(
            executor.execute("turn 1 setup", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(
            executor.execute("turn 2 build", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );
        assert_eq!(
            executor.execute("turn 3 fold t1", None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );

        // After Turn 3: T1 ([0, 2)) is omitted with its semantic label visible in active_messages.
        let state_after_t3 = ctx.stores.compaction.current_state()?;
        assert_eq!(state_after_t3.omitted_ranges, vec![MsgRange::new(0, 2)]);
        assert_eq!(state_after_t3.omitted_labels.len(), 1);
        assert_eq!(
            state_after_t3.omitted_labels[0].label,
            "initial config setup"
        );
        let active_t3 = serde_json::to_string(&ctx.stores.compaction.active_messages().await?)?;
        assert!(active_t3.contains("T1"), "{active_t3}");
        assert!(active_t3.contains("initial config setup"), "{active_t3}");
        assert!(
            !active_t3.contains("TURN1_VERBATIM_CONFIG_TOKEN"),
            "{active_t3}"
        );

        // Pad Turn 4 user message enough to clear the 10% growth cooldown from Turn 3.
        let pad_turn4 = format!("turn 4 recall {}", "context growth ".repeat(900));
        assert_eq!(
            executor.execute(&pad_turn4, None).await?.0,
            crate::agent::turn::TurnDecision::Stop
        );

        // After Turn 4: T1 is restored verbatim, T2 ([2, 4)) is omitted with its label.
        let state_after_t4 = ctx.stores.compaction.current_state()?;
        assert_eq!(state_after_t4.omitted_ranges, vec![MsgRange::new(2, 4)]);
        assert_eq!(state_after_t4.omitted_labels.len(), 1);
        assert_eq!(state_after_t4.omitted_labels[0].label, "noisy build logs");
        let active_t4 = serde_json::to_string(&ctx.stores.compaction.active_messages().await?)?;
        assert!(
            active_t4.contains("TURN1_VERBATIM_CONFIG_TOKEN"),
            "{active_t4}"
        );
        assert!(!active_t4.contains("TURN2_BUILD_NOISE"), "{active_t4}");
        assert!(active_t4.contains("noisy build logs"), "{active_t4}");
        Ok(())
    }

    #[test]
    fn resolve_proposal_skips_out_of_window_t_spans() {
        let raw = vec![
            json!({"role": "user", "content": "t1"}),
            json!({"role": "assistant", "content": "a1"}),
            json!({"role": "user", "content": "t2"}),
            json!({"role": "assistant", "content": "a2"}),
        ];
        let index = ConversationIndex::build(&raw);
        let parsed = parse_projection_proposal(
            r#"<projection-proposal>{"omit":["T1","T2"],"restore":["T1"]}</projection-proposal>"#,
        )
        .unwrap();
        let resolved = resolve_proposal(&parsed, &index, MsgRange::new(2, 4)).unwrap();
        assert_eq!(resolved.omit_ranges, vec![MsgRange::new(2, 4)]);
        assert!(resolved.restore_ranges.is_empty());
        assert!(resolved.skipped.iter().any(|s| s.contains("omit T1")));
        assert!(resolved.skipped.iter().any(|s| s.contains("restore T1")));
    }
}
