//! Clean turn-level projection (`turns.jsonl`), legacy read-only backfill,
//! and compact agent history formatting.
//!
//! `turns.jsonl` is a derived projection of `conversation.jsonl`: write errors
//! warn once to stderr and never latch `PersistenceFault` or interrupt turns.

use crate::agent::orchestrator::TurnStatus;
use crate::context::AgentSharedContext;
use crate::tools::metadata::ToolStatus;
use crate::ui::ArtifactDisplay;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub const TURN_RECORD_VERSION: u8 = 1;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnRecord {
    pub version: u8,
    pub billing_turn_id: String,
    pub started_at: String,
    pub completed_at: String,
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub internal: bool,
    pub status: TurnStatus,
    pub user: String,
    pub assistant: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub intermediate_outputs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub touched_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subagents: Vec<TurnSubAgentRef>,
    pub tool_call_count: u32,
    pub tool_error_count: u32,
    pub start_seq: usize,
    pub end_seq: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnSubAgentRef {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub status: String,
}

/// Append-only journal for `<session_dir>/turns.jsonl`.
pub struct TurnsJournal {
    path: PathBuf,
    write_lock: Mutex<()>,
    tail_repaired: AtomicBool,
    warned: AtomicBool,
}

impl TurnsJournal {
    pub fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            write_lock: Mutex::new(()),
            tail_repaired: AtomicBool::new(false),
            warned: AtomicBool::new(false),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&self, record: &TurnRecord) -> Result<()> {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        crate::session::jsonl::append_line_checked(&self.path, &line, false, &self.tail_repaired)
    }

    /// Best-effort append: logs at most one stderr warning on failure and never
    /// raises `PersistenceFault`.
    pub fn append_best_effort(&self, record: &TurnRecord) {
        if let Err(error) = self.append(record) {
            self.warn_once(&format!(
                "failed to append turn projection {}: {error:#}",
                self.path.display()
            ));
        }
    }

    fn warn_once(&self, message: &str) {
        if !self.warned.swap(true, Ordering::SeqCst) {
            eprintln!("[mink] Warning: {message}");
        }
    }
}

pub(crate) struct TurnProjectionSpec {
    pub billing_turn_id: String,
    pub started_at: String,
    pub completed_at: String,
    pub elapsed_ms: u64,
    pub internal: bool,
    pub status: TurnStatus,
    pub fallback_user: String,
    pub fallback_assistant: String,
    pub tool_call_count: Option<u32>,
    pub tool_error_count: Option<u32>,
    pub start_seq: usize,
    pub end_seq: usize,
}

/// Persist a turn projection from the physical `conversation.jsonl` range
/// `(start_seq + 1)..=end_seq`. No-op when `start_seq >= end_seq`.
pub(crate) async fn append_turn_projection(ctx: &AgentSharedContext, spec: TurnProjectionSpec) {
    if spec.start_seq >= spec.end_seq {
        return;
    }
    let conv_path = ctx.stores.store.path().clone();
    let turns = ctx.stores.turns.clone();
    let task = tokio::task::spawn_blocking(move || {
        let rows = match read_physical_range(&conv_path, spec.start_seq, spec.end_seq) {
            Ok(rows) => rows,
            Err(error) => {
                turns.warn_once(&format!(
                    "failed to read {} for turn projection: {error:#}",
                    conv_path.display()
                ));
                return;
            }
        };
        let record = extract_turn_record(&rows, spec);
        turns.append_best_effort(&record);
    });
    if let Err(error) = task.await {
        ctx.stores
            .turns
            .warn_once(&format!("turn projection task failed: {error}"));
    }
}

/// Read `turns.jsonl` if present (backfilling any preceding legacy turns from
/// `conversation.jsonl` in memory when `turns.jsonl` starts mid-session);
/// otherwise perform a read-only in-memory backfill from `conversation.jsonl`
/// without modifying the session directory.
///
/// Backfill scans `conversation.jsonl` once and only parses rows that fall in
/// a gap not covered by a persisted turn. A complete projection therefore
/// costs one streaming pass and no JSON parsing. If that scan fails while
/// persisted turns exist, the persisted records are returned with a warning
/// instead of failing the whole read.
pub fn read_turns(session_dir: &Path) -> Result<Vec<TurnRecord>> {
    let turns_path = session_dir.join("turns.jsonl");
    let conv_path = session_dir.join("conversation.jsonl");
    let min_seq = read_fork_start_seq(session_dir).unwrap_or(0);

    let persisted = read_turn_records(&turns_path)?;

    let Some(records) = persisted else {
        if !conv_path.exists() {
            return Ok(Vec::new());
        }
        let seq_rows = read_all_physical_rows(&conv_path)?;
        return Ok(backfill_turns_from_rows(&seq_rows, min_seq, None));
    };

    if !conv_path.exists() {
        return Ok(records);
    }

    match backfill_turn_gaps(&conv_path, min_seq, &records) {
        Ok((prefixes, tail)) => {
            let mut out = Vec::with_capacity(records.len() + tail.len());
            for (record, prefix) in records.into_iter().zip(prefixes) {
                out.extend(prefix);
                out.push(record);
            }
            out.extend(tail);
            Ok(out)
        }
        Err(error) if records.is_empty() => Err(error),
        Err(error) => {
            eprintln!(
                "[mink] Warning: failed to backfill turns from {}: {error:#}; \
                 returning {} persisted turn(s)",
                conv_path.display(),
                records.len()
            );
            Ok(records)
        }
    }
}

