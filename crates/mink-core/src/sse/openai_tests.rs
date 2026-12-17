use super::*;

fn collect_lines(parser: &mut OpenAIParser, lines: &[&str]) -> Vec<Event> {
    let mut events = Vec::new();
    for &l in lines {
        let full = format!("{l}\n");
        parser
            .process_line(&full, &mut |e| {
                events.push(e);
                Ok(())
            })
            .unwrap();
    }
    parser
        .flush(&mut |e| {
            events.push(e);
            Ok(())
        })
        .unwrap();
    events
}

fn collect_lines_with_eof(parser: &mut OpenAIParser, lines: &[&str]) -> Result<Vec<Event>> {
    let mut events = Vec::new();
    for &l in lines {
        let full = format!("{l}\n");
        parser.process_line(&full, &mut |e| {
            events.push(e);
            Ok(())
        })?;
    }
    parser.finish_eof(&mut |e| {
        events.push(e);
        Ok(())
    })?;
    parser.flush(&mut |e| {
        events.push(e);
        Ok(())
    })?;
    Ok(events)
}

#[test]
fn basic_text_with_done() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello\"},\"finish_reason\":null}]}",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" World\"},\"finish_reason\":null}]}",
        "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let texts: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Text(t) => Some(t.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["Hello", " World"]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Stop(s) if s.reason == "stop"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Usage(u) if u.input_tokens == 10 && u.output_tokens == 5))
    );
}

#[test]
fn web_stream_preserves_final_replay_and_unicode_offsets() {
    let mut parser = OpenAIParser::new();
    parser.enable_deepseek_web(true);
    let events = collect_lines(
        &mut parser,
        &[
            r#"data: {"choices":[{"delta":{"reasoning_content":"step one"}}]}"#,
            r#"data: {"choices":[{"delta":{},"server_tool_event":{"type":"step_reasoning_done","step":0}}]}"#,
            r#"data: {"choices":[{"delta":{},"server_tool_event":{"type":"call_started","step":0,"call":{"id":"srvtoolu_1","type":"deepseek_read_url","action":{"type":"read_link","url":"https://example.test/"}}}}]}"#,
            r#"data: {"choices":[{"delta":{"reasoning_content":"final step","content":"\n🌏正文"}}]}"#,
            r#"data: {"choices":[{"finish_reason":"stop","delta":{"server_tool_calls":[{"index":0,"reasoning_content":"step one","calls":[{"index":0,"id":"srvtoolu_1","type":"deepseek_read_url","kind":"read_link","status":"completed","signature":"opaque","page":{"url":"https://example.test/"}}]}],"annotations":[{"type":"url_citation","url_citation":{"url":"https://example.test/","start_index":2,"end_index":4}}]}}],"usage":{"prompt_tokens":10,"completion_tokens":4}}"#,
            "data: [DONE]",
        ],
    );
    assert!(matches!(&events[1], Event::DeepSeekWebProgress(call) if call["id"] == "srvtoolu_1"));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::Text(text) if text.content == "\n🌏正文"))
    );
    let response = events
        .iter()
        .find_map(|event| match event {
            Event::DeepSeekWeb(response) => Some(response),
            _ => None,
        })
        .unwrap();
    assert_eq!(response.reasoning, "final step");
    assert_eq!(
        response.calls.as_ref().unwrap()[0]["calls"][0]["signature"],
        "opaque"
    );
    let public = response.public_block();
    assert_eq!(public["citations"][0]["start_index"], 2);
    assert!(!public.to_string().contains("opaque"));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Event::ToolCall(_)))
    );
    assert!(matches!(events.last(), Some(Event::Stop(stop)) if stop.reason == "stop"));
}

#[test]
fn sse_data_without_space_after_colon_is_accepted() {
    let mut parser = OpenAIParser::new();
    let events = collect_lines(
        &mut parser,
        &[
            "data:{\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}",
            "data:[DONE]",
        ],
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Text(t) if t.content == "ok"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Usage(u) if u.input_tokens == 5 && u.output_tokens == 2))
    );
}

#[test]
fn cached_tokens_larger_than_prompt_tokens_does_not_underflow() {
    let mut parser = OpenAIParser::new();
    let events = collect_lines(
        &mut parser,
        &[
            "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"prompt_tokens_details\":{\"cached_tokens\":8}}}",
            "data: [DONE]",
        ],
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Usage(u) if u.input_tokens == 0 && u.output_tokens == 2)),
        "events: {events:?}"
    );
}

