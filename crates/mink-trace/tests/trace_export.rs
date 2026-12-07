use mink::runtime::session::{SubAgentMetadata, TokenUsage};
use mink_trace::{
    LoadOptions, SpanKind, SpanStatus, TimingSource, TraceGraph, load_trace, to_html, to_otlp_json,
    to_perfetto_json,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mink-trace-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[allow(clippy::too_many_arguments)]
fn write_session_json(
    dir: &Path,
    id: &str,
    created_at: &str,
    updated_at: &str,
    title: Option<&str>,
    parent: Option<&str>,
    subagent: Option<SubAgentMetadata>,
) {
    std::fs::create_dir_all(dir).unwrap();
    let mut obj = serde_json::Map::new();
    obj.insert("id".into(), json!(id));
    obj.insert("created_at".into(), json!(created_at));
    obj.insert("updated_at".into(), json!(updated_at));
    obj.insert("cwd".into(), json!("/workspace"));
    if let Some(t) = title {
        obj.insert("title".into(), json!(t));
    }
    if let Some(p) = parent {
        obj.insert("parent".into(), json!(p));
    }
    if let Some(sub) = subagent {
        obj.insert("subagent".into(), serde_json::to_value(sub).unwrap());
    }
    std::fs::write(
        dir.join("session.json"),
        serde_json::to_string_pretty(&Value::Object(obj)).unwrap(),
    )
    .unwrap();
}

fn write_jsonl(path: &Path, rows: &[Value]) {
    let mut text = String::new();
    for row in rows {
        text.push_str(&serde_json::to_string(row).unwrap());
        text.push('\n');
    }
    std::fs::write(path, text).unwrap();
}

fn is_valid_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && s.bytes().any(|b| b != b'0')
}