fn read_turn_records(path: &Path) -> Result<Option<Vec<TurnRecord>>> {
    let mut lines = match crate::session::jsonl::JsonlLines::open(path) {
        Ok(lines) => lines,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut records = Vec::new();
    while let Some(line) = lines.next_line()? {
        let terminated = line.terminated;
        if line.oversized {
            if !terminated {
                break;
            }
            continue;
        }
        let Ok(text) = line.text() else {
            if !terminated {
                break;
            }
            anyhow::bail!(
                "{} is not valid UTF-8 at line {}",
                path.display(),
                line.number
            );
        };
        if text.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<TurnRecord>(text) {
            Ok(record) => records.push(record),
            Err(_) if !terminated => break,
            Err(_) => continue,
        }
    }
    Ok(Some(records))
}

fn backfill_turns_from_rows(
    seq_rows: &[(usize, Value)],
    min_seq: usize,
    max_seq_inclusive: Option<usize>,
) -> Vec<TurnRecord> {
    let mut groups: Vec<(usize, usize, bool, Vec<Value>)> = Vec::new();
    let mut current: Option<(usize, usize, bool, Vec<Value>)> = None;

    for (seq, row) in seq_rows {
        let seq = *seq;
        if seq <= min_seq {
            continue;
        }
        if max_seq_inclusive.is_some_and(|limit| seq > limit) {
            break;
        }
        if let Some(is_internal) = classify_turn_start(row) {
            if let Some(finished) = current.take() {
                groups.push(finished);
            }
            current = Some((seq.saturating_sub(1), seq, is_internal, vec![row.clone()]));
        } else if let Some((_, end_seq, _, rows)) = current.as_mut() {
            *end_seq = seq;
            rows.push(row.clone());
        }
    }
    if let Some(finished) = current {
        groups.push(finished);
    }

    groups
        .into_iter()
        .map(|(start_seq, end_seq, internal, rows)| {
            extract_turn_record(
                &rows,
                TurnProjectionSpec {
                    billing_turn_id: String::new(),
                    started_at: String::new(),
                    completed_at: String::new(),
                    elapsed_ms: 0,
                    internal,
                    status: TurnStatus::Ok,
                    fallback_user: String::new(),
                    fallback_assistant: String::new(),
                    tool_call_count: None,
                    tool_error_count: None,
                    start_seq,
                    end_seq,
                },
            )
        })
        // Tail markers written via `append_internal_tail` carry `_mink.internal: true`
        // with no assistant reply or tool calls; skip them on backfill while
        // preserving the preceding turn's exact `end_seq`.
        .filter(|record| {
            !(record.internal
                && record.assistant.is_empty()
                && record.tool_call_count == 0
                && record.intermediate_outputs.is_empty())
        })
        .collect()
}

/// Stream `conversation.jsonl` once and backfill only the ranges not covered
/// by persisted turns.
///
/// Returns one prefix list per persisted record (empty when the record leaves
/// no gap before it) plus the trailing turns after the last record. Rows that
/// fall inside a persisted range are counted but never deserialized.
fn backfill_turn_gaps(
    conv_path: &Path,
    min_seq: usize,
    records: &[TurnRecord],
) -> Result<(Vec<Vec<TurnRecord>>, Vec<TurnRecord>)> {
    let mut lines = crate::session::jsonl::JsonlLines::open(conv_path)?;
    let mut scanned = 0usize;
    let mut cursor = min_seq;
    let mut prefixes = Vec::with_capacity(records.len());
    for record in records {
        if record.start_seq > cursor {
            let rows = scan_physical_rows(
                &mut lines,
                conv_path,
                &mut scanned,
                cursor,
                Some(record.start_seq),
            )?;
            prefixes.push(backfill_turns_from_rows(
                &rows,
                cursor,
                Some(record.start_seq),
            ));
        } else {
            prefixes.push(Vec::new());
        }
        cursor = cursor.max(record.end_seq);
    }
    let rows = scan_physical_rows(&mut lines, conv_path, &mut scanned, cursor, None)?;
    let tail = if rows.is_empty() {
        Vec::new()
    } else {
        backfill_turns_from_rows(&rows, cursor, None)
    };
    Ok((prefixes, tail))
}

/// Collect physical rows with `start_seq < seq <= end_seq` from a streaming
/// conversation reader. Rows outside the range only advance `scanned`.
fn scan_physical_rows(
    lines: &mut crate::session::jsonl::JsonlLines,
    path: &Path,
    scanned: &mut usize,
    start_seq: usize,
    end_seq: Option<usize>,
) -> Result<Vec<(usize, Value)>> {
    let mut rows = Vec::new();
    loop {
        if end_seq.is_some_and(|end| *scanned >= end) {
            break;
        }
        let Some(line) = lines.next_line()? else {
            break;
        };
        *scanned = line.number;
        let seq = *scanned;
        let terminated = line.terminated;
        if line.oversized {
            if !terminated {
                break;
            }
            continue;
        }
        if seq <= start_seq {
            continue;
        }
        let Ok(text) = line.text() else {
            if !terminated {
                break;
            }
            anyhow::bail!("{} is not valid UTF-8 at line {seq}", path.display());
        };
        if text.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(text) {
            Ok(value) => rows.push((seq, value)),
            Err(_) if !terminated => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(rows)
}

/// Format non-internal turns into a compact `<history_turns>` block bounded by
/// `max_chars`. Oldest turns are dropped first; if even the newest single turn
/// exceeds `max_chars`, it is truncated at a UTF-8 char boundary with `…`.
pub fn format_turns_for_agent(turns: &[TurnRecord], max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let visible: Vec<&TurnRecord> = turns.iter().filter(|turn| !turn.internal).collect();
    if visible.is_empty() {
        return String::new();
    }

    let rendered_turns: Vec<String> = visible
        .iter()
        .enumerate()
        .map(|(idx, turn)| {
            let mut block = format!(
                "Turn {} | User: {}\nAssistant: {}",
                idx + 1,
                turn.user,
                turn.assistant
            );
            if !turn.touched_files.is_empty() {
                block.push_str("\nFiles: ");
                block.push_str(&turn.touched_files.join(", "));
            }
            block
        })
        .collect();

    let wrap = |blocks: &[String]| -> String {
        format!("<history_turns>\n{}\n</history_turns>", blocks.join("\n\n"))
    };

    for start in 0..rendered_turns.len() {
        let candidate = wrap(&rendered_turns[start..]);
        if candidate.chars().count() <= max_chars {
            return candidate;
        }
    }

    let newest = wrap(&rendered_turns[rendered_turns.len() - 1..]);
    truncate_chars_with_ellipsis(&newest, max_chars)
}

pub(crate) fn extract_turn_record(rows: &[Value], params: TurnProjectionSpec) -> TurnRecord {
    let user = rows
        .iter()
        .find(|row| classify_turn_start(row).is_some())
        .map(extract_user_text)
        .filter(|text| !text.is_empty())
        .unwrap_or(params.fallback_user);

    let mut final_assistant_idx: Option<usize> = None;
    let mut assistant = String::new();
    for (idx, row) in rows.iter().enumerate().rev() {
        if row.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let text = extract_assistant_text(row);
        if !text.trim().is_empty() {
            final_assistant_idx = Some(idx);
            assistant = text;
            break;
        }
    }
    if assistant.trim().is_empty() && !params.fallback_assistant.is_empty() {
        assistant = params.fallback_assistant;
    }

    let mut intermediate_outputs = Vec::new();
    for (idx, row) in rows.iter().enumerate() {
        if Some(idx) == final_assistant_idx
            || row.get("role").and_then(Value::as_str) != Some("assistant")
        {
            continue;
        }
        if !assistant_has_tool_use(row) {
            continue;
        }
        let text = extract_assistant_text(row);
        let trimmed = text.trim();
        if !trimmed.is_empty() && is_substantive_intermediate(trimmed) {
            intermediate_outputs.push(trimmed.to_string());
        }
    }

    let mut tool_calls_by_id: HashMap<&str, (&str, &Value)> = HashMap::new();
    let mut counted_tool_calls: u32 = 0;
    for row in rows {
        if row.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(blocks) = row.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            counted_tool_calls = counted_tool_calls.saturating_add(1);
            if let (Some(id), Some(name)) = (
                block.get("id").and_then(Value::as_str),
                block.get("name").and_then(Value::as_str),
            ) {
                let input = block.get("input").unwrap_or(&Value::Null);
                tool_calls_by_id.insert(id, (name, input));
            }
        }
    }

    let mut touched_files = Vec::new();
    let mut seen_files = HashSet::new();
    let mut artifacts = Vec::new();
    let mut seen_artifacts = HashSet::new();
    let mut subagents = Vec::new();
    let mut counted_tool_errors: u32 = 0;

    for row in rows {
        let Some(blocks) = row.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let mink = &block["_mink"];
            let status = mink
                .get("status")
                .cloned()
                .and_then(|value| serde_json::from_value::<ToolStatus>(value).ok());
            if status.is_some_and(|st| !st.is_success()) {
                counted_tool_errors = counted_tool_errors.saturating_add(1);
            }

            if status.is_some_and(ToolStatus::is_success)
                && let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str)
            {
                let call = tool_calls_by_id.get(tool_use_id).copied();
                let tool_name = mink
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .or_else(|| call.map(|(name, _)| name));
                if let (Some(tool_name), Some((_, input))) = (tool_name, call) {
                    collect_touched_files(tool_name, input, &mut seen_files, &mut touched_files);
                }
            }

            if let Some(raw_artifacts) = mink.get("artifacts")
                && let Ok(parsed) =
                    serde_json::from_value::<Vec<ArtifactDisplay>>(raw_artifacts.clone())
            {
                for artifact in parsed {
                    if !artifact.id.is_empty() && seen_artifacts.insert(artifact.id.clone()) {
                        artifacts.push(artifact.id);
                    }
                }
            }

            if let Some(sa) = mink.get("sub_agent").and_then(Value::as_object)
                && let Some(session_id) = sa
                    .get("session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            {
                let label = sa.get("label").and_then(Value::as_str).map(str::to_string);
                let status = sa
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                subagents.push(TurnSubAgentRef {
                    session_id: session_id.to_string(),
                    label,
                    status,
                });
            }
        }
    }

    TurnRecord {
        version: TURN_RECORD_VERSION,
        billing_turn_id: params.billing_turn_id,
        started_at: params.started_at,
        completed_at: params.completed_at,
        elapsed_ms: params.elapsed_ms,
        internal: params.internal,
        status: params.status,
        user,
        assistant,
        intermediate_outputs,
        touched_files,
        artifacts,
        subagents,
        tool_call_count: params.tool_call_count.unwrap_or(counted_tool_calls),
        tool_error_count: params.tool_error_count.unwrap_or(counted_tool_errors),
        start_seq: params.start_seq,
        end_seq: params.end_seq,
    }
}