#[test]
fn missing_provider_usage_is_not_reported_as_zero_tokens() {
    let mut parser = OpenAIParser::new();
    let events = collect_lines(
        &mut parser,
        &[
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}",
            "data: [DONE]",
        ],
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::UsageUnavailable))
    );
    assert!(!events.iter().any(|event| matches!(event, Event::Usage(_))));
}

#[test]
fn reasoning_content_becomes_thinking() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"Let me think...\"}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Thinking(t) if t.content == "Let me think..."))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Text(t) if t.content == "OK"))
    );
}

#[test]
fn reasoning_content_strips_think_tags() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"<think>Plan step\\n</think>\\n\"}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"</think>\\n\\n\"}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let thinking: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Thinking(t) => Some(t.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking, vec!["Plan step\n\n"]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Text(t) if t.content == "OK"))
    );
}

#[test]
fn text_content_preserves_literal_think_tags() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"literal </think>\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Text(t) if t.content == "literal </think>"))
    );
}

#[test]
fn tool_calls_merged_across_chunks() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"/tmp/f.txt\\\"\"}}]}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let calls: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolCall(c) => Some(c.name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(calls, vec!["Read"]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Stop(s) if s.reason == "tool_calls"))
    );
}

#[test]
fn legacy_function_call_becomes_tool_call() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"function_call\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"/tmp/f.txt\\\"}\"}},\"finish_reason\":\"function_call\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ToolCall(c)
            if c.name == "Read" && c.fields.get("path").map(String::as_str) == Some("/tmp/f.txt")
    )));
}

#[test]
fn legacy_function_call_ids_are_unique_across_responses() {
    // The generated compatibility id must not collide with ids already
    // present in the conversation history (two responses never share it).
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"function_call\":{\"name\":\"Read\",\"arguments\":\"{}\"}},\"finish_reason\":\"function_call\"}]}",
        "data: [DONE]",
    ];
    let mut first = OpenAIParser::new();
    let first_events = collect_lines(&mut first, &lines);
    let mut second = OpenAIParser::new();
    let second_events = collect_lines(&mut second, &lines);
    let id = |events: &[Event]| {
        events
            .iter()
            .find_map(|e| match e {
                Event::ToolCall(c) => Some(c.id.clone()),
                _ => None,
            })
            .expect("legacy call surfaced")
    };
    let first_id = id(&first_events);
    let second_id = id(&second_events);
    assert!(first_id.starts_with("legacy_function_call_"), "{first_id}");
    assert_ne!(first_id, second_id);
}

#[test]
fn empty_tool_call_arguments_default_to_empty_object() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_empty\",\"type\":\"function\",\"function\":{\"name\":\"Glob\",\"arguments\":\"\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ToolCall(c) if c.name == "Glob" && c.input_json == serde_json::json!({})
    )));
}

#[test]
fn finish_reason_without_done_flushes_stop_on_eof() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"OK\"},\"finish_reason\":null}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1}}",
    ];
    let events = collect_lines_with_eof(&mut p, &lines).unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Stop(s) if s.reason == "stop"))
    );
}

#[test]
fn eof_without_finish_reason_is_error() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}",
    ];
    let err = collect_lines_with_eof(&mut p, &lines)
        .unwrap_err()
        .to_string();
    assert!(err.contains("stream ended before finish_reason"), "{err}");
}

#[test]
fn truncated_tool_call_arguments_are_not_auto_repaired() {
    // A truncated payload is surfaced with its parse error and raw-argument
    // digest; it is never lexically repaired and executed.
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"/tmp/f.txt\\\"\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("the truncated candidate is still surfaced");
    assert_eq!(call.name, "Read");
    assert!(call.parse_error.is_some(), "{call:?}");
    assert!(call.raw_arguments_digest.is_some(), "{call:?}");
    assert!(call.fields.is_empty(), "{call:?}");
}

#[test]
fn non_string_tool_arguments_are_surfaced_as_damaged() {
    // `arguments` with the wrong type must not be ignored (which
    // would execute the tool with empty arguments); it becomes a degraded
    // candidate with a parse error and a raw-argument digest.
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"TodoRead\",\"arguments\":false}}]},\"finish_reason\":\"tool_calls\"}]}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("the candidate is surfaced");
    assert_eq!(call.name, "TodoRead");
    let error = call.parse_error.as_deref().unwrap_or_default();
    assert!(error.contains("must be a JSON string"), "{error}");
    assert!(call.raw_arguments_digest.is_some(), "{call:?}");
    assert!(call.fields.is_empty(), "{call:?}");
}

