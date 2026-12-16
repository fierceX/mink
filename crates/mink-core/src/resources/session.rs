use crate::context::ToolContext;
use crate::resources::router::{Resource, ResourceHandler, ResourceRequest};
use anyhow::{Result, anyhow, bail};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct SessionResourceHandler {
    session_dir_override: Option<PathBuf>,
}

impl SessionResourceHandler {
    pub(crate) fn for_session_dir(dir: PathBuf) -> Self {
        Self {
            session_dir_override: Some(dir),
        }
    }
}

impl ResourceHandler for SessionResourceHandler {
    fn scheme(&self) -> &'static str {
        "session"
    }

    fn resolve(&self, req: &ResourceRequest, ctx: &ToolContext) -> Result<Resource> {
        let content =
            read_session_resource_in(&req.resource_url, ctx, self.session_dir_override.as_deref())?;
        Ok(Resource {
            canonical_url: req.resource_url.clone(),
            content,
        })
    }
}

const MAX_MESSAGE_RANGE_SPAN: usize = 50;

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn read_session_resource(url: &str, ctx: &ToolContext) -> Result<String> {
    read_session_resource_in(url, ctx, None)
}

fn read_session_resource_in(
    url: &str,
    ctx: &ToolContext,
    session_dir_override: Option<&Path>,
) -> Result<String> {
    let dir = session_dir(ctx, session_dir_override)?;
    let rest = url
        .strip_prefix("session://")
        .ok_or_else(|| anyhow!("Error: invalid session resource: {url}"))?
        .trim_end_matches('/');
    match rest {
        "current" => format_session_current(ctx, &dir),
        "current/turns" => format_session_turns(&dir),
        "current/stats" => format_session_stats(&dir),
        "current/messages" => format_session_messages(&dir, 40),
        "current/messages/all" => format_session_messages(&dir, usize::MAX),
        "current/history" => format_session_history(&dir),
        "current/artifacts" => format_session_artifacts(&dir),
        // 透明委托：与 TodoRead / Plan 工具同源读取（只读快照，无引导提示）
        "current/todo" => format_session_todo(ctx, session_dir_override),
        "current/plan" => format_session_plan(&dir),
        _ => {
            if let Some(raw_turn_spec) = rest.strip_prefix("current/turn/") {
                return format_session_turn_span(&dir, raw_turn_spec, url);
            }
            if let Some(raw_idx) = rest.strip_prefix("current/message/") {
                let idx = raw_idx
                    .parse::<usize>()
                    .map_err(|_| anyhow!("Error: invalid message index in {url}"))?;
                return format_session_message_range(&dir, idx, idx.saturating_add(1), true, url);
            }
            if let Some(raw_range) = rest.strip_prefix("current/messages/") {
                let (start_raw, end_raw) = raw_range
                    .split_once("..")
                    .ok_or_else(|| anyhow!("Error: invalid message range in {url}"))?;
                let start = start_raw
                    .parse::<usize>()
                    .map_err(|_| anyhow!("Error: invalid message range in {url}"))?;
                let end = end_raw
                    .parse::<usize>()
                    .map_err(|_| anyhow!("Error: invalid message range in {url}"))?;
                if start >= end {
                    bail!("Error: invalid message range in {url}");
                }
                let span = end.saturating_sub(start);
                if span > MAX_MESSAGE_RANGE_SPAN {
                    bail!(
                        "Error: message range span {span} exceeds maximum of {MAX_MESSAGE_RANGE_SPAN} messages in {url}; request a narrower range or use Grep"
                    );
                }
                return format_session_message_range(&dir, start, end, false, url);
            }
            bail!("Error: unsupported session resource: {url}");
        }
    }
}

fn session_dir(ctx: &ToolContext, session_dir_override: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = session_dir_override {
        return Ok(dir.to_path_buf());
    }
    ctx.store
        .path()
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow!("Error: session path has no parent"))
}