/// Classify whether a conversation row opens a turn.
///
/// Returns `Some(is_internal)` for turn-opening user messages (either human
/// inputs or `InternalTurnRequest` rows carrying `_mink.internal: true`), and
/// `None` for mid-turn runtime injections, todo/plan state transitions, human
/// guidance, tool results, and assistant rows.
fn classify_turn_start(row: &Value) -> Option<bool> {
    if row.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    if row.get("internal") == Some(&Value::Bool(true)) {
        return None;
    }
    let mink = row.get("_mink");
    if let Some(mink) = mink
        && (mink.get("todo_state_kind").is_some()
            || mink.get("plan_transaction_id").is_some()
            || mink.get("guidance") == Some(&Value::Bool(true)))
    {
        return None;
    }
    if row
        .get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
        })
    {
        return None;
    }
    let is_internal = mink.and_then(|m| m.get("internal")) == Some(&Value::Bool(true));
    Some(is_internal)
}

fn extract_user_text(row: &Value) -> String {
    let mut parts = Vec::new();
    match row.get("content") {
        Some(Value::String(text)) => {
            if !text.is_empty() {
                parts.push(text.clone());
            }
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            parts.push(text.to_string());
                        }
                    }
                    Some("image_url" | "image" | "tool_attachment") => {
                        let name = block
                            .get("name")
                            .or_else(|| block.get("filename"))
                            .and_then(Value::as_str)
                            .or_else(|| {
                                block
                                    .get("url")
                                    .and_then(Value::as_str)
                                    .filter(|url| !url.starts_with("data:"))
                            })
                            .or_else(|| {
                                block
                                    .pointer("/image_url/url")
                                    .and_then(Value::as_str)
                                    .filter(|url| !url.starts_with("data:"))
                            });
                        match name {
                            Some(name) if !name.is_empty() => {
                                parts.push(format!("[image: {name}]"))
                            }
                            _ => parts.push("[image]".to_string()),
                        }
                    }
                    Some("file") => {
                        let name = block
                            .get("name")
                            .or_else(|| block.get("filename"))
                            .or_else(|| block.get("path"))
                            .and_then(Value::as_str)
                            .unwrap_or("attachment");
                        parts.push(format!("[file: {name}]"));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    if let Some(ids) = row
        .pointer("/_mink/attachment_ids")
        .and_then(Value::as_array)
    {
        for id in ids.iter().filter_map(Value::as_str) {
            if !id.is_empty() {
                parts.push(format!("[attachment: {id}]"));
            }
        }
    }
    parts.join("\n")
}

fn extract_assistant_text(row: &Value) -> String {
    match row.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => {
            let mut out = String::new();
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push_str(text);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn assistant_has_tool_use(row: &Value) -> bool {
    row.get("content")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        })
}

fn weighted_width(text: &str) -> usize {
    text.chars()
        .map(|ch| if ch.is_ascii() { 1 } else { 2 })
        .sum()
}

fn starts_with_list_marker(text: &str) -> bool {
    if text.starts_with("- ") || text.starts_with("* ") || text.starts_with("+ ") {
        return true;
    }
    let digit_count = text.bytes().take_while(|b| b.is_ascii_digit()).count();
    digit_count > 0
        && (text[digit_count..].starts_with(". ") || text[digit_count..].starts_with(") "))
}

fn is_substantive_intermediate(trimmed: &str) -> bool {
    trimmed.contains('\n')
        || trimmed.contains("```")
        || starts_with_list_marker(trimmed)
        || weighted_width(trimmed) >= 80
}

fn collect_touched_files(
    tool_name: &str,
    input: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<String>,
) {
    let mut push_path = |path: &str| {
        if !path.is_empty() && seen.insert(path.to_string()) {
            out.push(path.to_string());
        }
    };

    match tool_name {
        "Write" => {
            if let Some(path) = input.get("path").and_then(Value::as_str) {
                push_path(path);
            }
        }
        "Edit" => {
            if let Some(raw_patch) = input.get("input").and_then(Value::as_str) {
                if let Ok(patch) = crate::tools::hashline::parse(raw_patch) {
                    for section in patch.sections {
                        push_path(&section.path);
                        for op in section.operations {
                            if let crate::tools::hashline::Operation::Move { destination } = op {
                                push_path(&destination);
                            }
                        }
                    }
                }
            } else if let Some(path) = input.get("path").and_then(Value::as_str) {
                push_path(path);
            }
        }
        _ => {}
    }
}

fn read_physical_range(path: &Path, start_seq: usize, end_seq: usize) -> Result<Vec<Value>> {
    let mut lines = crate::session::jsonl::JsonlLines::open(path)?;
    let mut rows = Vec::new();
    while let Some(line) = lines.next_line()? {
        let seq = line.number;
        if seq > end_seq {
            break;
        }
        let terminated = line.terminated;
        if line.oversized {
            if !terminated {
                break;
            }
            anyhow::bail!("physical JSONL row #{seq} exceeds size limit");
        }
        if seq <= start_seq {
            continue;
        }
        let text = match line.text() {
            Ok(text) => text,
            Err(_) if !terminated => break,
            Err(error) => return Err(error.into()),
        };
        if text.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(text) {
            Ok(value) => rows.push(value),
            Err(_) if !terminated => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(rows)
}

fn read_all_physical_rows(path: &Path) -> Result<Vec<(usize, Value)>> {
    let mut lines = crate::session::jsonl::JsonlLines::open(path)?;
    let mut rows = Vec::new();
    while let Some(line) = lines.next_line()? {
        let seq = line.number;
        let terminated = line.terminated;
        if line.oversized {
            if !terminated {
                break;
            }
            continue;
        }
        let Ok(text) = line.text() else {
            if !terminated {
                break;
            }
            anyhow::bail!("{} is not valid UTF-8 at line {seq}", path.display());
        };
        if text.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(text) {
            Ok(value) => rows.push((seq, value)),
            Err(_) if !terminated => break,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(rows)
}

fn read_fork_start_seq(session_dir: &Path) -> Option<usize> {
    let raw = std::fs::read_to_string(session_dir.join("session.json")).ok()?;
    let meta: crate::session::metadata::SessionMetadata = serde_json::from_str(&raw).ok()?;
    meta.subagent.and_then(|sub| sub.fork_start_seq)
}

fn truncate_chars_with_ellipsis(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    if max_chars == 1 {
        return "…".to_string();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::metadata::ToolFailureKind;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "mink-session-turns-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn turn_record(
        id: &str,
        user: &str,
        assistant: &str,
        start_seq: usize,
        end_seq: usize,
    ) -> TurnRecord {
        TurnRecord {
            version: 1,
            billing_turn_id: id.into(),
            started_at: String::new(),
            completed_at: String::new(),
            elapsed_ms: 0,
            internal: false,
            status: TurnStatus::Ok,
            user: user.into(),
            assistant: assistant.into(),
            intermediate_outputs: Vec::new(),
            touched_files: Vec::new(),
            artifacts: Vec::new(),
            subagents: Vec::new(),
            tool_call_count: 0,
            tool_error_count: 0,
            start_seq,
            end_seq,
        }
    }

    #[test]
    fn extract_handles_tools_noise_filtering_attachments_and_dedup() {
        let rows = vec![
            // Mid-turn pre-user TodoSync injection must be ignored when finding user prompt.
            json!({
                "role": "user",
                "content": "<current-todos>...</current-todos>",
                "_mink": {"todo_state_kind": "sync"}
            }),
            json!({
                "role": "user",
                "content": [
                    {"type": "text", "text": "Fix the parser and summarize"},
                    {"type": "image_url", "name": "screenshot.png", "image_url": {"url": "data:image/png;base64,AAA"}}
                ],
                "_mink": {"attachment_ids": ["att_1"]}
            }),
            // Short English and Chinese transitional text -> filtered out.
            json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "secret chain of thought"},
                    {"type": "text", "text": "我先查一下文件"},
                    {"type": "tool_use", "id": "c_read", "name": "Read", "input": {"path": "src/lib.rs"}}
                ]
            }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "c_read",
                    "content": "ok",
                    "_mink": {"tool_name": "Read", "status": {"state": "succeeded"}, "artifacts": []}
                }]
            }),
            // Substantive Chinese intermediate output (weighted width >= 80) + Write + Edit (Hashline MV + Replace) + Bash artifact + SubAgent.
            json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "已完成前置源码与依赖分析，确认了三个关键问题所在，接下来将同步更新核心模块以及对应的单元测试。"},
                    {"type": "tool_use", "id": "c_bash", "name": "Bash", "input": {"command": "cargo test"}},
                    {"type": "tool_use", "id": "c_write", "name": "Write", "input": {"path": "src/new.rs", "content": "fn a() {}"}},
                    {"type": "tool_use", "id": "c_edit_hl", "name": "Edit", "input": {"input": "[src/lib.rs#ABCD]\nMV src/moved.rs\n[src/other.rs#1234]\nPUT >$:\n+x"}},
                    {"type": "tool_use", "id": "c_edit_rep", "name": "Edit", "input": {"path": "src/new.rs", "old_text": "a", "new_text": "b"}},
                    {"type": "tool_use", "id": "c_edit_fail", "name": "Edit", "input": {"path": "src/untouched.rs", "old_text": "a", "new_text": "b"}},
                    {"type": "tool_use", "id": "c_sub", "name": "SubAgent", "input": {"prompt": "check"}}
                ]
            }),
            json!({
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "c_bash",
                        "content": "artifact://art_1",
                        "_mink": {
                            "tool_name": "Bash",
                            "status": {"state": "succeeded"},
                            "artifacts": [{"id": "art_1", "tool": "Bash", "bytes": 4096, "description": "test log"}]
                        }
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "c_write",
                        "content": "ok",
                        "_mink": {"tool_name": "Write", "status": {"state": "succeeded"}, "artifacts": []}
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "c_edit_hl",
                        "content": "ok",
                        "_mink": {"tool_name": "Edit", "status": {"state": "succeeded"}, "artifacts": []}
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "c_edit_rep",
                        "content": "ok",
                        "_mink": {"tool_name": "Edit", "status": {"state": "succeeded"}, "artifacts": []}
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "c_edit_fail",
                        "content": "err",
                        "_mink": {"tool_name": "Edit", "status": {"state": "failed", "reason": ToolFailureKind::AmbiguousMatch}, "artifacts": []}
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "c_sub",
                        "content": "done",
                        "_mink": {
                            "tool_name": "SubAgent",
                            "status": {"state": "succeeded"},
                            "artifacts": [],
                            "sub_agent": {"session_id": "sub_123", "label": "check", "status": "ok"}
                        }
                    }
                ]
            }),
            // Guidance injected mid-turn must NOT hijack turn user or split turns.
            json!({
                "role": "user",
                "content": "also check edge cases",
                "_mink": {"guidance": true, "input_id": "g1"}
            }),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "final thinking"},
                    {"type": "text", "text": "All fixed and verified."}
                ]
            }),
        ];

        let record = extract_turn_record(
            &rows,
            TurnProjectionSpec {
                billing_turn_id: "turn-1".into(),
                started_at: "2026-12-03T10:00:00Z".into(),
                completed_at: "2026-12-03T10:00:05Z".into(),
                elapsed_ms: 5000,
                internal: false,
                status: TurnStatus::Ok,
                fallback_user: String::new(),
                fallback_assistant: String::new(),
                tool_call_count: None,
                tool_error_count: None,
                start_seq: 0,
                end_seq: rows.len(),
            },
        );

        assert_eq!(
            record.user,
            "Fix the parser and summarize\n[image: screenshot.png]\n[attachment: att_1]"
        );
        assert!(!record.user.contains("base64"));
        assert_eq!(record.assistant, "All fixed and verified.");
        assert_eq!(
            record.intermediate_outputs,
            vec![
                "已完成前置源码与依赖分析，确认了三个关键问题所在，接下来将同步更新核心模块以及对应的单元测试。"
            ]
        );
        assert_eq!(
            record.touched_files,
            vec!["src/new.rs", "src/lib.rs", "src/moved.rs", "src/other.rs"]
        );
        assert_eq!(record.artifacts, vec!["art_1"]);
        assert_eq!(
            record.subagents,
            vec![TurnSubAgentRef {
                session_id: "sub_123".into(),
                label: Some("check".into()),
                status: "ok".into(),
            }]
        );
        assert_eq!(record.tool_call_count, 7);
        assert_eq!(record.tool_error_count, 1);
    }

    #[test]
    fn final_assistant_is_not_duplicated_in_intermediate_outputs_and_falls_back_when_empty() {
        // Case 1: final assistant has only tool_use (empty text), so previous
        // assistant text becomes `assistant` and is excluded from `intermediate_outputs`.
        let rows = vec![
            json!({"role": "user", "content": "do it"}),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Here is the complete summary across lines.\nLine 2"},
                    {"type": "tool_use", "id": "t1", "name": "Read", "input": {"path": "a.rs"}}
                ]
            }),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]}),
            json!({
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "t2", "name": "Read", "input": {"path": "b.rs"}}]
            }),
        ];
        let rec = extract_turn_record(
            &rows,
            TurnProjectionSpec {
                billing_turn_id: "t".into(),
                started_at: String::new(),
                completed_at: String::new(),
                elapsed_ms: 0,
                internal: false,
                status: TurnStatus::Interrupted,
                fallback_user: String::new(),
                fallback_assistant: "fallback".into(),
                tool_call_count: None,
                tool_error_count: None,
                start_seq: 0,
                end_seq: 4,
            },
        );
        assert_eq!(
            rec.assistant,
            "Here is the complete summary across lines.\nLine 2"
        );
        assert!(rec.intermediate_outputs.is_empty());

        // Case 2: empty assistant in conversation (/web-search style) uses fallback_assistant.
        let web_rows = vec![
            json!({"role": "user", "content": "/web-search mink"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": ""}, {"type": "tool_use", "id": "w1", "name": "WebSearch", "input": {"query": "mink"}}]}),
        ];
        let web_rec = extract_turn_record(
            &web_rows,
            TurnProjectionSpec {
                billing_turn_id: "t2".into(),
                started_at: String::new(),
                completed_at: String::new(),
                elapsed_ms: 0,
                internal: false,
                status: TurnStatus::Ok,
                fallback_user: "/web-search mink".into(),
                fallback_assistant: "Search results...".into(),
                tool_call_count: Some(1),
                tool_error_count: Some(0),
                start_seq: 0,
                end_seq: 2,
            },
        );
        assert_eq!(web_rec.assistant, "Search results...");
    }

    #[test]
    fn read_turns_backfills_readonly_and_matches_live_turns_across_internal_rows() {
        let dir = temp_dir("backfill");
        let conv = dir.join("conversation.jsonl");
        let rows = [
            json!({"role": "user", "content": "turn one"}),
            json!({"role": "user", "content": "reminder", "internal": true}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "done one"}]}),
            json!({"role": "user", "content": "goal verify", "_mink": {"internal": true, "source": "goal"}}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "verified"}]}),
            json!({"role": "user", "content": "turn two"}),
            json!({"role": "user", "content": "guidance", "_mink": {"guidance": true, "input_id": "g1"}}),
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "w1", "name": "Write", "input": {"path": "x.txt", "content": "hi"}}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "w1", "content": "ok", "_mink": {"tool_name": "Write", "status": {"state": "succeeded"}, "artifacts": []}}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "done two"}]}),
        ];
        let payload = rows
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&conv, payload).unwrap();

        let turns = read_turns(&dir).unwrap();
        assert!(!dir.join("turns.jsonl").exists());
        assert_eq!(turns.len(), 3);

        assert!(!turns[0].internal);
        assert_eq!(turns[0].user, "turn one");
        assert_eq!(turns[0].assistant, "done one");
        assert_eq!((turns[0].start_seq, turns[0].end_seq), (0, 3));

        assert!(turns[1].internal);
        assert_eq!(turns[1].user, "goal verify");
        assert_eq!(turns[1].assistant, "verified");
        assert_eq!((turns[1].start_seq, turns[1].end_seq), (3, 5));

        assert!(!turns[2].internal);
        assert_eq!(turns[2].user, "turn two");
        assert_eq!(turns[2].assistant, "done two");
        assert_eq!(turns[2].touched_files, vec!["x.txt"]);
        assert_eq!((turns[2].start_seq, turns[2].end_seq), (5, 10));

        // Resilient turns.jsonl reader ignores trailing partial line.
        let journal = TurnsJournal::new(dir.join("turns.jsonl"));
        for turn in &turns {
            journal.append(turn).unwrap();
        }
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.join("turns.jsonl"))
            .unwrap();
        f.write_all(b"{\"version\":1,\"partial\":").unwrap();
        assert_eq!(read_turns(&dir).unwrap(), turns);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn append_turn_projection_skips_disk_when_start_equals_end_seq() {
        let ctx = crate::regression::test_context_for_agent("turns-empty-seq")
            .await
            .unwrap();
        let turns_path = ctx.stores.turns.path().to_path_buf();
        let _ = std::fs::remove_file(&turns_path);

        append_turn_projection(
            &ctx,
            TurnProjectionSpec {
                billing_turn_id: "turn-empty".into(),
                started_at: String::new(),
                completed_at: String::new(),
                elapsed_ms: 0,
                internal: false,
                status: TurnStatus::Failed,
                fallback_user: "ignored".into(),
                fallback_assistant: String::new(),
                tool_call_count: Some(0),
                tool_error_count: Some(0),
                start_seq: 3,
                end_seq: 3,
            },
        )
        .await;

        assert!(!turns_path.exists());
    }

    #[test]
    fn read_turns_backfill_drops_empty_internal_tail_without_widening_previous_turn() {
        let dir = temp_dir("internal-tail-filter");
        let conv = dir.join("conversation.jsonl");
        let rows = [
            json!({"role": "user", "content": "implement feature"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "implemented"}]}),
            // Trailing `append_internal_tail`-style marker with no assistant reply.
            json!({
                "role": "user",
                "content": "<session-summary>ended</session-summary>",
                "_mink": {"internal": true, "state_kind": "ended"}
            }),
        ];
        let payload = rows
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&conv, payload).unwrap();

        let turns = read_turns(&dir).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].user, "implement feature");
        assert_eq!(turns[0].assistant, "implemented");
        assert_eq!((turns[0].start_seq, turns[0].end_seq), (0, 2));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_turns_for_agent_filters_internal_and_truncates_utf8_safely() {
        let mk = |user: &str, assistant: &str, internal: bool, files: Vec<&str>| TurnRecord {
            version: 1,
            billing_turn_id: "b".into(),
            started_at: String::new(),
            completed_at: String::new(),
            elapsed_ms: 0,
            internal,
            status: TurnStatus::Ok,
            user: user.into(),
            assistant: assistant.into(),
            intermediate_outputs: Vec::new(),
            touched_files: files.into_iter().map(str::to_string).collect(),
            artifacts: Vec::new(),
            subagents: Vec::new(),
            tool_call_count: 0,
            tool_error_count: 0,
            start_seq: 0,
            end_seq: 2,
        };

        let turns = vec![
            mk("第一轮问题", "第一轮回答", false, vec!["a.rs"]),
            mk("内部检查", "内部输出", true, vec![]),
            mk("第二轮问题", "第二轮完整中文回答内容", false, vec![]),
        ];

        let full = format_turns_for_agent(&turns, 10_000);
        assert!(!full.contains("内部检查"));
        assert!(full.contains("Turn 1 | User: 第一轮问题"));
        assert!(full.contains("Files: a.rs"));
        assert!(full.contains("Turn 2 | User: 第二轮问题"));

        // Small budget drops Turn 1 and keeps Turn 2.
        let dropped = format_turns_for_agent(&turns, 95);
        assert!(!dropped.contains("第一轮问题"));
        assert!(dropped.contains("第二轮问题"));
        assert!(dropped.chars().count() <= 95);

        // Single newest turn exceeding max_chars is truncated on char boundary with ellipsis.
        let tiny = format_turns_for_agent(&turns, 24);
        assert_eq!(tiny.chars().count(), 24);
        assert!(tiny.ends_with('…'));
        assert!(tiny.starts_with("<history_turns>"));
    }

    #[test]
    fn read_turns_backfills_legacy_prefix_when_turns_jsonl_starts_mid_session() {
        let dir = temp_dir("legacy-prefix-backfill");
        let conv = dir.join("conversation.jsonl");
        let rows = [
            json!({"role": "user", "content": "turn 1 prompt"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "turn 1 reply"}]}),
            json!({"role": "user", "content": "turn 2 prompt"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "turn 2 reply"}]}),
            json!({"role": "user", "content": "turn 3 prompt"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "turn 3 reply"}]}),
        ];
        let payload = rows
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&conv, payload).unwrap();

        let turn3 = TurnRecord {
            version: 1,
            billing_turn_id: "b-3".into(),
            started_at: String::new(),
            completed_at: String::new(),
            elapsed_ms: 42,
            internal: false,
            status: TurnStatus::Ok,
            user: "turn 3 prompt".into(),
            assistant: "turn 3 reply".into(),
            intermediate_outputs: Vec::new(),
            touched_files: Vec::new(),
            artifacts: Vec::new(),
            subagents: Vec::new(),
            tool_call_count: 0,
            tool_error_count: 0,
            start_seq: 4,
            end_seq: 6,
        };
        let turns_path = dir.join("turns.jsonl");
        std::fs::write(
            &turns_path,
            format!("{}\n", serde_json::to_string(&turn3).unwrap()),
        )
        .unwrap();

        let turns = read_turns(&dir).unwrap();
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].user, "turn 1 prompt");
        assert_eq!((turns[0].start_seq, turns[0].end_seq), (0, 2));
        assert_eq!(turns[1].user, "turn 2 prompt");
        assert_eq!((turns[1].start_seq, turns[1].end_seq), (2, 4));
        assert_eq!(turns[2].user, "turn 3 prompt");
        assert_eq!(turns[2].billing_turn_id, "b-3");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_turns_backfills_middle_gaps_and_trailing_turns() {
        let dir = temp_dir("middle-trailing-backfill");
        let conv = dir.join("conversation.jsonl");
        let rows = [
            json!({"role": "user", "content": "turn 1 prompt"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "turn 1 reply"}]}),
            json!({"role": "user", "content": "turn 2 gap"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "turn 2 reply"}]}),
            json!({"role": "user", "content": "turn 3 persisted"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "turn 3 reply"}]}),
            json!({"role": "user", "content": "turn 4 trailing"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "turn 4 reply"}]}),
        ];
        let payload = rows
            .iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&conv, payload).unwrap();

        let mk_turn =
            |id: &str, user: &str, assistant: &str, start_seq: usize, end_seq: usize| TurnRecord {
                version: 1,
                billing_turn_id: id.into(),
                started_at: String::new(),
                completed_at: String::new(),
                elapsed_ms: 10,
                internal: false,
                status: TurnStatus::Ok,
                user: user.into(),
                assistant: assistant.into(),
                intermediate_outputs: Vec::new(),
                touched_files: Vec::new(),
                artifacts: Vec::new(),
                subagents: Vec::new(),
                tool_call_count: 0,
                tool_error_count: 0,
                start_seq,
                end_seq,
            };
        let turn1 = mk_turn("b-1", "turn 1 prompt", "turn 1 reply", 0, 2);
        let turn3 = mk_turn("b-3", "turn 3 persisted", "turn 3 reply", 4, 6);
        let turns_path = dir.join("turns.jsonl");
        std::fs::write(
            &turns_path,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&turn1).unwrap(),
                serde_json::to_string(&turn3).unwrap()
            ),
        )
        .unwrap();

        let turns = read_turns(&dir).unwrap();
        assert_eq!(turns.len(), 4);
        assert_eq!(turns[0].billing_turn_id, "b-1");
        assert_eq!(turns[1].user, "turn 2 gap");
        assert_eq!((turns[1].start_seq, turns[1].end_seq), (2, 4));
        assert_eq!(turns[2].billing_turn_id, "b-3");
        assert_eq!(turns[3].user, "turn 4 trailing");
        assert_eq!((turns[3].start_seq, turns[3].end_seq), (6, 8));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_turns_skips_rows_covered_by_persisted_turns_and_backfills_the_tail() {
        let dir = temp_dir("covered-rows-not-parsed");
        // Lines 1-2 are malformed but already covered by the persisted turn;
        // lines 3-4 form the tail that must still be backfilled.
        std::fs::write(
            dir.join("conversation.jsonl"),
            concat!(
                "not json\n",
                "still not json\n",
                "{\"role\":\"user\",\"content\":\"trailing user\"}\n",
                "{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"trailing assistant\"}]}\n",
            ),
        )
        .unwrap();
        let persisted = turn_record("b-1", "persisted", "reply", 0, 2);
        std::fs::write(
            dir.join("turns.jsonl"),
            format!("{}\n", serde_json::to_string(&persisted).unwrap()),
        )
        .unwrap();

        let turns = read_turns(&dir).unwrap();
        assert_eq!(turns.len(), 2, "{turns:?}");
        assert_eq!(turns[0].billing_turn_id, "b-1");
        assert_eq!(turns[1].user, "trailing user");
        assert_eq!(turns[1].assistant, "trailing assistant");
        assert_eq!((turns[1].start_seq, turns[1].end_seq), (2, 4));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_turns_returns_persisted_records_when_gap_scan_fails() {
        let dir = temp_dir("gap-scan-failure");
        std::fs::write(dir.join("conversation.jsonl"), "not json\nmore noise\n").unwrap();
        let persisted = turn_record("b-1", "persisted", "reply", 1, 2);
        std::fs::write(
            dir.join("turns.jsonl"),
            format!("{}\n", serde_json::to_string(&persisted).unwrap()),
        )
        .unwrap();

        let turns = read_turns(&dir).unwrap();
        assert_eq!(turns, vec![persisted]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_turns_keeps_physical_sequence_after_skipping_an_oversized_row() {
        let dir = temp_dir("oversized-conversation-row");
        let mut conversation = Vec::new();
        conversation.extend_from_slice(b"{\"role\":\"user\",\"content\":\"turn 1\"}\n");
        conversation.extend(std::iter::repeat_n(b'x', 16 * 1024 * 1024 + 1));
        conversation.push(b'\n');
        conversation.extend_from_slice(
            b"{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"reply\"}]}\n",
        );
        std::fs::write(dir.join("conversation.jsonl"), conversation).unwrap();

        let turns = read_turns(&dir).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].user, "turn 1");
        assert_eq!(turns[0].assistant, "reply");
        // The skipped row still occupies physical line 2.
        assert_eq!((turns[0].start_seq, turns[0].end_seq), (0, 3));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_turns_streams_projection_past_the_old_whole_file_limit() {
        let dir = temp_dir("past-old-file-limit");
        let persisted = turn_record("b-1", "persisted", "reply", 0, 1);
        let turns_path = dir.join("turns.jsonl");
        {
            use std::io::{Seek, SeekFrom, Write as _};
            let mut file = std::fs::File::create(&turns_path).unwrap();
            file.set_len(64 * 1024 * 1024 + 1).unwrap();
            file.seek(SeekFrom::End(0)).unwrap();
            file.write_all(b"\n").unwrap();
            writeln!(file, "{}", serde_json::to_string(&persisted).unwrap()).unwrap();
        }

        let turns = read_turns(&dir).unwrap();
        assert_eq!(turns, vec![persisted]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