#[test]
fn valid_arguments_after_a_type_error_fragment_win() {
    // Superseded by audit F3 (type errors are sticky): kept as the inverted
    // regression so the previous "legal fragment wins" contract cannot come
    // back by accident.
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":false}}]}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"/x\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("the candidate is surfaced");
    assert!(
        call.parse_error
            .as_deref()
            .unwrap_or_default()
            .contains("must be a JSON string"),
        "{call:?}"
    );
    assert!(call.fields.is_empty(), "{call:?}");
}

#[test]
fn empty_arguments_fragment_does_not_clear_a_type_error() {
    // An empty string fragment is not a correction; the type
    // error must survive and produce a degraded candidate.
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"TodoRead\",\"arguments\":false}}]}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\"}}]},\"finish_reason\":\"tool_calls\"}]}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("the candidate is surfaced");
    let error = call.parse_error.as_deref().unwrap_or_default();
    assert!(error.contains("must be a JSON string"), "{error}");
    assert!(call.raw_arguments_digest.is_some(), "{call:?}");
}

#[test]
fn valid_arguments_fragment_does_not_clear_a_type_error() {
    // Once the arguments type is damaged, the error is sticky — a
    // later valid fragment does not "correct" it in stream; the model resends
    // in the next round.
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":true}}]}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"/x\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("the candidate is surfaced");
    assert!(
        call.parse_error
            .as_deref()
            .unwrap_or_default()
            .contains("must be a JSON string"),
        "{call:?}"
    );
    assert!(call.fields.is_empty(), "{call:?}");
}

#[test]
fn earlier_valid_arguments_do_not_hide_a_late_type_error() {
    // A valid `{}` first, then a boolean — the late type error
    // must survive.
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"TodoRead\",\"arguments\":\"{}\"}}]}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":false}}]},\"finish_reason\":\"tool_calls\"}]}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("the candidate is surfaced");
    assert!(
        call.parse_error
            .as_deref()
            .unwrap_or_default()
            .contains("must be a JSON string"),
        "{call:?}"
    );
}

#[test]
fn null_arguments_are_not_a_zero_argument_call() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"TodoRead\",\"arguments\":null}}]},\"finish_reason\":\"tool_calls\"}]}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("the candidate is surfaced");
    assert!(
        call.parse_error.is_some(),
        "null arguments must not execute as {{}}: {call:?}"
    );
}

#[test]
fn legacy_function_call_late_type_error_is_sticky() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"function_call\":{\"name\":\"TodoRead\",\"arguments\":\"{}\"}},\"finish_reason\":null}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"function_call\":{\"arguments\":false}},\"finish_reason\":\"function_call\"}]}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("the candidate is surfaced");
    assert!(
        call.parse_error
            .as_deref()
            .unwrap_or_default()
            .contains("must be a JSON string"),
        "{call:?}"
    );
}

#[test]
fn unparseable_tool_call_arguments_emit_parse_error_call() {
    // Arguments with a missing comma are not a truncation shape: the parser
    // must NOT fail the turn — it emits a ToolCall marked with the parse
    // error so the runner can turn it into a failed tool result.
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_bad\",\"type\":\"function\",\"function\":{\"name\":\"Edit\",\"arguments\":\"{\\\"path\\\": \\\"/tmp/f.txt\\\" \\\"edits\\\": []}\"}}]},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let bad = events.iter().find_map(|e| match e {
        Event::ToolCall(c) if c.name == "Edit" => Some(c),
        _ => None,
    });
    let bad = bad.expect("degraded call must be emitted");
    assert_eq!(bad.input_json, serde_json::json!({}));
    let err = bad.parse_error.as_deref().expect("parse error present");
    assert!(err.contains("parse tool input"), "{err}");
}

