use crate::llm::client::{OpenAiCompatibleOptions, TokenParamKind};
use anyhow::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};

pub fn build_openai_body(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    system_prompt: &str,
    max_tokens: i32,
) -> Result<Vec<u8>> {
    build_openai_body_with_options(
        model,
        messages,
        tools,
        system_prompt,
        max_tokens,
        &OpenAiCompatibleOptions::default(),
    )
}

pub fn build_openai_body_with_options(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    system_prompt: &str,
    max_tokens: i32,
    options: &OpenAiCompatibleOptions,
) -> Result<Vec<u8>> {
    build_openai_body_with_options_and_extensions(
        model,
        messages,
        tools,
        system_prompt,
        max_tokens,
        options,
        None,
        &BTreeMap::new(),
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_openai_body_with_options_and_extensions(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    system_prompt: &str,
    max_tokens: i32,
    options: &OpenAiCompatibleOptions,
    tool_choice: Option<&Value>,
    extra_body: &BTreeMap<String, Value>,
) -> Result<Vec<u8>> {
    let converted = convert_messages_to_openai(messages, tools)?;
    validate_no_orphaned_tool_results(&converted)?;
    let openai_tools = convert_tools_to_openai(tools);
    build_openai_body_from_converted(
        model,
        &converted,
        &openai_tools,
        system_prompt,
        max_tokens,
        options,
        tool_choice,
        extra_body,
    )
}

/// Build the wire body from already converted OpenAI messages and tools.
///
/// The conversion is intentionally separate: a round can reuse one converted
/// projection for both token estimation and the final body instead of walking
/// the full history twice.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_openai_body_from_converted(
    model: &str,
    messages: &[Value],
    tools: &[Value],
    system_prompt: &str,
    max_tokens: i32,
    options: &OpenAiCompatibleOptions,
    tool_choice: Option<&Value>,
    extra_body: &BTreeMap<String, Value>,
) -> Result<Vec<u8>> {
    use serde::Serialize;
    use serde::ser::{SerializeMap, SerializeSeq};

    struct SystemMessage<'a>(&'a str);
    impl Serialize for SystemMessage<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(2))?;
            map.serialize_entry("role", "system")?;
            map.serialize_entry("content", self.0)?;
            map.end()
        }
    }

    struct PrefixedMessages<'a> {
        system_prompt: &'a str,
        messages: &'a [Value],
    }
    impl Serialize for PrefixedMessages<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let has_sys = !self.system_prompt.is_empty();
            let mut seq =
                serializer.serialize_seq(Some(self.messages.len() + usize::from(has_sys)))?;
            if has_sys {
                seq.serialize_element(&SystemMessage(self.system_prompt))?;
            }
            for msg in self.messages {
                seq.serialize_element(msg)?;
            }
            seq.end()
        }
    }

    struct StreamOptions {
        include_usage: bool,
    }
    impl Serialize for StreamOptions {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry("include_usage", &self.include_usage)?;
            map.end()
        }
    }

    struct OpenAiRequestBody<'a> {
        model: &'a str,
        messages: PrefixedMessages<'a>,
        max_tokens: i32,
        options: &'a OpenAiCompatibleOptions,
        tools: &'a [Value],
        tool_choice: Option<&'a Value>,
        extra_body: &'a BTreeMap<String, Value>,
    }
    impl Serialize for OpenAiRequestBody<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(None)?;
            map.serialize_entry("model", self.model)?;
            map.serialize_entry("stream", &true)?;
            map.serialize_entry("messages", &self.messages)?;
            match self.options.token_param {
                TokenParamKind::MaxTokens => map.serialize_entry("max_tokens", &self.max_tokens)?,
                TokenParamKind::MaxCompletionTokens => {
                    map.serialize_entry("max_completion_tokens", &self.max_tokens)?
                }
            }
            if self.options.include_usage {
                map.serialize_entry(
                    "stream_options",
                    &StreamOptions {
                        include_usage: true,
                    },
                )?;
            }
            if self.options.send_reasoning_effort
                && let Some(reasoning_effort) = &self.options.reasoning_effort
            {
                map.serialize_entry("reasoning_effort", reasoning_effort)?;
            }
            if let Some(parallel_tool_calls) = self.options.parallel_tool_calls {
                map.serialize_entry("parallel_tool_calls", &parallel_tool_calls)?;
            }
            for (key, value) in self.extra_body {
                if !is_reserved_body_key(key) {
                    map.serialize_entry(key, value)?;
                }
            }
            if !self.tools.is_empty() {
                map.serialize_entry("tools", self.tools)?;
                if let Some(tool_choice) = self.tool_choice {
                    map.serialize_entry("tool_choice", tool_choice)?;
                }
            }
            map.end()
        }
    }

    let body = OpenAiRequestBody {
        model,
        messages: PrefixedMessages {
            system_prompt,
            messages,
        },
        max_tokens,
        options,
        tools,
        tool_choice,
        extra_body,
    };
    Ok(serde_json::to_vec(&body)?)
}