fn format_session_current(ctx: &ToolContext, dir: &Path) -> Result<String> {
    let session_id = dir
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "<unknown>".to_string());
    let metadata = read_optional_file(&dir.join("session.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok());
    let alias = metadata
        .as_ref()
        .and_then(|value| value.get("alias"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = metadata
        .as_ref()
        .and_then(|value| value.get("title"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let stats = read_optional_file(&dir.join("stats.json"))?;
    let stats_summary = serde_json::from_str::<crate::session::stats::Stats>(&stats)
        .map(format_stats_summary)
        .unwrap_or_else(|_| "stats: unavailable".to_string());
    let conversation_count = count_nonempty_lines(&dir.join("conversation.jsonl"));
    let artifact_count = count_nonempty_lines(&dir.join("artifacts/index.jsonl"));
    let turn_count = crate::session::turns::read_turns(dir)
        .map(|turns| {
            turns
                .iter()
                .filter(|turn| !turn.internal)
                .count()
                .to_string()
        })
        .unwrap_or_else(|_| "unavailable".to_string());

    Ok(format!(
        "# session://current\n\
session_id: {session_id}\n\
alias: {alias}\n\
title: {title}\n\
cwd: {}\n\
home: {}\n\
session_dir: {}\n\
conversation_messages: {conversation_count}\n\
artifacts: {artifact_count}\n\
turns: {turn_count}\n\
{stats_summary}\n\n\
Resources:\n\
- session://current/turns\n\
- session://current/turn/<id>\n\
- session://current/stats\n\
- session://current/messages\n\
- session://current/messages/all\n\
- session://current/message/<idx>\n\
- session://current/messages/<start>..<end>\n\
- session://current/history\n\
- session://current/artifacts\n\
- session://current/todo\n\
- session://current/plan\n",
        ctx.cwd.display(),
        ctx.home.display(),
        dir.display()
    ))
}

fn format_session_turns(dir: &Path) -> Result<String> {
    let turns = crate::session::turns::read_turns(dir)?;
    // Turn labels must come from the same addressing index that
    // `session://current/turn/<id>` and the curator catalog use, otherwise the
    // two resources disagree on what `T<n>` means. `TurnRecord::start_seq` is a
    // physical line number, not a logical message index: it counts blank lines
    // and may sit on a pre-user row (a `<todo-sync>` appended right after the
    // record captured `committed_len`). The label therefore comes from the first
    // turn-opening row inside the record's own range, and only falls back to the
    // positional ordinal when that range holds no addressable opening row.
    let raw = read_optional_file(&dir.join("conversation.jsonl"))?;
    let rows = parse_conversation_rows_with_physical(&raw)?;
    let index = crate::session::projection::ConversationIndex::build_refs(
        rows.iter().map(|(_, _, value)| value),
        0,
    );
    Ok(render_turns_projection(
        &turns,
        Some(&TurnLabels {
            rows: &rows,
            index: &index,
        }),
    ))
}

/// Resolves the `T<n>` label of a `TurnRecord` against the physical
/// `conversation.jsonl` rows it was derived from.
struct TurnLabels<'a> {
    /// `(physical_seq, logical_index, row)` for every parsed conversation row.
    rows: &'a [(usize, usize, Value)],
    index: &'a crate::session::projection::ConversationIndex,
}

impl TurnLabels<'_> {
    /// Turn number of the record's own opening user row.
    ///
    /// The record covers physical rows `(start_seq, end_seq]`; the first row in
    /// that range that opens an addressed turn owns the label. Scanning keeps
    /// pre-user rows (todo sync, plan transitions) and blank lines from shifting
    /// it, which is what makes `session://current/turns` line up with
    /// `session://current/turn/T<n>`.
    fn label_for(&self, turn: &crate::session::turns::TurnRecord) -> Option<usize> {
        // Rows are parsed in physical order, so the window start is a binary
        // search rather than a full scan per turn.
        let begin = self
            .rows
            .partition_point(|(physical_seq, _, _)| *physical_seq <= turn.start_seq);
        self.rows[begin..]
            .iter()
            .take_while(|(physical_seq, _, _)| *physical_seq <= turn.end_seq)
            .find(|(_, _, row)| crate::session::projection::opens_addressed_turn(row))
            .and_then(|(_, logical_index, _)| self.index.id_at(*logical_index))
            .map(|id| id.turn)
    }
}

/// Minimal per-turn projection: user request, final assistant reply, substantive
/// interim notes, touched files and sub-agents. Tool stdout, retry chatter and
/// internal engine turns are omitted; raw detail stays in
/// `session://current/history`.
fn render_turns_projection(
    turns: &[crate::session::turns::TurnRecord],
    labels: Option<&TurnLabels<'_>>,
) -> String {
    let mut out = String::from("# session://current/turns\n");
    let mut rendered = 0usize;
    for turn in turns.iter().filter(|turn| !turn.internal) {
        rendered += 1;
        out.push('\n');
        let label = labels
            .and_then(|labels| labels.label_for(turn))
            .unwrap_or(rendered);
        out.push_str(&format!(
            "## Turn {} (T{}) [{}]\n",
            label,
            label,
            turn.status.as_str()
        ));
        push_turn_field(&mut out, "User", &turn.user);
        push_turn_field(&mut out, "Assistant", &turn.assistant);
        if !turn.intermediate_outputs.is_empty() {
            out.push_str("Intermediate:\n");
            for note in &turn.intermediate_outputs {
                out.push_str("- ");
                out.push_str(note.trim());
                out.push('\n');
            }
        }
        if !turn.touched_files.is_empty() {
            out.push_str("Files: ");
            out.push_str(&turn.touched_files.join(", "));
            out.push('\n');
        }
        if !turn.subagents.is_empty() {
            let refs = turn
                .subagents
                .iter()
                .map(format_subagent_ref)
                .collect::<Vec<_>>();
            out.push_str("SubAgents: ");
            out.push_str(&refs.join(", "));
            out.push('\n');
        }
    }
    if rendered == 0 {
        out.push_str("\n(no turns yet)\n");
    }
    out
}

fn push_turn_field(out: &mut String, label: &str, text: &str) {
    let trimmed = text.trim();
    out.push_str(label);
    out.push_str(": ");
    if trimmed.is_empty() {
        out.push_str("(none)");
    } else {
        out.push_str(trimmed);
    }
    out.push('\n');
}

fn format_subagent_ref(sub: &crate::session::turns::TurnSubAgentRef) -> String {
    match sub.label.as_deref().map(str::trim) {
        Some(label) if !label.is_empty() => {
            format!("{} ({}, {})", sub.session_id, label, sub.status)
        }
        _ => format!("{} ({})", sub.session_id, sub.status),
    }
}

fn format_session_stats(dir: &Path) -> Result<String> {
    // stats.json 由编排器在每轮结束后 flush：轮内读取反映上一轮的
    // 快照（todo/plan 走内存 store、messages 走逐条 flush 的
    // conversation.jsonl，三者时点语义不同属已知设计）。
    let raw = read_optional_file(&dir.join("stats.json"))?;
    if raw.trim().is_empty() {
        return Ok("{}".to_string());
    }
    let value: Value = serde_json::from_str(&raw)?;
    Ok(serde_json::to_string_pretty(&value)?)
}

fn format_session_messages(dir: &Path, keep_last: usize) -> Result<String> {
    let raw = read_optional_file(&dir.join("conversation.jsonl"))?;
    let parsed = parse_conversation_rows(&raw)?;
    let index =
        crate::session::projection::ConversationIndex::build_refs(parsed.iter().map(|(_, v)| v), 0);
    let mut rows = Vec::with_capacity(parsed.len());
    for (idx, value) in &parsed {
        let prefix = index
            .id_at(*idx)
            .map(|id| format!("{id} "))
            .unwrap_or_default();
        rows.push(format!("{prefix}#{idx} {}", summarize_message(value)));
    }

    let omitted = rows.len().saturating_sub(keep_last);
    let visible = if keep_last == usize::MAX || keep_last >= rows.len() {
        rows.as_slice()
    } else {
        &rows[omitted..]
    };

    let mut out = String::from("# session://current/messages\n");
    if omitted > 0 {
        out.push_str(&format!("... omitted {omitted} older messages\n"));
    }
    for row in visible {
        out.push_str(row);
        out.push('\n');
    }
    Ok(out)
}

fn format_session_turn_span(dir: &Path, spec: &str, url: &str) -> Result<String> {
    let raw = read_optional_file(&dir.join("conversation.jsonl"))?;
    let rows = parse_conversation_rows(&raw)?;
    let index =
        crate::session::projection::ConversationIndex::build_refs(rows.iter().map(|(_, v)| v), 0);
    let range = index
        .resolve_span_ref(spec)
        .map_err(|err| anyhow!("Error: {err} in {url}"))?;
    let span = range.len();
    if span > MAX_MESSAGE_RANGE_SPAN {
        // Grep resolves the resource before matching, so it needs the same
        // step-safe URLs as Read. Bound suggestions even for very long turns.
        let mut suggestions = Vec::new();
        let mut start = range.start;
        while start < range.end && suggestions.len() < 3 {
            let mut end = start;
            let limit = range.end.min(start.saturating_add(MAX_MESSAGE_RANGE_SPAN));
            while end < limit {
                let Some(step) = index.id_at(end).and_then(|id| index.step_range(id)) else {
                    break;
                };
                if step.start != end || step.end > limit {
                    break;
                }
                end = step.end;
            }
            if end == start {
                break;
            }
            let (Some(first), Some(last)) = (index.id_at(start), index.id_at(end - 1)) else {
                break;
            };
            suggestions.push(format!("session://current/turn/{first}..{last}"));
            start = end;
        }
        let bounds = match (index.id_at(range.start), index.id_at(range.end - 1)) {
            (Some(a), Some(b)) => format!(" Steps: {a}..{b}."),
            _ => String::new(),
        };
        let hint = if suggestions.is_empty() {
            String::new()
        } else {
            format!(
                " Read or Grep smaller spans such as {}.",
                suggestions.join(", ")
            )
        };
        bail!(
            "Error: turn span '{spec}' resolves to {span} messages, exceeding maximum of {MAX_MESSAGE_RANGE_SPAN} in {url}.{bounds}{hint} For an overview, Grep session://current/history."
        );
    }
    render_message_slice(&rows, &index, range.start, range.end, url)
}

fn format_session_message_range(
    dir: &Path,
    start: usize,
    end: usize,
    single: bool,
    url: &str,
) -> Result<String> {
    if !single && end.saturating_sub(start) > MAX_MESSAGE_RANGE_SPAN {
        bail!(
            "Error: message range span {} exceeds maximum of {MAX_MESSAGE_RANGE_SPAN} messages in {url}; request a narrower range or use Grep",
            end.saturating_sub(start)
        );
    }
    let raw = read_optional_file(&dir.join("conversation.jsonl"))?;
    let rows = parse_conversation_rows(&raw)?;
    if start >= rows.len() {
        bail!(
            "Error: message index {start} out of range (total messages: {})",
            rows.len()
        );
    }
    let actual_end = if single {
        start + 1
    } else {
        end.min(rows.len())
    };
    let index =
        crate::session::projection::ConversationIndex::build_refs(rows.iter().map(|(_, v)| v), 0);
    render_message_slice(&rows, &index, start, actual_end, url)
}

fn render_message_slice(
    rows: &[(usize, Value)],
    index: &crate::session::projection::ConversationIndex,
    start: usize,
    end: usize,
    url: &str,
) -> Result<String> {
    let mut out = format!("# {url}\n");
    for (msg_idx, value) in &rows[start..end.min(rows.len())] {
        out.push('\n');
        let role = value
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        let is_internal = value.get("internal").and_then(Value::as_bool) == Some(true)
            || value
                .get("_mink")
                .and_then(|meta| meta.get("internal"))
                .and_then(Value::as_bool)
                == Some(true);
        let id_suffix = index
            .id_at(*msg_idx)
            .map(|id| format!(" [{id}]"))
            .unwrap_or_default();
        if is_internal {
            out.push_str(&format!(
                "## message #{msg_idx} ({role}, internal){id_suffix}\n"
            ));
        } else {
            out.push_str(&format!("## message #{msg_idx} ({role}){id_suffix}\n"));
        }
        render_raw_message_content(value.get("content").unwrap_or(&Value::Null), &mut out);
        out.push('\n');
    }
    Ok(out)
}

fn render_raw_message_content(content: &Value, out: &mut String) {
    match content {
        Value::String(text) => {
            out.push_str(text);
            if !text.ends_with('\n') {
                out.push('\n');
            }
        }
        Value::Array(blocks) => {
            for (idx, block) in blocks.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                        out.push_str(text);
                        if !text.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    Some("thinking") => {
                        let thinking = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                        if !thinking.is_empty() {
                            out.push_str("[thinking]\n");
                            out.push_str(thinking);
                            if !thinking.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                    }
                    Some("tool_use") => {
                        let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let input = block
                            .get("input")
                            .map(Value::to_string)
                            .unwrap_or_else(|| "{}".to_string());
                        out.push_str(&format!("[tool_use id={id} name={name}]\n{input}\n"));
                    }
                    Some("tool_result") => {
                        let id = block
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let status = block
                            .get("_mink")
                            .and_then(|meta| meta.get("status"))
                            .and_then(|st| st.get("state"))
                            .and_then(Value::as_str);
                        let body = block.get("content").and_then(Value::as_str).unwrap_or("");
                        match status {
                            Some(status) => {
                                out.push_str(&format!(
                                    "[tool_result tool_use_id={id} status={status}]\n"
                                ));
                            }
                            None => {
                                out.push_str(&format!("[tool_result tool_use_id={id}]\n"));
                            }
                        }
                        out.push_str(body);
                        if !body.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    Some("tool_attachment") => {
                        let url = block
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or("image://?");
                        let format = block
                            .get("format")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        let width = block.get("width").and_then(Value::as_u64).unwrap_or(0);
                        let height = block.get("height").and_then(Value::as_u64).unwrap_or(0);
                        let bytes = block.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                        out.push_str(&format!(
                            "[tool_attachment url={url} format={format} {width}x{height} {bytes}B]\n"
                        ));
                    }
                    _ => {
                        out.push_str(&block.to_string());
                        out.push('\n');
                    }
                }
            }
        }
        Value::Null => out.push_str("<null>\n"),
        other => {
            out.push_str(&other.to_string());
            out.push('\n');
        }
    }
}

fn format_session_history(dir: &Path) -> Result<String> {
    let raw = read_optional_file(&dir.join("conversation.jsonl"))?;
    let messages = parse_conversation_rows(&raw)?
        .into_iter()
        .map(|(_, value)| value)
        .collect::<Vec<_>>();

    let mut results = HashMap::<String, String>::new();
    for message in &messages {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("tool_result")
                && let Some(id) = block.get("tool_use_id").and_then(Value::as_str)
            {
                results.insert(
                    id.to_string(),
                    block
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                );
            }
        }
    }

    let index = crate::session::projection::ConversationIndex::build(&messages);

    let mut consumed_results = HashSet::new();
    let mut out = String::from("# session://current/history\n\n");
    for (msg_idx, message) in messages.iter().enumerate() {
        let id_prefix = index
            .id_at(msg_idx)
            .map(|id| format!("{id} "))
            .unwrap_or_default();
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        match (role, message.get("content")) {
            ("user", Some(Value::String(text))) if !text.trim().is_empty() => {
                out.push_str(&format!("## {id_prefix}user\n\n"));
                out.push_str(text);
                out.push_str("\n\n");
            }
            ("assistant", Some(content)) => {
                let mut body = Vec::new();
                match content {
                    Value::String(text) if !text.trim().is_empty() => body.push(text.to_string()),
                    Value::Array(blocks) => {
                        for block in blocks {
                            match block.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    let text =
                                        block.get("text").and_then(Value::as_str).unwrap_or("");
                                    if !text.trim().is_empty() {
                                        body.push(text.to_string());
                                    }
                                }
                                Some("tool_use") => {
                                    let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                                    let name =
                                        block.get("name").and_then(Value::as_str).unwrap_or("tool");
                                    let result = results.get(id).map(String::as_str);
                                    if result.is_some() {
                                        consumed_results.insert(id.to_string());
                                    }
                                    body.push(format_tool_exchange(
                                        name,
                                        block.get("input"),
                                        result,
                                    ));
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
                if !body.is_empty() {
                    out.push_str(&format!("## {id_prefix}assistant\n\n"));
                    out.push_str(&body.join("\n"));
                    out.push_str("\n\n");
                }
            }
            ("user", Some(Value::Array(blocks))) => {
                for block in blocks {
                    match block.get("type").and_then(Value::as_str) {
                        Some("tool_result") => {
                            let id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("<unknown>");
                            if !consumed_results.contains(id) {
                                let content =
                                    block.get("content").and_then(Value::as_str).unwrap_or("");
                                out.push_str(&format!(
                                    "## {id_prefix}tool result\n\n{}\n\n",
                                    format_tool_result_status(id, content)
                                ));
                            }
                        }
                        Some("tool_attachment") => {
                            let url = block
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("image://?");
                            out.push_str(&format!("## {id_prefix}image\n\n{url}\n\n"));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_conversation_rows(raw: &str) -> Result<Vec<(usize, Value)>> {
    Ok(parse_conversation_rows_with_physical(raw)?
        .into_iter()
        .map(|(_, logical_index, value)| (logical_index, value))
        .collect())
}

/// Parse `conversation.jsonl` into `(physical_seq, logical_index, row)`.
///
/// `physical_seq` is 1-based and counts blank lines, matching
/// `session::turns` turn records (`TurnRecord::start_seq`/`end_seq`); the
/// logical index counts parsed rows only and is the space
/// `ConversationIndex::id_at` addresses. Keeping both is what lets
/// `session://current/turns` label a record from its own rows.
fn parse_conversation_rows_with_physical(raw: &str) -> Result<Vec<(usize, usize, Value)>> {
    let ends_with_newline = raw.ends_with('\n');
    let lines = raw.lines().collect::<Vec<_>>();
    let mut rows = Vec::new();
    let mut message_index = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str(line) {
            Ok(value) => {
                rows.push((idx + 1, message_index, value));
                message_index += 1;
            }
            Err(_) if idx + 1 == lines.len() && !ends_with_newline => {}
            Err(error) => {
                bail!(
                    "Error: invalid conversation JSONL at line {}: {error}",
                    idx + 1
                )
            }
        }
    }
    Ok(rows)
}

fn format_tool_exchange(name: &str, input: Option<&Value>, result: Option<&str>) -> String {
    let arg = primary_tool_arg(input);
    let head = format!("-> {name}({arg})");
    match result {
        Some(content) => format!("{head} => {}", format_result_summary(content)),
        None => format!("{head} => pending"),
    }
}

fn format_tool_result_status(id: &str, content: &str) -> String {
    format!("-> {id} => {}", format_result_summary(content))
}

fn format_result_summary(content: &str) -> String {
    let line_count = if content.is_empty() {
        0
    } else {
        content.lines().count().max(1)
    };
    format!("{line_count} lines")
}

fn primary_tool_arg(input: Option<&Value>) -> String {
    const KEYS: &[&str] = &[
        "path",
        "command",
        "pattern",
        "url",
        "query",
        "prompt",
        "description",
        "name",
        "id",
    ];
    let Some(input) = input.and_then(Value::as_object) else {
        return String::new();
    };
    for key in KEYS {
        if let Some(value) = input.get(*key).and_then(Value::as_str)
            && !value.is_empty()
        {
            return one_line(value, 120);
        }
    }
    one_line(&Value::Object(input.clone()).to_string(), 120)
}

fn one_line(text: &str, max_chars: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let mut out = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        out.pop();
        out.push_str("...");
    }
    out
}

fn format_session_artifacts(dir: &Path) -> Result<String> {
    let raw = read_optional_file(&dir.join("artifacts/index.jsonl"))?;
    let mut out = String::from("# session://current/artifacts\n");
    for (idx, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(line)
            .map_err(|e| anyhow!("Error: invalid artifact index at line {}: {e}", idx + 1))?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("<unknown>");
        let tool = value
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or("<tool>");
        let bytes = value.get("bytes").and_then(Value::as_u64).unwrap_or(0);
        let description = value
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        out.push_str(&format!(
            "- artifact://{id} {tool} {bytes} bytes {description}\n"
        ));
    }
    Ok(out)
}

fn format_session_todo(ctx: &ToolContext, session_dir_override: Option<&Path>) -> Result<String> {
    let snapshot = if let Some(dir) = session_dir_override {
        crate::session::todo::TodoStore::load(dir.join("todos.json"))?.snapshot()
    } else {
        ctx.todo_store.snapshot()
    };
    let body = crate::tools::todo::render_snapshot(&snapshot, true);
    Ok(format!("# session://current/todo\n{body}"))
}

fn format_session_plan(dir: &Path) -> Result<String> {
    let confirmed = read_optional_file(&dir.join("plan.md"))?;
    let draft = read_optional_file(&dir.join("plan.draft"))?;
    let mut out = String::from("# session://current/plan\n");
    if !confirmed.trim().is_empty() {
        out.push_str("Status: confirmed\n\n");
        out.push_str(confirmed.trim());
    } else if !draft.trim().is_empty() {
        out.push_str("Status: draft\n\n");
        out.push_str(draft.trim());
    } else {
        out.push_str("Status: none");
    }
    Ok(out)
}

fn read_optional_file(path: &Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.into()),
    }
}

fn count_nonempty_lines(path: &Path) -> usize {
    read_optional_file(path)
        .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count())
        .unwrap_or(0)
}

fn format_stats_summary(stats: crate::session::stats::Stats) -> String {
    format!(
        "requests: agent={} compact={} sub_agent={}\ntokens: input={} output={} cache_read={} cache_create={} context={}",
        stats.agent_request_count,
        stats.compact_request_count,
        stats.sub_agent_request_count,
        stats.total_input_tokens,
        stats.total_output_tokens,
        stats.total_cache_read_tokens,
        stats.total_cache_creation_tokens,
        stats.current_context_tokens
    )
}

fn summarize_message(value: &Value) -> String {
    let role = value
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("<unknown>");
    let content = value.get("content").unwrap_or(&Value::Null);
    format!("{role}: {}", summarize_content(content))
}

fn summarize_content(content: &Value) -> String {
    match content {
        Value::String(text) => truncate_for_summary(text),
        Value::Array(items) => {
            let mut parts = Vec::new();
            for item in items {
                if let Some(kind) = item.get("type").and_then(Value::as_str) {
                    match kind {
                        "text" => {
                            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                            if !text.trim().is_empty() {
                                parts.push(format!("text {:?}", truncate_for_summary(text)));
                            }
                        }
                        "thinking" => {
                            let len = item
                                .get("thinking")
                                .and_then(Value::as_str)
                                .map(str::len)
                                .unwrap_or(0);
                            if len > 0 {
                                parts.push(format!("thinking {len} bytes"));
                            }
                        }
                        "tool_use" => {
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                            parts.push(format!("tool_use {name}"));
                        }
                        "tool_result" => {
                            let id = item
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("<id>");
                            let len = item
                                .get("content")
                                .and_then(Value::as_str)
                                .map(str::len)
                                .unwrap_or(0);
                            parts.push(format!("tool_result {id} {len} bytes"));
                        }
                        "tool_attachment" => {
                            let url = item.get("url").and_then(Value::as_str).unwrap_or("?");
                            let width = item.get("width").and_then(Value::as_u64).unwrap_or(0);
                            let height = item.get("height").and_then(Value::as_u64).unwrap_or(0);
                            parts.push(format!("image {url} ({width}x{height})"));
                        }
                        other => parts.push(other.to_string()),
                    }
                }
            }
            if parts.is_empty() {
                "<empty>".to_string()
            } else {
                parts.join("; ")
            }
        }
        Value::Null => "<null>".to_string(),
        other => truncate_for_summary(&other.to_string()),
    }
}

fn truncate_for_summary(text: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in normalized.chars().take(160) {
        out.push(ch);
    }
    if normalized.chars().count() > 160 {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