#[test]
fn cached_tokens_from_prompt_tokens_details() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":1,\"prompt_tokens_details\":{\"cached_tokens\":80}}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let usage = events
        .iter()
        .find_map(|e| match e {
            Event::Usage(u) => Some(u),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.input_tokens, 20); // 100 - 80
    assert_eq!(usage.cache_read_input_tokens, 80);
}
#[test]
fn cache_creation_input_tokens_from_direct_field() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":2,\"cache_creation_input_tokens\":60,\"prompt_tokens_details\":{\"cached_tokens\":40}}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let usage = events
        .iter()
        .find_map(|e| match e {
            Event::Usage(u) => Some(u),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.input_tokens, 0); // 100 - 40 read - 60 creation
    assert_eq!(usage.cache_creation_input_tokens, 60);
    assert_eq!(usage.cache_read_input_tokens, 40);
}

#[test]
fn cache_creation_input_tokens_from_prompt_tokens_details() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"y\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":200,\"completion_tokens\":3,\"prompt_tokens_details\":{\"cached_tokens\":150,\"cache_creation\":48}}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let usage = events
        .iter()
        .find_map(|e| match e {
            Event::Usage(u) => Some(u),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.cache_creation_input_tokens, 48);
    assert_eq!(usage.cache_read_input_tokens, 150);
    assert_eq!(usage.input_tokens, 2); // 200 - 150 read - 48 creation
}

#[test]
fn cache_creation_in_later_frame_recomputes_disjoint_input() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{}}],\"usage\":{\"prompt_tokens\":100,\"prompt_tokens_details\":{\"cached_tokens\":40}}}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"cache_creation_input_tokens\":60,\"completion_tokens\":2}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let usage = events
        .iter()
        .find_map(|event| match event {
            Event::Usage(usage) => Some(usage),
            _ => None,
        })
        .expect("usage event");
    assert_eq!(usage.input_tokens, 0);
    assert_eq!(usage.cache_read_input_tokens, 40);
    assert_eq!(usage.cache_creation_input_tokens, 60);
    assert_eq!(usage.output_tokens, 2);
}

#[test]
fn cached_tokens_from_native_deepseek_spelling() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"x\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":1,\"prompt_cache_hit_tokens\":70,\"prompt_cache_miss_tokens\":30}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let usage = events
        .iter()
        .find_map(|e| match e {
            Event::Usage(u) => Some(u),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.cache_read_input_tokens, 70);
    assert_eq!(usage.input_tokens, 30); // 100 - 70（miss 隐含在减法中）
}

#[test]
fn cache_creation_input_tokens_not_reported_stays_zero() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"z\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":50,\"completion_tokens\":1}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let usage = events
        .iter()
        .find_map(|e| match e {
            Event::Usage(u) => Some(u),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.cache_creation_input_tokens, 0);
}

#[test]
fn leading_newlines_trimmed_on_first_text() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\\n\\nHello\"}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" World\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let texts: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Text(t) => Some(t.content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(texts[0], "Hello");
    assert_eq!(texts[1], " World");
}

#[test]
fn error_in_response() {
    let mut p = OpenAIParser::new();
    let lines = ["data: {\"error\":{\"message\":\"rate limit exceeded\"}}"];
    let events = collect_lines(&mut p, &lines);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Error(err) if err.message.contains("rate limit")))
    );
}

#[test]
fn whitespace_reasoning_delta_is_preserved_and_empty_tool_meta_ignored() {
    let mut p = OpenAIParser::new();
    let lines = [
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"step\"}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\" \"}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"1\"}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_keep\",\"type\":\"function\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"\",\"function\":{\"name\":\"\",\"arguments\":\"\\\"a.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    let reasoning: String = events
        .iter()
        .filter_map(|e| match e {
            Event::Thinking(t) => Some(t.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, "step 1");
    let call = events
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .expect("tool call must be emitted");
    assert_eq!(call.id, "call_keep");
    assert_eq!(call.name, "Read");
    assert_eq!(call.input_json, serde_json::json!({"path": "a.txt"}));
}

#[test]
fn aggregate_tool_limits_reject_before_emitting_calls() {
    let mut parser = OpenAIParser::new();
    let mut reject = |_: Event| -> Result<()> { panic!("uncommitted tool escaped") };
    let calls: Vec<_> = (0..1025)
        .map(|i| serde_json::json!({"index":i,"function":{"name":"probe","arguments":"{}"}}))
        .collect();
    let frame = serde_json::json!({"choices":[{"delta":{"tool_calls":calls}}]});
    let err = parser
        .process_line(&format!("data: {frame}"), &mut reject)
        .unwrap_err();
    assert!(err.to_string().contains("call limit"));
    let mut parser = OpenAIParser::new();
    let frame = serde_json::json!({"choices":[{"delta":{"function_call":{"arguments":"x".repeat(512 * 1024)}}}]});
    let line = format!("data: {frame}");
    for _ in 0..16 {
        parser.process_line(&line, &mut reject).unwrap();
    }
    let err=parser.process_line(r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"x"}}]}}]}"#,&mut reject).unwrap_err();
    assert!(err.to_string().contains("argument limit"));
}