pub(crate) fn estimate_openai_context_tokens(
    messages: &[Value],
    tools: &[Value],
    system_prompt: &str,
) -> Result<usize> {
    let converted = convert_messages_to_openai(messages, tools)?;
    validate_no_orphaned_tool_results(&converted)?;
    let openai_tools = convert_tools_to_openai(tools);
    estimate_openai_converted(&converted, &openai_tools, system_prompt)
}

/// Estimate tokens from an already converted OpenAI projection.
///
/// `messages` must not contain materialized image data URLs for the normal
/// budget path: the byte estimate would count the base64 payload as text on
/// top of the separate tile estimate. The caller keeps `tool_attachment`
/// metadata in the projection until send time, exactly like the pre-refactor
/// estimate did.
#[derive(Default)]
struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(serde::Serialize)]
struct SystemMessageRef<'a> {
    role: &'static str,
    content: &'a str,
}

pub(crate) fn estimate_openai_converted(
    converted: &[Value],
    openai_tools: &[Value],
    system_prompt: &str,
) -> Result<usize> {
    // Single-consumption: `project_request_messages` already turned consumed
    // references into text citations, so only the unconsumed batch counts
    // image tokens. The JSON byte estimate covers text and already-
    // materialized data URLs; a pre-materialization `tool_attachment` block
    // is only metadata, so its eventual pixel payload is added with the
    // tile estimator (review fix #3).
    let mut image_tokens = 0usize;
    for message in converted {
        let Some(blocks) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_attachment") {
                continue;
            }
            let width = block.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
            let height = block.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
            // Conservative: preflight assumes the configured high detail.
            image_tokens = image_tokens.saturating_add(
                crate::capabilities::model_capabilities::estimate_image_tokens(
                    width,
                    height,
                    crate::capabilities::model_capabilities::ImageDetail::High,
                ) as usize,
            );
        }
    }
    // Count serialized JSON bytes without cloning `converted` or allocating
    // temporary byte buffers. Produces the exact same length as
    // `serde_json::to_vec(&request_messages)?.len()`.
    let mut msg_counter = ByteCounter(2); // `[` and `]`
    let mut first = true;
    if !system_prompt.is_empty() {
        serde_json::to_writer(
            &mut msg_counter,
            &SystemMessageRef {
                role: "system",
                content: system_prompt,
            },
        )?;
        first = false;
    }
    for message in converted {
        if !first {
            msg_counter.0 = msg_counter.0.saturating_add(1); // `,`
        }
        serde_json::to_writer(&mut msg_counter, message)?;
        first = false;
    }
    let mut tool_counter = ByteCounter(0);
    serde_json::to_writer(&mut tool_counter, openai_tools)?;
    Ok(msg_counter
        .0
        .saturating_add(tool_counter.0)
        .div_ceil(3)
        .saturating_add(image_tokens))
}

fn is_reserved_body_key(key: &str) -> bool {
    matches!(
        key,
        "model"
            | "messages"
            | "stream"
            | "tools"
            | "tool_choice"
            | "max_tokens"
            | "max_completion_tokens"
    )
}

pub(crate) fn convert_messages_to_openai(
    messages: &[Value],
    tools: &[Value],
) -> Result<Vec<Value>> {
    let native_web = super::deepseek_web::enabled(tools);
    let mut result = Vec::new();
    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let content = msg.get("content").cloned().unwrap_or(Value::Null);
        if content.is_array() && role == "assistant" {
            let mut assistant = convert_assistant_message(&content)?;
            if native_web && let Some(web) = super::deepseek_web::replay_fields(msg) {
                assistant["server_tool_calls"] = web["calls"].clone();
                assistant["reasoning_content"] = web["reasoning_content"].clone();
            }
            result.push(assistant);
            continue;
        }
        if content.is_array() && role == "user" {
            let tool_msgs = convert_tool_result_messages(&content)?;
            if !tool_msgs.is_empty() {
                result.extend(tool_msgs);
                continue;
            }
        }
        let mut message = msg.clone();
        if let Some(object) = message.as_object_mut() {
            object.remove("_mink");
            object.remove("internal");
            if !native_web {
                object.remove("server_tool_calls");
            }
        }
        result.push(message);
    }
    let mut exchanges = crate::session::exchange::Exchanges::default();
    let mut matched = HashSet::new();
    for (seq, msg) in result.iter().enumerate() {
        match msg["role"].as_str() {
            Some("assistant") => {
                for (index, call) in msg["tool_calls"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    if let Some(id) = call["id"].as_str() {
                        exchanges.push(id, (seq, index));
                    }
                }
            }
            Some("tool") => {
                if let Some(pos) = msg["tool_call_id"]
                    .as_str()
                    .and_then(|id| exchanges.resolve(id))
                {
                    matched.insert(pos);
                }
            }
            _ => {}
        }
    }
    for (seq, msg) in result.iter_mut().enumerate() {
        strip_orphaned_tool_calls(msg, |index| matched.contains(&(seq, index)));
    }
    Ok(result)
}

