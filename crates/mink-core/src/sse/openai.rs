use crate::protocol::{ErrorEvent, Event, StopEvent, TextEvent, ThinkingEvent, UsageEvent};
use crate::sse::toolcall::build_tool_call_event;
use anyhow::Result;
use serde_json::Value;
use std::collections::BTreeMap;

// ---- SSE frame parsing (reuses extract_frames from claude module) ----
// OpenAI SSE also uses `data:` lines delimited by `\n\n`.

#[derive(Default, Clone)]
struct PendingCall {
    id: String,
    name: String,
    arguments: String,
    /// Set when a provider sent `arguments` with a non-string type (e.g.
    /// `false`); the raw value is kept for the degraded candidate and its
    /// storm digest. Later valid fragments do not erase this evidence.
    arguments_type_error: Option<String>,
}
const MAX_TOOL_CALLS: usize = 1024;
const MAX_ARGUMENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct StreamLimit(pub(crate) &'static str);
impl std::fmt::Display for StreamLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for StreamLimit {}

/// Incremental OpenAI SSE parser.
#[derive(Default)]
pub struct OpenAIParser {
    stop_reason: String,
    prompt_tokens_total: Option<i64>,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_input_tokens: i64,
    cache_creation_input_tokens: i64,
    saw_text: bool,
    pending_calls: BTreeMap<i64, PendingCall>,
    calls_seen: usize,
    argument_bytes: usize,
    pending_usage: Option<UsageEvent>,
    pending_stop: Option<String>,
    saw_done: bool,
    saw_usage: bool,
    native_web: bool,
    web_progress: bool,
    web_reasoning: String,
    web_response: Option<crate::llm::deepseek_web::DeepSeekWebResponse>,
    think_tag_carry: String,
    saw_think_tag: bool,
}

impl OpenAIParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn enable_deepseek_web(&mut self, enabled: bool) {
        self.native_web = enabled;
    }

    fn reserve_call(&mut self, index: i64, arguments: Option<&Value>) -> Result<&mut PendingCall> {
        if !self.pending_calls.contains_key(&index) {
            if self.calls_seen >= MAX_TOOL_CALLS {
                return Err(StreamLimit("SSE tool call limit exceeded (1024)").into());
            }
            self.calls_seen += 1;
        }
        if let Some(value) = arguments {
            let bytes = value
                .as_str()
                .map_or_else(|| value.to_string().len(), str::len);
            if bytes > MAX_ARGUMENT_BYTES - self.argument_bytes {
                return Err(StreamLimit("SSE tool argument limit exceeded (8 MiB)").into());
            }
            self.argument_bytes += bytes;
        }
        Ok(self.pending_calls.entry(index).or_default())
    }

    /// Process one raw SSE line (e.g. `data: {"id":"chatcmpl-...",...}`).
    /// Returns Ok(true) when stream is done ([DONE]).
    pub fn process_line(
        &mut self,
        line: &str,
        emit: &mut dyn FnMut(Event) -> Result<()>,
    ) -> Result<bool> {
        let l = line.trim_end_matches(['\n', '\r']);

        // SSE 规范的 `retry: <ms>` 行只影响重连间隔，对单次请求流是可忽略
        // 的控制行（落入下方非 data 分支静默跳过）。历史上的大写 `RETRY:`
        // 分支匹配无值字面量、实际不可达，且一旦触发会半重置累计状态并
        // 丢失重置前的 usage 计费，已删除。

        if l.is_empty() || !l.starts_with("data:") {
            return Ok(false);
        }

        // Accept both `data: {...}` and `data:{...}` (some SSE senders omit
        // the optional space after the colon).
        let payload = l[5..].trim_start_matches(' ');
        if payload == "[DONE]" {
            self.saw_done = true;
            self.prepare_terminal_events(emit)?;
            return Ok(true);
        }

        let body: Value = serde_json::from_str(payload)?;
        if let Some(error) = body.get("error").filter(|v| !v.is_null()) {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("provider error envelope");
            // Structured fields let the runtime classify a `200` envelope by
            // code/type/status exactly like an HTTP error status. Unknown
            // envelopes stay permanent instead of guessing from text.
            let provider_code = error
                .get("code")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    error
                        .get("type")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            let status = error.get("status").and_then(|status| {
                status
                    .as_u64()
                    .and_then(|value| u16::try_from(value).ok())
                    .or_else(|| status.as_str().and_then(|value| value.parse().ok()))
            });
            emit(Event::Error(ErrorEvent {
                message: message.into(),
                provider_code,
                status,
            }))?;
            return Ok(false);
        }

        static NULL_VALUE: Value = Value::Null;
        let usage = body.get("usage").unwrap_or(&NULL_VALUE);
        if usage.get("prompt_tokens").is_some_and(|v| !v.is_null())
            || usage.get("completion_tokens").is_some_and(|v| !v.is_null())
            || usage.get("cached_tokens").is_some_and(|v| !v.is_null())
            || usage
                .get("prompt_tokens_details")
                .is_some_and(|v| !v.is_null())
            || usage
                .get("cache_creation_input_tokens")
                .is_some_and(|v| !v.is_null())
            || usage
                .get("prompt_cache_hit_tokens")
                .is_some_and(|v| !v.is_null())
        {
            self.saw_usage = true;
        }
        if let Some(v) = usage.get("completion_tokens").and_then(Value::as_i64) {
            self.output_tokens = v;
        }
        if let Some(v) = usage
            .get("cached_tokens")
            .and_then(Value::as_i64)
            .or_else(|| {
                usage
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(Value::as_i64)
            })
            .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_i64))
        {
            self.cache_read_input_tokens = v;
        }
        // cache_creation_input_tokens: direct field or from prompt_tokens_details.cache_creation
        if let Some(v) = usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_i64)
            .or_else(|| {
                usage
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cache_creation"))
                    .and_then(Value::as_i64)
            })
        {
            self.cache_creation_input_tokens = v;
        }
        if let Some(v) = usage.get("prompt_tokens").and_then(Value::as_i64) {
            self.prompt_tokens_total = Some(v);
        }
        self.recompute_input_tokens();
        let choice = body
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .unwrap_or(&NULL_VALUE);

        if let Some(r) = choice.get("finish_reason").and_then(Value::as_str)
            && !r.is_empty()
            && r != "null"
        {
            self.stop_reason = r.into();
        }

        let delta = choice.get("delta").unwrap_or(&NULL_VALUE);
        if let Some(content) = delta.get("content").and_then(Value::as_str) {
            let c = if !self.saw_text && !self.native_web {
                content.trim_start_matches(['\n', '\r']).to_string()
            } else {
                content.to_string()
            };
            if !c.is_empty() {
                self.saw_text = true;
                emit(Event::Text(TextEvent { content: c }))?;
            }
        }

        if let Some(reasoning) = delta
            .get("reasoning_content")
            .and_then(Value::as_str)
            .or_else(|| delta.get("reasoning").and_then(Value::as_str))
            && !reasoning.is_empty()
        {
            if self.native_web {
                self.web_reasoning.push_str(reasoning);
            }
            let (stripped, saw_tag) =
                strip_think_tags_incremental(&mut self.think_tag_carry, reasoning, false);
            if saw_tag {
                self.saw_think_tag = true;
            }
            if !stripped.is_empty() && !(self.saw_think_tag && stripped.trim().is_empty()) {
                emit(Event::Thinking(ThinkingEvent { content: stripped }))?;
            }
        }

        if self.native_web {
            self.read_deepseek_web(choice, delta, emit)?;
        }

        if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, tc) in tool_calls.iter().enumerate() {
                let idx = match tc.get("index").and_then(Value::as_i64) {
                    Some(i) => i,
                    None => self.resolve_implicit_tool_index(pos, tc),
                };
                let entry = self.reserve_call(idx, tc.pointer("/function/arguments"))?;
                if let Some(v) = tc.get("id").and_then(Value::as_str)
                    && !v.is_empty()
                {
                    anyhow::ensure!(
                        entry.id.is_empty() || entry.id == v,
                        "conflicting SSE tool call id at index {idx}"
                    );
                    entry.id = v.into();
                }
                if let Some(v) = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    && !v.is_empty()
                {
                    anyhow::ensure!(
                        entry.name.is_empty() || entry.name == v,
                        "conflicting SSE tool name at index {idx}"
                    );
                    entry.name = v.into();
                }
                if let Some(arguments) = tc.get("function").and_then(|f| f.get("arguments")) {
                    match arguments.as_str() {
                        Some(v) => {
                            entry.arguments.push_str(v);
                        }
                        None if !arguments.is_null() => {
                            entry.arguments_type_error = Some(arguments.to_string());
                        }
                        None => {
                            entry.arguments_type_error = Some("null".into());
                        }
                    }
                }
            }
        }
        if let Some(function_call) = delta.get("function_call").filter(|v| !v.is_null()) {
            let entry = self.reserve_call(0, function_call.get("arguments"))?;
            if entry.id.is_empty() {
                entry.id = crate::sse::toolcall::unique_call_id("legacy_function_call");
            }
            if let Some(v) = function_call.get("name").and_then(Value::as_str)
                && !v.is_empty()
            {
                entry.name = v.into();
            }
            if let Some(arguments) = function_call.get("arguments") {
                match arguments.as_str() {
                    Some(v) => entry.arguments.push_str(v),
                    None if !arguments.is_null() => {
                        entry.arguments_type_error = Some(arguments.to_string());
                    }
                    None => {
                        entry.arguments_type_error = Some("null".into());
                    }
                }
            }
        }

        if matches!(
            choice.get("finish_reason").and_then(Value::as_str),
            Some("tool_calls" | "function_call")
        ) {
            self.emit_pending(emit)?;
        }

        Ok(false)
    }

    fn read_deepseek_web(
        &mut self,
        choice: &Value,
        delta: &Value,
        emit: &mut dyn FnMut(Event) -> Result<()>,
    ) -> Result<()> {
        let progress = &choice["server_tool_event"];
        match progress["type"].as_str() {
            Some("step_reasoning_done") => self.web_reasoning.clear(),
            Some("call_started" | "call_completed") => {
                self.web_progress = true;
                if let Some(call) = crate::llm::deepseek_web::public_call(&progress["call"]) {
                    emit(Event::DeepSeekWebProgress(call))?;
                }
            }
            _ => {}
        }
        if !choice["finish_reason"]
            .as_str()
            .is_some_and(|reason| !reason.is_empty() && reason != "null")
        {
            return Ok(());
        }
        let calls = delta
            .get("server_tool_calls")
            .filter(|value| !value.is_null());
        let annotations = delta.get("annotations").filter(|value| !value.is_null());
        if calls.is_none() && annotations.is_none() && !self.web_progress {
            return Ok(());
        }
        anyhow::ensure!(
            calls.is_none_or(Value::is_array)
                && annotations.is_none_or(Value::is_array)
                && (!self.web_progress || calls.is_some()),
            "invalid DeepSeek web terminal metadata"
        );
        self.web_response = Some(crate::llm::deepseek_web::DeepSeekWebResponse {
            calls: calls.cloned(),
            annotations: annotations.cloned(),
            reasoning: std::mem::take(&mut self.web_reasoning),
        });
        Ok(())
    }

    /// Flush pending usage + stop events.
    pub fn flush(&mut self, emit: &mut dyn FnMut(Event) -> Result<()>) -> Result<()> {
        if !self.think_tag_carry.is_empty() {
            let (flushed, saw_tag) =
                strip_think_tags_incremental(&mut self.think_tag_carry, "", true);
            if saw_tag {
                self.saw_think_tag = true;
            }
            if !flushed.is_empty() && !(self.saw_think_tag && flushed.trim().is_empty()) {
                emit(Event::Thinking(ThinkingEvent { content: flushed }))?;
            }
        }
        if let Some(usage) = self.pending_usage.take() {
            emit(Event::Usage(usage))?;
        }
        if let Some(reason) = self.pending_stop.take() {
            emit(Event::Stop(StopEvent { reason }))?;
        }
        Ok(())
    }

    /// Finalize a stream that reached transport EOF. Some compatible
    /// providers close after a finish_reason frame without sending [DONE].
    pub fn finish_eof(&mut self, emit: &mut dyn FnMut(Event) -> Result<()>) -> Result<()> {
        if self.pending_stop.is_some() || self.saw_done {
            return Ok(());
        }
        if self.stop_reason.is_empty() {
            anyhow::bail!("stream ended before finish_reason");
        }
        self.prepare_terminal_events(emit)
    }

    fn prepare_terminal_events(&mut self, emit: &mut dyn FnMut(Event) -> Result<()>) -> Result<()> {
        self.emit_pending(emit)?;
        if let Some(response) = self.web_response.take() {
            emit(Event::DeepSeekWeb(response))?;
        }
        if self.saw_usage {
            self.pending_usage = Some(UsageEvent {
                input_tokens: self.input_tokens,
                output_tokens: self.output_tokens,
                cache_read_input_tokens: self.cache_read_input_tokens,
                cache_creation_input_tokens: self.cache_creation_input_tokens,
            });
        } else {
            emit(Event::UsageUnavailable)?;
        }
        self.pending_stop = Some(self.stop_reason.clone());
        Ok(())
    }

    fn recompute_input_tokens(&mut self) {
        let Some(total) = self.prompt_tokens_total else {
            return;
        };
        // UsageEvent input/cache-read/cache-creation are disjoint partitions.
        // Cache details may arrive in later SSE frames than prompt_tokens, so
        // recompute from the retained total after every usage update.
        self.input_tokens = total
            .saturating_sub(self.cache_read_input_tokens)
            .saturating_sub(self.cache_creation_input_tokens)
            .max(0);
    }

    fn emit_pending(&mut self, emit: &mut dyn FnMut(Event) -> Result<()>) -> Result<()> {
        for call in self.pending_calls.values_mut() {
            // Every candidate is surfaced with its identity: a missing name is
            // emitted as an invalid candidate (the round layer drops the whole
            // batch) instead of being silently skipped.
            let name = std::mem::take(&mut call.name);
            let id = std::mem::take(&mut call.id);
            let arguments = std::mem::take(&mut call.arguments);
            let type_error = call.arguments_type_error.take();
            let built = build_tool_call_event(&name, &id, &arguments);
            let event = match (type_error, built) {
                // A wrong-typed `arguments` is real response damage: keep the
                // error — later fragments never "correct" it in stream; the
                // model resends in the next round — and surface the degraded
                // candidate instead of executing with empty/wrong
                // arguments.
                (Some(raw), _) => crate::sse::toolcall::degraded_tool_call(
                    &name,
                    &id,
                    &raw,
                    "tool arguments must be a JSON string",
                ),
                (None, Ok(event)) => event,
                (None, Err(original)) => {
                    // Unsafe lexical repairs (closing truncated strings,
                    // filling nulls) must never be executed directly: an
                    // unparsable payload is reported to the model, which
                    // resends corrected arguments. The raw payload digest
                    // keeps distinct bad calls distinct for storm accounting.
                    crate::sse::toolcall::degraded_tool_call(
                        &name,
                        &id,
                        &arguments,
                        &format!("{original:#}"),
                    )
                }
            };
            emit(Event::ToolCall(event))?;
        }
        // Consumed candidates are removed so a second terminal pass (finish
        // reason followed by [DONE]/EOF) cannot re-emit empty placeholders.
        self.pending_calls.clear();
        Ok(())
    }
    fn resolve_implicit_tool_index(&self, pos: usize, tc: &Value) -> i64 {
        if pos > 0 {
            let candidate = i64::try_from(pos).unwrap_or(i64::MAX);
            if !self.pending_calls.contains_key(&candidate) {
                return candidate;
            }
            return self
                .pending_calls
                .keys()
                .next_back()
                .map_or(candidate, |k| k.saturating_add(1));
        }
        let tc_id = tc
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(existing) = self.pending_calls.get(&0)
            && !existing.id.is_empty()
            && tc_id.is_some_and(|id| id != existing.id)
        {
            return self
                .pending_calls
                .keys()
                .next_back()
                .map_or(1, |k| k.saturating_add(1));
        }
        0
    }
}

fn strip_think_tags_incremental(carry: &mut String, chunk: &str, flush: bool) -> (String, bool) {
    let mut combined = std::mem::take(carry);
    combined.push_str(chunk);
    let had_tag = combined.contains("<think>") || combined.contains("</think>");
    let mut stripped = combined.replace("<think>", "").replace("</think>", "");
    if !flush {
        let mut hold = 0usize;
        for tag in ["<think>", "</think>"] {
            let max_prefix = stripped.len().min(tag.len().saturating_sub(1));
            for len in (1..=max_prefix).rev() {
                if stripped.is_char_boundary(stripped.len() - len)
                    && stripped.ends_with(&tag[..len])
                {
                    hold = hold.max(len);
                    break;
                }
            }
        }
        if hold > 0 {
            let split_at = stripped.len() - hold;
            *carry = stripped.split_off(split_at);
        }
    }
    (stripped, had_tag)
}

#[cfg(test)]
#[path = "openai_tests.rs"]
mod tests;