#[test]
fn handles_explicit_null_fields_split_think_tags_missing_index_and_legacy_function_call() {
    let mut p = OpenAIParser::new();
    let lines = [
        // error: null, null usage fields, reasoning_content: null with reasoning fallback, split <think> tags
        "data: {\"id\":\"c1\",\"error\":null,\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":null,\"reasoning\":\"<thi\"},\"finish_reason\":null}],\"usage\":{\"prompt_tokens\":null,\"completion_tokens\":null}}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"nk>secret</th\"}}]}",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"ink>step\"}}]}",
        // Multiple tool_calls without index must not collide on slot 0
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"id\":\"call_a\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}},{\"id\":\"call_b\",\"function\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"b\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}",
        // Final chunk with cached_tokens: null falling back to prompt_tokens_details.cached_tokens
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":5,\"cached_tokens\":null,\"prompt_tokens_details\":{\"cached_tokens\":60}}}",
        "data: [DONE]",
    ];
    let events = collect_lines(&mut p, &lines);
    assert!(
        !events.iter().any(|e| matches!(e, Event::Error(_))),
        "error:null must not abort stream: {events:?}"
    );
    let thinking: String = events
        .iter()
        .filter_map(|e| match e {
            Event::Thinking(t) => Some(t.content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking, "secretstep");
    let calls: Vec<&crate::protocol::ToolCallEvent> = events
        .iter()
        .filter_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .collect();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert_eq!(calls[0].input_json, serde_json::json!({"path": "a"}));
    assert_eq!(calls[1].input_json, serde_json::json!({"path": "b"}));
    let usage = events
        .iter()
        .find_map(|e| match e {
            Event::Usage(u) => Some(u),
            _ => None,
        })
        .unwrap();
    assert_eq!(usage.cache_read_input_tokens, 60);
    assert_eq!(usage.input_tokens, 40);

    // Legacy function_call: arguments:null is rejected (not {}), empty name does not clobber earlier name
    let mut p2 = OpenAIParser::new();
    let legacy_lines = [
        "data: {\"choices\":[{\"delta\":{\"function_call\":{\"name\":\"Read\",\"arguments\":\"{\\\"path\\\":\\\"x\\\"}\"}},\"finish_reason\":null}]}",
        "data: {\"choices\":[{\"delta\":{\"function_call\":{\"name\":\"\"}},\"finish_reason\":\"function_call\"}]}",
        "data: [DONE]",
    ];
    let events2 = collect_lines(&mut p2, &legacy_lines);
    let call2 = events2
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .unwrap();
    assert_eq!(call2.name, "Read");
    assert!(call2.parse_error.is_none());

    let mut p3 = OpenAIParser::new();
    let legacy_null_lines = [
        "data: {\"choices\":[{\"delta\":{\"function_call\":{\"name\":\"Read\",\"arguments\":null}},\"finish_reason\":\"function_call\"}]}",
        "data: [DONE]",
    ];
    let events3 = collect_lines(&mut p3, &legacy_null_lines);
    let call3 = events3
        .iter()
        .find_map(|e| match e {
            Event::ToolCall(c) => Some(c),
            _ => None,
        })
        .unwrap();
    assert!(call3.parse_error.is_some());
}
#[test]
fn rejects_conflicting_call_identity() {
    for (id, name, conflict) in [("b", "Read", "call id"), ("a", "Write", "name")] {
        let mut parser = OpenAIParser::new();
        for (index, (id, name)) in [("a", "Read"), (id, name)].into_iter().enumerate() {
            let chunk = serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":""}}]}}]});
            let result = parser.process_line(&format!("data: {chunk}"), &mut |_| Ok(()));
            if index == 0 {
                result.unwrap();
            } else {
                let err = result.unwrap_err().to_string();
                assert!(err.contains(conflict), "{err}");
            }
        }
    }
}