pub(crate) fn validate_no_orphaned_tool_results(converted: &[Value]) -> Result<()> {
    let mut active_call_ids: Option<HashSet<&str>> = None;
    for msg in converted {
        match msg.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                let ids: HashSet<&str> = msg
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c.get("id").and_then(Value::as_str))
                    .collect();
                active_call_ids = (!ids.is_empty()).then_some(ids);
            }
            Some("tool") => {
                let call_id = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let matched = !call_id.is_empty()
                    && active_call_ids
                        .as_mut()
                        .is_some_and(|ids| ids.remove(call_id));
                if !matched {
                    anyhow::bail!(
                        "orphaned tool_result '{call_id}' has no matching preceding assistant tool_use"
                    );
                }
            }
            _ => {
                active_call_ids = None;
            }
        }
    }
    Ok(())
}

/// Remove orphaned tool_calls from an assistant message that have no matching tool result.
fn strip_orphaned_tool_calls(msg: &mut Value, matched: impl Fn(usize) -> bool) {
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return;
    }
    let Some(tool_calls) = msg.get("tool_calls").and_then(Value::as_array) else {
        return;
    };
    let filtered: Vec<Value> = tool_calls
        .iter()
        .enumerate()
        .filter_map(|(i, call)| matched(i).then_some(call))
        .cloned()
        .collect();
    if filtered.len() == tool_calls.len() {
        return; // All matched, no change needed
    }
    if filtered.is_empty() {
        // Remove tool_calls field entirely
        if let Some(obj) = msg.as_object_mut() {
            obj.remove("tool_calls");
        }
    } else {
        msg["tool_calls"] = Value::Array(filtered);
    }
}

fn convert_assistant_message(content: &Value) -> Result<Value> {
    let blocks = content.as_array().cloned().unwrap_or_default();
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str).unwrap_or("") {
            "thinking" => {
                reasoning.push_str(block.get("thinking").and_then(Value::as_str).unwrap_or(""))
            }
            "text" => text.push_str(block.get("text").and_then(Value::as_str).unwrap_or("")),
            "tool_use" => {
                let args = block
                    .get("input")
                    .cloned()
                    .unwrap_or(Value::Object(Default::default()));
                tool_calls.push(json!({
                    "id": block.get("id").and_then(Value::as_str).unwrap_or(""),
                    "type": "function",
                    "function": {
                        "name": block.get("name").and_then(Value::as_str).unwrap_or(""),
                        "arguments": args.to_string(),
                    }
                }));
            }
            _ => {}
        }
    }
    let mut msg = json!({ "role": "assistant", "reasoning_content": reasoning, "content": text });
    if !tool_calls.is_empty() {
        msg["tool_calls"] = Value::Array(tool_calls);
    }
    Ok(msg)
}

fn convert_tool_result_messages(content: &Value) -> Result<Vec<Value>> {
    let blocks = content.as_array().cloned().unwrap_or_default();
    let mut out = Vec::new();
    // tool_result blocks become tool-role messages (existing protocol); the
    // remaining blocks (text labels / tool_attachment) become one residual
    // user message preserving their interleaved order (v7 §9.1).
    let mut residual = Vec::new();
    for b in blocks {
        if b.get("type").and_then(Value::as_str) == Some("tool_result") {
            out.push(json!({
                "role":"tool",
                "tool_call_id": b.get("tool_use_id").and_then(Value::as_str).unwrap_or(""),
                "content": b.get("content").and_then(Value::as_str).unwrap_or(""),
            }));
        } else {
            residual.push(b);
        }
    }
    if !residual.is_empty() {
        out.push(json!({"role":"user","content":residual}));
    }
    Ok(out)
}

pub(crate) fn convert_tools_to_openai(tools: &[Value]) -> Vec<Value> {
    tools.iter().map(|tool| {
        if tool.get("type").and_then(Value::as_str) == Some("function") || super::deepseek_web::is_declaration(tool) { return tool.clone(); }
        json!({
            "type":"function",
            "function":{
                "name": tool.get("name").cloned().unwrap_or(Value::String(String::new())),
                "description": tool.get("description").cloned().unwrap_or(Value::String(String::new())),
                "parameters": tool.get("input_schema").cloned().or_else(|| tool.get("parameters").cloned()).unwrap_or_else(|| json!({})),
            }
        })
    }).collect()
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