#[test]
fn end_to_end_recursive_tree_perfetto_and_otlp() {
    let root = temp_dir("recursive-e2e");
    let t0 = 1_764_979_200_000_u64; // 2025-12-06T00:00:00.000Z in ms

    write_session_json(
        &root,
        "root_1",
        "2025-12-06T00:00:00.000Z",
        "2025-12-06T00:00:10.000Z",
        Some("Root Trace Session"),
        None,
        None,
    );

    // Root turn
    write_jsonl(
        &root.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_root_1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:10.000Z",
            "elapsed_ms": 10000,
            "status": "ok",
            "user": "delegate work",
            "assistant": "done",
            "tool_call_count": 5,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 6
        })],
    );

    let big_output = "x".repeat(5000);
    // Concurrent read-only tools (overlapping!), RunCode + PTC, Compact, and SubAgent calls
    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type":"turn_start","model":"deepseek-chat","model_alias":"flash","belief":0.75,"forced_model":null,"ts_ms":t0 + 10}),
            // Two overlapping concurrent Read calls
            json!({"type":"tool_call","name":"Read","id":"call_r1","input":{"path":"a.rs"},"ts_ms":t0 + 1000}),
            json!({"type":"tool_call","name":"Read","id":"call_r2","input":{"path":"b.rs"},"ts_ms":t0 + 1000}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_r1","name":"Read","content":big_output,"status":{"state":"succeeded"},"exit_code":0,"result_kind":"file_read","started_at_ms":t0 + 1000,"duration_ms":300,"ts_ms":t0 + 1600}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_r2","name":"Read","content":"ok-b","status":{"state":"succeeded"},"exit_code":0,"result_kind":"file_read","started_at_ms":t0 + 1100,"duration_ms":400,"ts_ms":t0 + 1600}),
            // RunCode with nested PtcDispatchStart/End
            json!({"type":"tool_call","name":"RunCode","id":"call_ptc","input":{"code":"await tools.Grep()"},"ts_ms":t0 + 1700}),
            json!({"type":"ptc_dispatch_start","parent_tool_use_id":"call_ptc","sub_call_id":"ptc_1","tool_name":"Grep","input":{"pattern":"fn"},"ts_ms":t0 + 1750}),
            json!({"type":"ptc_dispatch_end","parent_tool_use_id":"call_ptc","sub_call_id":"ptc_1","tool_name":"Grep","status":{"state":"succeeded"},"exit_code":null,"duration_ms":120,"summary":"3 hits","result_kind":"search","ts_ms":t0 + 1870}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_ptc","name":"RunCode","content":"ptc done","status":{"state":"succeeded"},"exit_code":0,"result_kind":"command","started_at_ms":t0 + 1700,"duration_ms":250,"ts_ms":t0 + 1950}),
            // Two SubAgent tool calls (fresh + fork)
            json!({"type":"tool_call","name":"SubAgent","id":"call_sub_fresh","input":{"prompt":"inspect d1"},"ts_ms":t0 + 2000}),
            json!({"type":"tool_call","name":"SubAgent","id":"call_sub_fork","input":{"prompt":"fork d1","fork":true},"ts_ms":t0 + 2000}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_sub_fresh","name":"SubAgent","content":"fresh ok","status":{"state":"succeeded"},"exit_code":null,"result_kind":"sub_agent","started_at_ms":t0 + 2100,"duration_ms":4000,"ts_ms":t0 + 6200}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_sub_fork","name":"SubAgent","content":"fork ok","status":{"state":"succeeded"},"exit_code":null,"result_kind":"sub_agent","started_at_ms":t0 + 2150,"duration_ms":1500,"ts_ms":t0 + 6200}),
            // CompactionCheck + Compact inside turn
            json!({"type":"compaction_check","trigger":"auto","pressure_source":"local","local_tokens":1000,"threshold_tokens":800,"projection_generation":1,"ts_ms":t0 + 6300}),
            json!({"type":"compact","version":2,"trigger":"auto","result":"compacted_kept=2","ts_ms":t0 + 6800}),
        ],
    );

    // Depth-1 fresh child (anchored by parent_tool_use_id = call_sub_fresh)
    let sub_fresh = root.join("subagents/sub_fresh");
    write_session_json(
        &sub_fresh,
        "sub_fresh",
        "2025-12-06T00:00:02.100Z",
        "2025-12-06T00:00:06.100Z",
        Some("Sub-agent: fresh-d1"),
        Some("root_1"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "sub_agent".into(),
            mode: "fresh".into(),
            label: Some("fresh-d1".into()),
            depth: 1,
            root_session_id: Some("root_1".into()),
            parent_turn_id: Some("turn_root_1".into()),
            parent_tool_use_id: Some("call_sub_fresh".into()),
            fork_start_seq: None,
        }),
    );
    write_jsonl(
        &sub_fresh.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_root_1",
            "started_at": "2025-12-06T00:00:02.200Z",
            "completed_at": "2025-12-06T00:00:06.000Z",
            "elapsed_ms": 3800,
            "status": "ok",
            "user": "inspect d1",
            "assistant": "d1 ok",
            "tool_call_count": 1,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 4
        })],
    );
    // Child sessions have NO TurnStart/TurnFinal in events.jsonl
    write_jsonl(
        &sub_fresh.join("events.jsonl"),
        &[
            json!({"type":"tool_call","name":"SubAgent","id":"call_d2","input":{"prompt":"d2"},"ts_ms":t0 + 2500}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_d2","name":"SubAgent","content":"d2 ok","status":{"state":"succeeded"},"exit_code":null,"result_kind":"sub_agent","started_at_ms":t0 + 2550,"duration_ms":1200,"ts_ms":t0 + 3800}),
        ],
    );

    // Depth-2 child under sub_fresh
    let sub_d2 = sub_fresh.join("subagents/sub_d2");
    write_session_json(
        &sub_d2,
        "sub_d2",
        "2025-12-06T00:00:02.550Z",
        "2025-12-06T00:00:03.750Z",
        Some("Sub-agent: leaf-d2"),
        Some("sub_fresh"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "sub_agent".into(),
            mode: "fresh".into(),
            label: Some("leaf-d2".into()),
            depth: 2,
            root_session_id: Some("root_1".into()),
            parent_turn_id: Some("turn_root_1".into()),
            parent_tool_use_id: Some("call_d2".into()),
            fork_start_seq: None,
        }),
    );

    // Depth-1 fork child
    let sub_fork = root.join("subagents/sub_fork");
    write_session_json(
        &sub_fork,
        "sub_fork",
        "2025-12-06T00:00:02.150Z",
        "2025-12-06T00:00:03.650Z",
        Some("Sub-agent: fork-d1"),
        Some("root_1"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "sub_agent".into(),
            mode: "fork".into(),
            label: Some("fork-d1".into()),
            depth: 1,
            root_session_id: Some("root_1".into()),
            parent_turn_id: Some("turn_root_1".into()),
            parent_tool_use_id: Some("call_sub_fork".into()),
            fork_start_seq: Some(4),
        }),
    );

    // Depth-1 replan child (no parent_tool_use_id, anchored via parent_turn_id!)
    let sub_replan = root.join("subagents/sub_replan");
    write_session_json(
        &sub_replan,
        "sub_replan",
        "2025-12-06T00:00:07.000Z",
        "2025-12-06T00:00:08.000Z",
        Some("Sub-agent: replan"),
        Some("root_1"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "replan".into(),
            mode: "fresh".into(),
            label: Some("replan".into()),
            depth: 1,
            root_session_id: Some("root_1".into()),
            parent_turn_id: Some("turn_root_1".into()),
            parent_tool_use_id: None,
            fork_start_seq: None,
        }),
    );

    // Root usage.jsonl (shared across tree + 1 compaction + 1 cleaned-up orphan subagent)
    write_jsonl(
        &root.join("usage.jsonl"),
        &[
            json!({
                "version": 1, "billing_turn_id": "turn_root_1", "request_id": "req_root",
                "kind": "agent", "origin_session_id": "root_1", "model": "deepseek-chat",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 100, "cache_read_tokens": 50, "cache_creation_tokens": 50, "output_tokens": 20},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-12-06T00:00:01.000Z", "duration_ms": 800
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_root_1", "request_id": "req_d1",
                "kind": "sub_agent", "origin_session_id": "sub_fresh", "model": "deepseek-chat",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 40, "cache_read_tokens": 10, "cache_creation_tokens": 0, "output_tokens": 10},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-12-06T00:00:05.500Z", "duration_ms": 500
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_root_1", "request_id": "req_d2",
                "kind": "sub_agent", "origin_session_id": "sub_d2", "model": "deepseek-chat",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 30, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 5},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-12-06T00:00:03.500Z", "duration_ms": 400
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_root_1", "request_id": "req_compact",
                "kind": "compaction", "origin_session_id": "root_1", "model": "deepseek-chat",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 20, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 5},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-12-06T00:00:06.800Z", "duration_ms": 450
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_root_1", "request_id": "req_orphan",
                "kind": "sub_agent", "origin_session_id": "sub_cleaned_up", "model": "deepseek-chat",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 10, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 2},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-12-06T00:00:04.000Z", "duration_ms": 100
            }),
        ],
    );

    let graph = load_trace(&root, &LoadOptions::default()).unwrap();
    assert!(is_valid_hex(&graph.trace_id, 32));
    assert!(is_valid_hex(&graph.root_span_id, 16));
    assert_eq!(graph.summary.total_duration_ms, 10_000);

    let span_ids: HashSet<&str> = graph.spans.iter().map(|s| s.span_id.as_str()).collect();
    for span in &graph.spans {
        assert!(is_valid_hex(&span.span_id, 16));
        assert!(span.end_ms >= span.start_ms);
        if let Some(pid) = &span.parent_span_id {
            assert!(span_ids.contains(pid.as_str()), "dangling parent {pid}");
        }
    }

    // Check child anchoring
    let root_turn = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::Turn && s.session_id == "root_1")
        .unwrap();
    let call_fresh = graph
        .spans
        .iter()
        .find(|s| {
            s.kind == SpanKind::ToolCall
                && s.attributes.get("gen_ai.tool.call.id") == Some(&json!("call_sub_fresh"))
        })
        .unwrap();
    let call_d2 = graph
        .spans
        .iter()
        .find(|s| {
            s.kind == SpanKind::ToolCall
                && s.attributes.get("gen_ai.tool.call.id") == Some(&json!("call_d2"))
        })
        .unwrap();
    let span_sub_fresh = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::SubAgent && s.session_id == "sub_fresh")
        .unwrap();
    let span_sub_d2 = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::SubAgent && s.session_id == "sub_d2")
        .unwrap();
    let span_sub_replan = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::SubAgent && s.session_id == "sub_replan")
        .unwrap();

    assert_eq!(
        span_sub_fresh.parent_span_id.as_deref(),
        Some(call_fresh.span_id.as_str())
    );
    assert_eq!(
        span_sub_d2.parent_span_id.as_deref(),
        Some(call_d2.span_id.as_str())
    );
    assert_eq!(
        span_sub_replan.parent_span_id.as_deref(),
        Some(root_turn.span_id.as_str())
    );

    // Check PTC Call mounted under RunCode
    let call_ptc = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::ToolCall && s.name == "RunCode")
        .unwrap();
    let ptc_child = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::PtcCall)
        .unwrap();
    assert_eq!(
        ptc_child.parent_span_id.as_deref(),
        Some(call_ptc.span_id.as_str())
    );

    // Check token accounting: attributed + unattributed == root usage.jsonl
    assert_eq!(
        graph.summary.tokens,
        TokenUsage {
            input_tokens: 190,
            cache_read_tokens: 60,
            cache_creation_tokens: 50,
            output_tokens: 40,
        }
    );
    assert_eq!(
        graph.summary.unattributed_tokens,
        Some(TokenUsage {
            input_tokens: 10,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
            output_tokens: 2,
        })
    );
    // cache_hit_ratio = 60 / (190 + 60 + 50) = 0.2
    let ratio = graph.summary.cache_hit_ratio.unwrap();
    assert!((ratio - 0.2).abs() < 1e-9);

    // Perfetto check: metadata, dynamic sub-lane for overlapping reads, sorted (ts, Reverse(dur)), flow events
    let perfetto_str = to_perfetto_json(&graph).unwrap();
    let perfetto: Value = serde_json::from_str(&perfetto_str).unwrap();
    let trace_events = perfetto["traceEvents"].as_array().unwrap();
    assert!(
        trace_events
            .iter()
            .any(|e| e["ph"] == "M" && e["name"] == "process_name")
    );
    assert!(
        trace_events
            .iter()
            .any(|e| e["ph"] == "M" && e["name"] == "thread_name")
    );
    assert!(
        trace_events.iter().any(|e| e["ph"] == "M"
            && e["name"] == "thread_name"
            && e["args"]["name"] == "Tools #2"),
        "overlapping Read calls must trigger dynamic sub-lane"
    );
    assert!(
        trace_events
            .iter()
            .any(|e| e["ph"] == "s" && e["cat"] == "subagent_flow")
    );
    assert!(
        trace_events
            .iter()
            .any(|e| e["ph"] == "f" && e["bp"] == "e" && e["cat"] == "subagent_flow")
    );

    // Verify relative ts and (ts, Reverse(dur)) order on X events
    let x_events: Vec<(u64, u64)> = trace_events
        .iter()
        .filter(|e| e["ph"] == "X")
        .map(|e| (e["ts"].as_u64().unwrap(), e["dur"].as_u64().unwrap()))
        .collect();
    for pair in x_events.windows(2) {
        assert!(
            pair[0].0 < pair[1].0 || (pair[0].0 == pair[1].0 && pair[0].1 >= pair[1].1),
            "X events out of order: {:?} before {:?}",
            pair[0],
            pair[1]
        );
    }

    // OTLP check
    let otlp_str = to_otlp_json(&graph).unwrap();
    let otlp: Value = serde_json::from_str(&otlp_str).unwrap();
    let otlp_spans = otlp["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert_eq!(otlp_spans.len(), graph.spans.len());
    for sp in otlp_spans {
        assert!(is_valid_hex(sp["traceId"].as_str().unwrap(), 32));
        assert!(is_valid_hex(sp["spanId"].as_str().unwrap(), 16));
        assert!(
            sp["startTimeUnixNano"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .is_ok()
        );
        assert!(
            sp["endTimeUnixNano"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .is_ok()
        );
    }
    let llm_otlp = otlp_spans
        .iter()
        .find(|s| s["kind"] == 3)
        .expect("at least one CLIENT LLM span");
    let llm_attrs = llm_otlp["attributes"].as_array().unwrap();
    assert!(
        llm_attrs
            .iter()
            .any(|a| a["key"] == "gen_ai.usage.input_tokens" && a["value"]["intValue"].is_string())
    );

    // Direct child directory export finds ancestor <root>/usage.jsonl and filters to child subtree
    let child_graph = load_trace(&sub_fresh, &LoadOptions::default()).unwrap();
    assert_eq!(child_graph.root_session_id, "root_1");
    assert_eq!(child_graph.trace_id, graph.trace_id);
    assert_eq!(child_graph.spans[0].session_id, "sub_fresh");
    assert_eq!(child_graph.summary.unattributed_tokens, None);
    assert_eq!(
        child_graph.summary.tokens,
        TokenUsage {
            input_tokens: 70, // req_d1 (40) + req_d2 (30)
            cache_read_tokens: 10,
            cache_creation_tokens: 0,
            output_tokens: 15,
        }
    );

    // --no-subagents counts only root session
    let root_only = load_trace(
        &root,
        &LoadOptions {
            include_subagents: false,
            include_tool_io: true,
        },
    )
    .unwrap();
    assert_eq!(root_only.summary.subagent_count, 0);
    assert_eq!(root_only.summary.unattributed_tokens, None);
    assert_eq!(
        root_only.summary.tokens,
        TokenUsage {
            input_tokens: 120, // req_root (100) + req_compact (20)
            cache_read_tokens: 50,
            cache_creation_tokens: 50,
            output_tokens: 25,
        }
    );
    let read_r1 = root_only
        .spans
        .iter()
        .find(|s| {
            s.kind == SpanKind::ToolCall
                && s.attributes.get("gen_ai.tool.call.id") == Some(&json!("call_r1"))
        })
        .unwrap();
    let bounded_out = read_r1.attributes["mink.tool.output"].as_str().unwrap();
    assert!(bounded_out.len() <= 4096);
    assert!(bounded_out.ends_with("… [truncated]"));

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn legacy_session_degrades_gracefully_with_estimated_timing() {
    let root = temp_dir("legacy");
    write_session_json(
        &root,
        "legacy_root",
        "2025-11-01T00:00:00Z",
        "2025-11-01T00:00:05Z",
        None,
        None,
        None,
    );
    // No turns.jsonl -> backfill from conversation.jsonl (billing_turn_id = "")
    write_jsonl(
        &root.join("conversation.jsonl"),
        &[
            json!({"role": "user", "content": "check legacy"}),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "legacy_c1", "name": "Read", "input": {"path": "x"}},
                ]
            }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "legacy_c1",
                    "content": "ok",
                    "_mink": {"tool_name": "Read", "status": {"state": "succeeded"}}
                }]
            }),
            json!({"role": "assistant", "content": [{"type": "text", "text": "all good"}]}),
        ],
    );
    // No ts_ms in events.jsonl, no duration_ms in ToolResult
    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type": "turn_start", "model": "mock", "model_alias": null, "belief": 0.75, "forced_model": null}),
            json!({"type": "tool_call", "name": "Read", "id": "legacy_c1", "input": {"path": "x"}}),
            json!({"type": "tool_result", "version": 1, "tool_use_id": "legacy_c1", "name": "Read", "content": "ok"}),
            json!({"type": "stop", "reason": "end_turn"}),
        ],
    );
    // Legacy usage.jsonl without duration_ms
    write_jsonl(
        &root.join("usage.jsonl"),
        &[json!({
            "version": 1, "billing_turn_id": "turn-legacy-1", "request_id": "req-1",
            "kind": "agent", "origin_session_id": "legacy_root", "model": "mock",
            "attempt_count": 1, "status": "reported",
            "tokens": {"input_tokens": 50, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 12},
            "cost_nano_cny": 0, "reason": null, "completed_at": "2025-11-01T00:00:04Z"
        })],
    );
    // Legacy child without parent_tool_use_id or parent_turn_id
    let child = root.join("subagents/sub_legacy");
    write_session_json(
        &child,
        "sub_legacy",
        "2025-11-01T00:00:02Z",
        "2025-11-01T00:00:03Z",
        None,
        Some("legacy_root"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "sub_agent".into(),
            mode: "fresh".into(),
            label: None,
            depth: 1,
            root_session_id: Some("legacy_root".into()),
            parent_turn_id: None,
            parent_tool_use_id: None,
            fork_start_seq: None,
        }),
    );

    let graph = load_trace(&root, &LoadOptions::default()).unwrap();
    assert!(graph.summary.estimated_span_count > 0);
    assert_eq!(graph.summary.tokens.input_tokens, 50);
    assert_eq!(graph.summary.tokens.output_tokens, 12);

    let child_span = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::SubAgent)
        .unwrap();
    assert_eq!(
        child_span.parent_span_id.as_deref(),
        Some(graph.root_span_id.as_str())
    );
    assert!(
        graph
            .spans
            .iter()
            .any(|s| s.kind == SpanKind::ToolCall && s.timing_source == TimingSource::Estimated)
    );

    assert!(serde_json::from_str::<Value>(&to_perfetto_json(&graph).unwrap()).is_ok());
    assert!(serde_json::from_str::<Value>(&to_otlp_json(&graph).unwrap()).is_ok());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn multi_turn_ephemeral_child_consumes_usage_at_most_once() {
    let root = temp_dir("ephemeral-multi-turn");
    write_session_json(
        &root,
        "root_eph",
        "2025-12-06T00:00:00.000Z",
        "2025-12-06T00:00:10.000Z",
        None,
        None,
        None,
    );
    let child = root.join("subagents/eph_1");
    write_session_json(
        &child,
        "eph_1",
        "2025-12-06T00:00:01.000Z",
        "2025-12-06T00:00:09.000Z",
        None,
        Some("root_eph"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "goal_review".into(),
            mode: "fresh".into(),
            label: Some("reviewer".into()),
            depth: 1,
            root_session_id: Some("root_eph".into()),
            parent_turn_id: Some("turn_shared".into()),
            parent_tool_use_id: None,
            fork_start_seq: None,
        }),
    );
    // Two child turns sharing the exact same inherited `billing_turn_id`
    write_jsonl(
        &child.join("turns.jsonl"),
        &[
            json!({
                "version": 1, "billing_turn_id": "turn_shared",
                "started_at": "2025-12-06T00:00:01.000Z", "completed_at": "2025-12-06T00:00:04.000Z",
                "elapsed_ms": 3000, "status": "ok", "user": "p1", "assistant": "a1",
                "tool_call_count": 0, "tool_error_count": 0, "start_seq": 0, "end_seq": 2
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_shared",
                "started_at": "2025-12-06T00:00:05.000Z", "completed_at": "2025-12-06T00:00:08.000Z",
                "elapsed_ms": 3000, "status": "failed", "user": "p2", "assistant": "a2",
                "tool_call_count": 0, "tool_error_count": 0, "start_seq": 2, "end_seq": 4
            }),
        ],
    );
    write_jsonl(
        &root.join("usage.jsonl"),
        &[
            json!({
                "version": 1, "billing_turn_id": "turn_shared", "request_id": "req_e1",
                "kind": "sub_agent", "origin_session_id": "eph_1", "model": "mock",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 11, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 3},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-12-06T00:00:03.000Z", "duration_ms": 500
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_shared", "request_id": "req_e2",
                "kind": "sub_agent", "origin_session_id": "eph_1", "model": "mock",
                "attempt_count": 1, "status": "unreported",
                "tokens": null,
                "cost_nano_cny": null, "reason": "request_cancelled", "completed_at": "2025-12-06T00:00:07.000Z", "duration_ms": 200
            }),
        ],
    );

    let graph = load_trace(&root, &LoadOptions::default()).unwrap();
    let child_turns: Vec<_> = graph
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::Turn && s.session_id == "eph_1")
        .collect();
    assert_eq!(child_turns.len(), 2);
    assert_ne!(child_turns[0].span_id, child_turns[1].span_id);
    assert_eq!(child_turns[1].status, SpanStatus::Error);

    let llm_spans: Vec<_> = graph
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::LlmRequest && s.session_id == "eph_1")
        .collect();
    assert_eq!(
        llm_spans.len(),
        2,
        "must not duplicate UsageRecords across turns"
    );
    assert_eq!(
        llm_spans[0].parent_span_id.as_deref(),
        Some(child_turns[0].span_id.as_str())
    );
    assert_eq!(
        llm_spans[1].parent_span_id.as_deref(),
        Some(child_turns[1].span_id.as_str())
    );
    assert_eq!(llm_spans[1].status, SpanStatus::Cancelled);
    assert_eq!(graph.summary.tokens.input_tokens, 11);
    assert_eq!(graph.summary.tokens.output_tokens, 3);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn perfetto_always_orders_container_before_equal_interval_turn() {
    for i in 0..16 {
        let root = temp_dir(&format!("equal-interval-{i}"));
        write_session_json(
            &root,
            &format!("sess_{i}"),
            "2025-12-06T00:00:00.000Z",
            "2025-12-06T00:00:05.000Z",
            None,
            None,
            None,
        );
        write_jsonl(
            &root.join("turns.jsonl"),
            &[json!({
                "version": 1,
                "billing_turn_id": format!("turn_eq_{i}"),
                "started_at": "2025-12-06T00:00:00.000Z",
                "completed_at": "2025-12-06T00:00:05.000Z",
                "elapsed_ms": 5000,
                "status": "ok",
                "user": "hi",
                "assistant": "ok",
                "tool_call_count": 0,
                "tool_error_count": 0,
                "start_seq": 0,
                "end_seq": 2
            })],
        );

        let graph = load_trace(&root, &LoadOptions::default()).unwrap();
        let perfetto: Value = serde_json::from_str(&to_perfetto_json(&graph).unwrap()).unwrap();
        let tid1_cats: Vec<&str> = perfetto["traceEvents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["ph"] == "X" && e["tid"] == 1)
            .map(|e| e["cat"].as_str().unwrap())
            .collect();
        assert_eq!(
            tid1_cats,
            vec!["session", "turn"],
            "session container must always precede equal-interval turn (case {i})"
        );

        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn compaction_usage_is_at_most_once_and_skipped_never_reuses_duration() {
    let root = temp_dir("compaction-at-most-once");
    let t0 = 1_764_979_200_000_u64; // 2025-12-06T00:00:00.000Z

    write_session_json(
        &root,
        "compact_sess",
        "2025-12-06T00:00:00.000Z",
        "2025-12-06T00:00:10.000Z",
        None,
        None,
        None,
    );
    write_jsonl(
        &root.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_c1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:10.000Z",
            "elapsed_ms": 10000,
            "status": "ok",
            "user": "compact",
            "assistant": "done",
            "tool_call_count": 0,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 2
        })],
    );
    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type":"compact","version":2,"trigger":"auto","result":"compacted_kept=2","ts_ms":t0 + 2000}),
            json!({"type":"compact","version":2,"trigger":"auto","result":"skipped: savings too small","ts_ms":t0 + 2500}),
            json!({"type":"compact","version":2,"trigger":"overflow","result":"compacted_kept=1","ts_ms":t0 + 3000}),
        ],
    );
    write_jsonl(
        &root.join("usage.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_c1",
            "request_id": "req_compact_once",
            "kind": "compaction",
            "origin_session_id": "compact_sess",
            "model": "mock",
            "attempt_count": 1,
            "status": "reported",
            "tokens": {"input_tokens": 50, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 10},
            "cost_nano_cny": 0,
            "reason": null,
            "completed_at": "2025-12-06T00:00:02.000Z",
            "duration_ms": 450
        })],
    );

    let graph = load_trace(&root, &LoadOptions::default()).unwrap();
    let compactions: Vec<_> = graph
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::Compaction)
        .collect();
    assert_eq!(compactions.len(), 3);
    assert_eq!(compactions[0].end_ms - compactions[0].start_ms, 450);
    assert_eq!(compactions[1].end_ms - compactions[1].start_ms, 0);
    assert_eq!(compactions[2].end_ms - compactions[2].start_ms, 0);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn legacy_multi_day_session_merges_turn_final_and_reconstructs_real_timeline() {
    let root = temp_dir("legacy-multi-day");
    write_session_json(
        &root,
        "legacy_5d",
        "2025-11-01T00:00:00Z",
        "2025-11-05T00:01:00Z",
        None,
        None,
        None,
    );
    // No turns.jsonl -> 2 backfilled turns in conversation.jsonl (4 days apart)
    write_jsonl(
        &root.join("conversation.jsonl"),
        &[
            json!({"role": "user", "content": "day 1 task"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "day 1 ok"}]}),
            json!({"role": "user", "content": "day 5 task"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "day 5 ok"}]}),
        ],
    );
    // Legacy events.jsonl without ts_ms: 2 TurnFinal matching the 2 conversation turns +
    // 1 extra early-failed TurnFinal that wrote nothing to conversation.jsonl
    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type": "turn_start", "model": "mock", "model_alias": null, "belief": 0.75, "forced_model": null}),
            json!({"type": "turn_final", "billing_turn_id": "turn_day1", "status": "ok", "tool_call_count": 0, "tool_error_count": 0, "elapsed_ms": 15000, "error": null, "usage": {"request_count": 2, "reported_request_count": 2, "unreported_request_count": 0, "attempt_count": 2, "tokens": {"input_tokens": 20, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 4}}}),
            json!({"type": "turn_start", "model": "mock", "model_alias": null, "belief": 0.75, "forced_model": null}),
            json!({"type": "turn_final", "billing_turn_id": "turn_day5", "status": "ok", "tool_call_count": 0, "tool_error_count": 0, "elapsed_ms": 8000, "error": null, "usage": {"request_count": 2, "reported_request_count": 2, "unreported_request_count": 0, "attempt_count": 2, "tokens": {"input_tokens": 30, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 6}}}),
            json!({"type": "turn_start", "model": "mock", "model_alias": null, "belief": 0.75, "forced_model": null}),
            json!({"type": "turn_final", "billing_turn_id": "turn_failed_3", "status": "failed", "tool_call_count": 0, "tool_error_count": 0, "elapsed_ms": 500, "error": "boom", "usage": {"request_count": 0, "reported_request_count": 0, "unreported_request_count": 0, "attempt_count": 0, "tokens": {"input_tokens": 0, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 0}}}),
        ],
    );
    // Legacy usage.jsonl without duration_ms
    write_jsonl(
        &root.join("usage.jsonl"),
        &[
            json!({
                "version": 1, "billing_turn_id": "turn_day1", "request_id": "req_d1_1",
                "kind": "agent", "origin_session_id": "legacy_5d", "model": "mock",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 10, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 2},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-11-01T00:00:05Z"
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_day1", "request_id": "req_d1_2",
                "kind": "agent", "origin_session_id": "legacy_5d", "model": "mock",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 10, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 2},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-11-01T00:00:15Z"
            }),
            // Out-of-turn compaction on Day 3
            json!({
                "version": 1, "billing_turn_id": "operation-compact", "request_id": "req_compact_d3",
                "kind": "compaction", "origin_session_id": "legacy_5d", "model": "mock",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 5, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 1},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-11-03T00:00:00Z"
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_day5", "request_id": "req_d5_1",
                "kind": "agent", "origin_session_id": "legacy_5d", "model": "mock",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 15, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 3},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-11-05T00:00:03Z"
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_day5", "request_id": "req_d5_2",
                "kind": "agent", "origin_session_id": "legacy_5d", "model": "mock",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 15, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 3},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-11-05T00:00:08Z"
            }),
        ],
    );

    let graph = load_trace(&root, &LoadOptions::default()).unwrap();
    let turns: Vec<_> = graph
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::Turn)
        .collect();
    assert_eq!(
        turns.len(),
        3,
        "TurnFinals for backfilled turns must merge in place without duplicating turns"
    );
    assert_eq!(turns[0].billing_turn_id.as_deref(), Some("turn_day1"));
    assert_eq!(turns[0].end_ms - turns[0].start_ms, 15_000);
    assert_eq!(turns[0].timing_source, TimingSource::Estimated);

    assert_eq!(turns[1].billing_turn_id.as_deref(), Some("turn_day5"));
    assert_eq!(turns[1].end_ms - turns[1].start_ms, 8_000);
    assert_eq!(turns[1].timing_source, TimingSource::Estimated);

    // 4-day idle gap remains empty between Day 1 turn and Day 5 turn
    assert!(turns[1].start_ms - turns[0].end_ms > 3 * 86_400_000);

    assert_eq!(turns[2].billing_turn_id.as_deref(), Some("turn_failed_3"));
    assert_eq!(turns[2].status, SpanStatus::Error);
    assert_eq!(turns[2].end_ms - turns[2].start_ms, 500);
    assert!(turns[2].start_ms >= turns[1].end_ms);

    // Check LlmRequests inside turns are sequential & non-overlapping, and out-of-turn compact is 0ms
    let llms: Vec<_> = graph
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::LlmRequest)
        .collect();
    assert_eq!(llms.len(), 5);
    assert_eq!(llms[0].start_ms, turns[0].start_ms);
    assert_eq!(llms[0].end_ms - llms[0].start_ms, 5_000);
    assert_eq!(llms[1].start_ms, llms[0].end_ms);
    assert_eq!(llms[1].end_ms - llms[1].start_ms, 10_000);

    // Out-of-turn Day 3 compaction must NOT stretch from Day 1
    assert_eq!(
        llms[2].billing_turn_id.as_deref(),
        Some("operation-compact")
    );
    assert_eq!(llms[2].end_ms - llms[2].start_ms, 0);

    assert_eq!(llms[3].start_ms, turns[1].start_ms);
    assert_eq!(llms[3].end_ms - llms[3].start_ms, 3_000);
    assert_eq!(llms[4].start_ms, llms[3].end_ms);
    assert_eq!(llms[4].end_ms - llms[4].start_ms, 5_000);

    // Perfetto must NOT spawn overflow LLM #2 / LLM #3 lanes for sequential legacy calls
    let perfetto: Value = serde_json::from_str(&to_perfetto_json(&graph).unwrap()).unwrap();
    let thread_names: Vec<&str> = perfetto["traceEvents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["ph"] == "M" && e["name"] == "thread_name")
        .map(|e| e["args"]["name"].as_str().unwrap())
        .collect();
    assert!(!thread_names.contains(&"LLM #2"), "{thread_names:?}");

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn unmatched_usage_does_not_hijack_trailing_unmatched_turn() {
    let root = temp_dir("unmatched-usage-no-hijack");
    write_session_json(
        &root,
        "sess_181",
        "2025-11-01T00:00:00Z",
        "2025-11-03T00:01:00Z",
        None,
        None,
        None,
    );
    // 2 backfilled turns in conversation.jsonl, but only 1 TurnFinal in events.jsonl
    // -> Turn #2 keeps billing_turn_id = "".
    write_jsonl(
        &root.join("conversation.jsonl"),
        &[
            json!({"role": "user", "content": "turn 1"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "a1"}]}),
            json!({"role": "user", "content": "turn 2"}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "a2"}]}),
        ],
    );
    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type": "turn_start", "model": "mock", "model_alias": null, "belief": 0.75, "forced_model": null}),
            json!({"type": "turn_final", "billing_turn_id": "turn_day3", "status": "ok", "tool_call_count": 0, "tool_error_count": 0, "elapsed_ms": 4000, "error": null, "usage": {"request_count": 1, "reported_request_count": 1, "unreported_request_count": 0, "attempt_count": 1, "tokens": {"input_tokens": 10, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 2}}}),
        ],
    );
    write_jsonl(
        &root.join("usage.jsonl"),
        &[
            // Unmatched Day 1 interrupted request (not in turns/events)
            json!({
                "version": 1, "billing_turn_id": "turn_interrupted_day1", "request_id": "req_orphan_d1",
                "kind": "agent", "origin_session_id": "sess_181", "model": "mock",
                "attempt_count": 1, "status": "unreported",
                "tokens": null,
                "cost_nano_cny": null, "reason": "interrupted", "completed_at": "2025-11-01T00:05:00Z"
            }),
            // Day 3 request matching Turn #1
            json!({
                "version": 1, "billing_turn_id": "turn_day3", "request_id": "req_d3",
                "kind": "agent", "origin_session_id": "sess_181", "model": "mock",
                "attempt_count": 1, "status": "reported",
                "tokens": {"input_tokens": 10, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 2},
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-11-03T00:00:10Z"
            }),
        ],
    );

    let graph = load_trace(&root, &LoadOptions::default()).unwrap();
    let turns: Vec<_> = graph
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::Turn)
        .collect();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0].billing_turn_id.as_deref(), Some("turn_day3"));
    assert_eq!(turns[1].billing_turn_id, None);
    // Turn #2 must NOT be stretched back to Day 1
    assert!(turns[1].start_ms >= turns[0].end_ms);

    let orphan_llm = graph
        .spans
        .iter()
        .find(|s| {
            s.kind == SpanKind::LlmRequest
                && s.billing_turn_id.as_deref() == Some("turn_interrupted_day1")
        })
        .unwrap();
    assert_eq!(
        orphan_llm.parent_span_id.as_deref(),
        Some(graph.root_span_id.as_str())
    );
    assert_eq!(orphan_llm.end_ms - orphan_llm.start_ms, 0);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn html_export_embeds_user_preview_and_recursive_tree_safely() {
    let root = temp_dir("html-export");
    write_session_json(
        &root,
        "html_root",
        "2025-12-06T00:00:00.000Z",
        "2025-12-06T00:00:05.000Z",
        Some("HTML </script> Session"),
        None,
        None,
    );
    let long_prompt = format!("{}   extra\nsecond line", "你".repeat(130));
    write_jsonl(
        &root.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_html_1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:05.000Z",
            "elapsed_ms": 5000,
            "status": "ok",
            "user": long_prompt,
            "assistant": "done",
            "tool_call_count": 1,
            "tool_error_count": 1,
            "start_seq": 0,
            "end_seq": 4
        })],
    );
    let t0 = 1_764_979_200_000_u64;
    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type":"tool_call","name":"Bash","id":"call_err","input":{"command":"false"},"ts_ms":t0 + 500}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_err","name":"Bash","content":"</script><img src=x onerror=alert(1)>","status":{"state":"failed","reason":"process_failed"},"exit_code":1,"result_kind":"command","started_at_ms":t0 + 500,"duration_ms":200,"ts_ms":t0 + 700}),
        ],
    );
    let sub1 = root.join("subagents/sub_1");
    write_session_json(
        &sub1,
        "sub_1",
        "2025-12-06T00:00:01.000Z",
        "2025-12-06T00:00:04.000Z",
        None,
        Some("html_root"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "sub_agent".into(),
            mode: "fresh".into(),
            label: Some("d1".into()),
            depth: 1,
            root_session_id: Some("html_root".into()),
            parent_turn_id: Some("turn_html_1".into()),
            parent_tool_use_id: None,
            fork_start_seq: None,
        }),
    );
    let sub2 = sub1.join("subagents/sub_2");
    write_session_json(
        &sub2,
        "sub_2",
        "2025-12-06T00:00:02.000Z",
        "2025-12-06T00:00:03.000Z",
        None,
        Some("sub_1"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "sub_agent".into(),
            mode: "fresh".into(),
            label: Some("d2".into()),
            depth: 2,
            root_session_id: Some("html_root".into()),
            parent_turn_id: Some("turn_html_1".into()),
            parent_tool_use_id: None,
            fork_start_seq: None,
        }),
    );

    let graph = load_trace(
        &root,
        &LoadOptions {
            include_subagents: true,
            include_tool_io: true,
        },
    )
    .unwrap();
    let turn = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::Turn)
        .unwrap();
    let preview = turn.attributes["mink.turn.user_preview"].as_str().unwrap();
    assert_eq!(preview.chars().count(), 120);
    assert!(preview.ends_with('…'));

    let html = to_html(&graph).unwrap();
    assert!(html.starts_with("<!doctype html>"));
    let marker = r#"<script id="mink-trace-data" type="application/json">"#;
    let start = html.find(marker).unwrap() + marker.len();
    let end = html[start..].find("</script>").unwrap() + start;
    let payload: TraceGraph = serde_json::from_str(&html[start..end]).unwrap();
    assert_eq!(payload.summary.subagent_count, 2);
    assert_eq!(payload.summary.error_count, 1);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn context_projection_spans_link_curator_subagent_preserve_bounds_and_truncate_detail() {
    let root = temp_dir("context_projection");
    let t0 = 1_765_000_200_000u64;
    let long_detail = "细".repeat(3_000); // > 4 KiB UTF-8

    write_session_json(
        &root,
        "proj_root",
        "2025-12-06T00:03:20.000Z",
        "2025-12-06T00:03:25.000Z",
        Some("Projection trace"),
        None,
        None,
    );
    write_jsonl(
        &root.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_proj_1",
            "started_at": "2025-12-06T00:03:20.000Z",
            "completed_at": "2025-12-06T00:03:25.000Z",
            "elapsed_ms": 5000,
            "status": "ok",
            "user": "curate context",
            "assistant": "curated",
            "tool_call_count": 0,
            "tool_error_count": 0,
        })],
    );
    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type":"runtime_turn_started","turn_id":"turn_proj_1","ts_ms":t0}),
            json!({
                "type":"context_projection",
                "trigger":"model_tool",
                "outcome":"committed",
                "view_generation":2,
                "before_tokens":20000,
                "after_tokens":11000,
                "omitted_ranges":[[1,3]],
                "curator_session_id":"curator-1",
                "duration_ms":420,
                "detail": long_detail,
                "ts_ms": t0 + 1500
            }),
            // Without ts_ms and with failed outcome -> Estimated + SpanStatus::Error
            json!({
                "type":"context_projection",
                "trigger":"auto_threshold",
                "outcome":"failed",
                "view_generation":2,
                "before_tokens":25000,
                "after_tokens":25000,
                "detail":"curator error"
            }),
        ],
    );

    let curator_dir = root.join("subagents/curator-1");
    write_session_json(
        &curator_dir,
        "curator-1",
        "2025-12-06T00:03:21.100Z",
        "2025-12-06T00:03:21.480Z",
        Some("Sub-agent: context_curator"),
        Some("proj_root"),
        Some(SubAgentMetadata {
            version: 1,
            origin: "context_curator".into(),
            mode: "fresh".into(),
            label: Some("context_curator".into()),
            depth: 1,
            root_session_id: Some("proj_root".into()),
            parent_turn_id: Some("turn_proj_1".into()),
            parent_tool_use_id: None,
            fork_start_seq: None,
        }),
    );
    write_jsonl(
        &curator_dir.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_proj_1",
            "started_at": "2025-12-06T00:03:21.120Z",
            "completed_at": "2025-12-06T00:03:21.460Z",
            "elapsed_ms": 340,
            "status": "ok",
            "user": "curate",
            "assistant": "<projection-proposal/>",
            "tool_call_count": 0,
            "tool_error_count": 0,
        })],
    );

    let graph1 = load_trace(&root, &LoadOptions::default()).unwrap();
    let graph2 = load_trace(&root, &LoadOptions::default()).unwrap();
    assert_eq!(
        to_perfetto_json(&graph1).unwrap(),
        to_perfetto_json(&graph2).unwrap()
    );
    assert_eq!(
        to_otlp_json(&graph1).unwrap(),
        to_otlp_json(&graph2).unwrap()
    );
    assert_eq!(to_html(&graph1).unwrap(), to_html(&graph2).unwrap());

    let proj_ok = graph1
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::Compaction && s.name == "ContextProjection:model_tool")
        .expect("committed projection span");
    assert_eq!(proj_ok.timing_source, TimingSource::Observed);
    assert_eq!(proj_ok.status, SpanStatus::Ok);
    assert_eq!(proj_ok.attributes["mink.projection.trigger"], "model_tool");
    assert_eq!(proj_ok.attributes["mink.projection.outcome"], "committed");
    assert_eq!(proj_ok.attributes["mink.projection.view_generation"], 2);
    assert_eq!(proj_ok.attributes["mink.projection.before_tokens"], 20000);
    assert_eq!(proj_ok.attributes["mink.projection.after_tokens"], 11000);
    assert_eq!(proj_ok.attributes["mink.projection.omitted_count"], 1);
    assert_eq!(
        proj_ok.attributes["mink.projection.omitted_ranges"],
        "[#1,#3)"
    );
    assert_eq!(
        proj_ok.attributes["mink.projection.curator_session_id"],
        "curator-1"
    );
    let truncated_detail = proj_ok.attributes["mink.projection.detail"]
        .as_str()
        .unwrap();
    assert!(
        truncated_detail.len() <= 4096,
        "len={}",
        truncated_detail.len()
    );

    let curator_span = graph1
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::SubAgent && s.session_id == "curator-1")
        .expect("curator subagent span");
    assert_eq!(
        curator_span.parent_span_id.as_deref(),
        Some(proj_ok.span_id.as_str())
    );
    assert!(proj_ok.start_ms <= curator_span.start_ms);
    assert!(proj_ok.end_ms >= curator_span.end_ms);

    let proj_err = graph1
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::Compaction && s.name == "ContextProjection:auto_threshold")
        .expect("failed projection span");
    assert_eq!(proj_err.timing_source, TimingSource::Estimated);
    assert_eq!(proj_err.status, SpanStatus::Error);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn dangling_ptc_starts_are_deterministic_and_duplicate_tool_ids_stay_unique() {
    let root = temp_dir("ptc-dup-tools");
    let t0 = 1_764_979_200_000_u64;
    write_session_json(
        &root,
        "sess_ptc_dup",
        "2025-12-06T00:00:00.000Z",
        "2025-12-06T00:00:10.000Z",
        None,
        None,
        None,
    );
    write_jsonl(
        &root.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:10.000Z",
            "elapsed_ms": 10000,
            "status": "ok",
            "user": "run",
            "assistant": "done",
            "tool_call_count": 2,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 4
        })],
    );
    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type":"tool_call","id":"dup_call","name":"RunCode","input":{"code":"1"},"ts_ms":t0 + 100}),
            json!({"type":"ptc_dispatch_start","parent_tool_use_id":"dup_call","sub_call_id":"sub_b","tool_name":"Read","input":{},"ts_ms":t0 + 150}),
            json!({"type":"ptc_dispatch_start","parent_tool_use_id":"dup_call","sub_call_id":"sub_a","tool_name":"Grep","input":{},"ts_ms":t0 + 200}),
            json!({"type":"tool_result","version":2,"tool_use_id":"dup_call","name":"RunCode","content":"ok","status":{"state":"succeeded"},"exit_code":0,"result_kind":"command","started_at_ms":t0 + 100,"duration_ms":300,"ts_ms":t0 + 400}),
            json!({"type":"tool_call","id":"dup_call","name":"Read","input":{"file_path":"a"},"ts_ms":t0 + 500}),
            json!({"type":"tool_result","version":2,"tool_use_id":"dup_call","name":"Read","content":"ok","status":{"state":"succeeded"},"exit_code":0,"result_kind":"file_read","started_at_ms":t0 + 500,"duration_ms":100,"ts_ms":t0 + 600}),
        ],
    );

    let g1 = load_trace(&root, &LoadOptions::default()).unwrap();
    let g2 = load_trace(&root, &LoadOptions::default()).unwrap();
    assert_eq!(g1, g2);

    let tool_ids: HashSet<&str> = g1
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::ToolCall)
        .map(|s| s.span_id.as_str())
        .collect();
    assert_eq!(
        tool_ids.len(),
        2,
        "duplicate tool_use_id must yield distinct span_ids"
    );

    let ptc_sub_ids: Vec<&str> = g1
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::PtcCall)
        .map(|s| s.attributes["gen_ai.tool.call.id"].as_str().unwrap())
        .collect();
    assert_eq!(ptc_sub_ids, vec!["sub_a", "sub_b"]);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn zero_and_none_orphan_usage_keeps_unattributed_tokens_none() {
    let root = temp_dir("zero-orphan-usage");
    write_session_json(
        &root,
        "root_zero",
        "2025-12-06T00:00:00.000Z",
        "2025-12-06T00:00:05.000Z",
        None,
        None,
        None,
    );
    write_jsonl(
        &root.join("usage.jsonl"),
        &[
            json!({
                "version": 1, "billing_turn_id": "turn_z1", "request_id": "req_z1",
                "kind": "sub_agent", "origin_session_id": "missing_sub_1", "model": "deepseek-chat",
                "attempt_count": 1, "status": "failed",
                "tokens": null,
                "cost_nano_cny": 0, "reason": "error", "completed_at": "2025-12-06T00:00:01.000Z", "duration_ms": 100
            }),
            json!({
                "version": 1, "billing_turn_id": "turn_z2", "request_id": "req_z2",
                "kind": "sub_agent", "origin_session_id": "missing_sub_2", "model": "deepseek-chat",
                "attempt_count": 1, "status": "reported",
                "tokens": {
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "cache_read_tokens": 0,
                    "cache_creation_tokens": 0
                },
                "cost_nano_cny": 0, "reason": null, "completed_at": "2025-12-06T00:00:02.000Z", "duration_ms": 100
            }),
        ],
    );

    let graph = load_trace(&root, &LoadOptions::default()).unwrap();
    assert_eq!(graph.summary.unattributed_tokens, None);

    // Non-zero orphan cache tokens must surface unattributed_tokens = Some(...)
    write_jsonl(
        &root.join("usage.jsonl"),
        &[json!({
            "version": 1, "billing_turn_id": "turn_z3", "request_id": "req_z3",
            "kind": "sub_agent", "origin_session_id": "missing_sub_3", "model": "deepseek-chat",
            "attempt_count": 1, "status": "reported",
            "tokens": {
                "input_tokens": 0,
                "output_tokens": 0,
                "cache_read_tokens": 5,
                "cache_creation_tokens": 0
            },
            "cost_nano_cny": 0, "reason": null, "completed_at": "2025-12-06T00:00:03.000Z", "duration_ms": 100
        })],
    );
    let graph_with_cache = load_trace(&root, &LoadOptions::default()).unwrap();
    assert_eq!(
        graph_with_cache
            .summary
            .unattributed_tokens
            .map(|t| t.cache_read_tokens),
        Some(5)
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn perfetto_allocates_overlapping_turn_sublanes_and_million_multiplier() {
    let mut tool_attrs = std::collections::BTreeMap::new();
    tool_attrs.insert("mink.big_u64".into(), json!(u64::MAX));
    let mut graph = TraceGraph {
        trace_id: "0123456789abcdef0123456789abcdef".into(),
        root_session_id: "sess_overlap_turns".into(),
        root_span_id: "0123456789abcdef".into(),
        spans: vec![
            mink_trace::TraceSpan {
                span_id: "0123456789abcdef".into(),
                parent_span_id: None,
                session_id: "sess_overlap_turns".into(),
                billing_turn_id: None,
                depth: 0,
                kind: SpanKind::Session,
                name: "root".into(),
                start_ms: 1000,
                end_ms: 5000,
                timing_source: TimingSource::Observed,
                status: SpanStatus::Ok,
                attributes: std::collections::BTreeMap::new(),
            },
            mink_trace::TraceSpan {
                span_id: "1111111111111111".into(),
                parent_span_id: Some("0123456789abcdef".into()),
                session_id: "sess_overlap_turns".into(),
                billing_turn_id: Some("t1".into()),
                depth: 0,
                kind: SpanKind::Turn,
                name: "Turn:t1".into(),
                start_ms: 1000,
                end_ms: 3000,
                timing_source: TimingSource::Observed,
                status: SpanStatus::Ok,
                attributes: std::collections::BTreeMap::new(),
            },
            mink_trace::TraceSpan {
                span_id: "2222222222222222".into(),
                parent_span_id: Some("0123456789abcdef".into()),
                session_id: "sess_overlap_turns".into(),
                billing_turn_id: Some("t2".into()),
                depth: 0,
                kind: SpanKind::Turn,
                name: "Turn:t2".into(),
                start_ms: 1500,
                end_ms: 4000,
                timing_source: TimingSource::Observed,
                status: SpanStatus::Ok,
                attributes: std::collections::BTreeMap::new(),
            },
            mink_trace::TraceSpan {
                span_id: "3333333333333333".into(),
                parent_span_id: Some("1111111111111111".into()),
                session_id: "sess_overlap_turns".into(),
                billing_turn_id: Some("t1".into()),
                depth: 0,
                kind: SpanKind::ToolCall,
                name: "Read".into(),
                start_ms: 1100,
                end_ms: 1400,
                timing_source: TimingSource::Observed,
                status: SpanStatus::Ok,
                attributes: tool_attrs,
            },
        ],
        summary: Default::default(),
    };
    graph.summary.session_count = 1;
    graph.summary.turn_count = 2;
    graph.summary.tool_call_count = 1;

    let perfetto: Value = serde_json::from_str(&to_perfetto_json(&graph).unwrap()).unwrap();
    let events = perfetto["traceEvents"].as_array().unwrap();
    assert!(events.iter().any(|e| e["ph"] == "M"
        && e["name"] == "thread_name"
        && e["tid"] == 1_000_001
        && e["args"]["name"] == "Turns #2"));
    assert!(events.iter().any(|e| e["ph"] == "M"
        && e["name"] == "thread_sort_index"
        && e["tid"] == 3
        && e["args"]["sort_index"] == 3_000_000));

    let otlp: Value = serde_json::from_str(&to_otlp_json(&graph).unwrap()).unwrap();
    let tool_otlp = otlp["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["spanId"] == "3333333333333333")
        .unwrap();
    let big_attr = tool_otlp["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["key"] == "mink.big_u64")
        .unwrap();
    assert_eq!(big_attr["value"]["stringValue"], u64::MAX.to_string());
    assert!(big_attr["value"].get("intValue").is_none());
}

#[test]
fn duplicate_tool_use_id_keeps_ptc_parent_on_original_run_code() {
    let root = temp_dir("dup-tool-use-ptc");
    let t0 = 1_764_979_200_000_u64;

    write_session_json(
        &root,
        "sess_dup_ptc",
        "2025-12-06T00:00:00.000Z",
        "2025-12-06T00:00:10.000Z",
        Some("Duplicate tool_use_id"),
        None,
        None,
    );

    write_jsonl(
        &root.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn_1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:10.000Z",
            "elapsed_ms": 10000,
            "status": "ok",
            "user": "run and read",
            "assistant": "done",
            "tool_call_count": 2,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 4
        })],
    );

    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type":"turn_start","model":"deepseek-chat","model_alias":"flash","belief":0.8,"forced_model":null,"ts_ms":t0 + 10}),
            json!({"type":"tool_call","name":"RunCode","id":"call_dup","input":{"code":"await tools.Grep()"},"ts_ms":t0 + 100}),
            json!({"type":"ptc_dispatch_start","parent_tool_use_id":"call_dup","sub_call_id":"ptc_1","tool_name":"Grep","input":{"pattern":"fn"},"ts_ms":t0 + 120}),
            json!({"type":"ptc_dispatch_end","parent_tool_use_id":"call_dup","sub_call_id":"ptc_1","tool_name":"Grep","status":{"state":"succeeded"},"exit_code":null,"duration_ms":80,"summary":"1 hit","result_kind":"search","ts_ms":t0 + 200}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_dup","name":"RunCode","content":"ok","status":{"state":"succeeded"},"exit_code":0,"result_kind":"command","started_at_ms":t0 + 100,"duration_ms":200,"ts_ms":t0 + 300}),
            json!({"type":"tool_call","name":"Read","id":"call_dup","input":{"path":"a.rs"},"ts_ms":t0 + 5000}),
            json!({"type":"tool_result","version":2,"tool_use_id":"call_dup","name":"Read","content":"file","status":{"state":"succeeded"},"exit_code":0,"result_kind":"file_read","started_at_ms":t0 + 5000,"duration_ms":50,"ts_ms":t0 + 5050}),
        ],
    );

    let graph = load_trace(
        &root,
        &LoadOptions {
            include_subagents: false,
            include_tool_io: false,
        },
    )
    .unwrap();

    let run_code = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::ToolCall && s.name == "RunCode")
        .unwrap();
    let read_span = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::ToolCall && s.name == "Read")
        .unwrap();
    let ptc = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::PtcCall)
        .unwrap();

    assert_ne!(run_code.span_id, read_span.span_id);
    assert_eq!(
        ptc.parent_span_id.as_deref(),
        Some(run_code.span_id.as_str())
    );
    assert_eq!(read_span.start_ms, t0 + 5000);
    assert_eq!(read_span.end_ms, t0 + 5050);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn estimated_ptc_and_llm_spans_never_shift_before_parent_start() {
    let root = temp_dir("estimated-floor");
    let t0 = 1_764_979_200_000_u64;

    write_session_json(
        &root,
        "sess-floor",
        "2025-12-06T00:00:00.000Z",
        "2025-12-06T00:00:05.000Z",
        Some("Floor check"),
        None,
        None,
    );

    write_jsonl(
        &root.join("turns.jsonl"),
        &[json!({
            "version": 1,
            "billing_turn_id": "turn-1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:00.200Z",
            "elapsed_ms": 200,
            "status": "interrupted",
            "user": "check",
            "assistant": "",
            "tool_call_count": 1,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 2
        })],
    );

    write_jsonl(
        &root.join("events.jsonl"),
        &[
            json!({"type":"turn_start","model":"deepseek-chat","model_alias":"flash","belief":0.8,"forced_model":null,"ts_ms":t0}),
            // Interrupted RunCode without ToolResult: p_start == p_end == t0 + 100.
            json!({"type":"tool_call","name":"RunCode","id":"call_1","input":{"code":"await tools.Read()"},"ts_ms":t0 + 100}),
            // Only duration_ms recorded (e.g. 500ms > 0ms parent window): must NOT shift before t0 + 100.
            json!({"type":"ptc_dispatch_end","parent_tool_use_id":"call_1","sub_call_id":"call_1:ptc:1","tool_name":"Read","status":{"state":"succeeded"},"exit_code":null,"duration_ms":500,"summary":"ok","result_kind":"file_read"}),
        ],
    );

    // Usage record without completed_at and duration_ms=500 > 200ms turn window: must NOT shift before turn start.
    write_jsonl(
        &root.join("usage.jsonl"),
        &[json!({
            "version": 1,
            "origin_session_id": "sess-floor",
            "billing_turn_id": "turn-1",
            "request_id": "req_floor",
            "kind": "agent",
            "attempt_count": 1,
            "model": "deepseek-chat",
            "status": "reported",
            "duration_ms": 500,
            "cost_nano_cny": 0,
            "reason": null,
            "completed_at": "",
            "tokens": {
                "input_tokens": 10,
                "cache_read_tokens": 0,
                "cache_creation_tokens": 0,
                "output_tokens": 5
            }
        })],
    );

    let graph = load_trace(
        &root,
        &LoadOptions {
            include_subagents: false,
            include_tool_io: false,
        },
    )
    .unwrap();

    let turn = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::Turn)
        .unwrap();
    let ptc = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::PtcCall)
        .unwrap();
    let llm = graph
        .spans
        .iter()
        .find(|s| s.kind == SpanKind::LlmRequest)
        .unwrap();

    assert!(
        ptc.start_ms >= t0 + 100,
        "PTC span {} must not precede RunCode start {}",
        ptc.start_ms,
        t0 + 100
    );
    assert!(
        llm.start_ms >= t0,
        "LLM span {} must not precede Turn start {t0}",
        llm.start_ms
    );
    assert_eq!(turn.start_ms, t0);

    let _ = std::fs::remove_dir_all(root);
}
