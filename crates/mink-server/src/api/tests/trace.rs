use super::*;

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

/// 2025-12-06T00:00:00.000Z in milliseconds; the fixture's whole timeline hangs off it.
const T0: u64 = 1_764_979_200_000;

fn write_jsonl(path: &std::path::Path, rows: &[serde_json::Value]) {
    let mut text = String::new();
    for row in rows {
        text.push_str(&row.to_string());
        text.push('\n');
    }
    std::fs::write(path, text).unwrap();
}

/// One turn with a tool call, one LLM usage record and a committed projection.
fn seed_trace_session(dir: &std::path::Path) {
    write_jsonl(
        &dir.join("turns.jsonl"),
        &[serde_json::json!({
            "version": 1,
            "billing_turn_id": "turn_1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:10.000Z",
            "elapsed_ms": 10_000,
            "status": "ok",
            "user": "重新尝试下选择投影工具",
            "assistant": "done",
            "tool_call_count": 1,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 3
        })],
    );
    write_jsonl(
        &dir.join("events.jsonl"),
        &[
            serde_json::json!({"type":"turn_start","model":"deepseek-chat","ts_ms": T0 + 10}),
            serde_json::json!({"type":"tool_call","name":"Read","id":"call_1","input":{"path":"a.rs"},"ts_ms": T0 + 1000}),
            serde_json::json!({"type":"tool_result","version":2,"tool_use_id":"call_1","name":"Read","content":"ok","status":{"state":"succeeded"},"exit_code":0,"result_kind":"file_read","started_at_ms": T0 + 1000,"duration_ms":300,"ts_ms": T0 + 1300}),
            serde_json::json!({"type":"context_projection","trigger":"model_tool","outcome":"committed","view_generation":1,"before_tokens":20000,"after_tokens":2200,"omitted_ranges":[[1,3]],"curator_session_id":"curator-1","duration_ms":420,"ts_ms": T0 + 1500}),
        ],
    );
    write_jsonl(
        &dir.join("usage.jsonl"),
        &[serde_json::json!({
            "version": 1,
            "billing_turn_id": "turn_1",
            "request_id": "req_1",
            "kind": "agent",
            "origin_session_id": "test-session",
            "model": "deepseek-chat",
            "attempt_count": 1,
            "status": "reported",
            "tokens": {"input_tokens": 100, "cache_read_tokens": 900, "cache_creation_tokens": 0, "output_tokens": 20},
            "cost_nano_cny": 0,
            "reason": null,
            "completed_at": "2025-12-06T00:00:01.000Z",
            "duration_ms": 800
        })],
    );
}

/// Every file under `dir`, with its length and a content hash: a read-only
/// endpoint must leave this list byte-identical.
fn directory_fingerprint(dir: &std::path::Path) -> Vec<(String, u64, u64)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let bytes = std::fs::read(&path).unwrap();
            let mut hasher = DefaultHasher::new();
            bytes.hash(&mut hasher);
            out.push((
                path.strip_prefix(dir).unwrap().display().to_string(),
                bytes.len() as u64,
                hasher.finish(),
            ));
        }
    }
    out.sort();
    out
}

#[tokio::test]
pub(super) async fn trace_json_reports_turns_spans_and_summary() {
    let (app, dir) = test_router_with_session_dir();
    seed_trace_session(&dir);
    let (status, body) = req(&app, Method::GET, "/api/sessions/test-session/trace").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert_eq!(data["session_id"], "test-session");

    let summary = &data["summary"];
    assert_eq!(summary["llm_calls"], 1, "{summary}");
    assert_eq!(summary["tool_calls"], 1, "{summary}");
    assert_eq!(summary["input_tokens"], 100, "{summary}");
    assert_eq!(summary["cache_read_tokens"], 900, "{summary}");
    assert_eq!(summary["cache_creation_tokens"], 0, "{summary}");
    assert_eq!(summary["output_tokens"], 20, "{summary}");
    // read / (input + read + creation) = 900 / 1000
    let rate = summary["cache_hit_rate"].as_f64().expect("cache hit rate");
    assert!((rate - 0.9).abs() < 1e-9, "{rate}");

    let turns = data["turns"].as_array().expect("turns");
    assert_eq!(turns.len(), 1, "{data}");
    let turn = &turns[0];
    assert_eq!(turn["turn_index"], 1, "{turn}");
    assert_eq!(turn["prompt_preview"], "重新尝试下选择投影工具", "{turn}");
    assert_eq!(turn["duration_ms"], 10_000, "{turn}");
    // (2200 - 20000) / 20000 * 100
    let delta = turn["projection_delta_pct"]
        .as_f64()
        .expect("projection delta");
    assert!((delta + 89.0).abs() < 1e-6, "{delta}");

    let spans = turn["spans"].as_array().expect("spans");
    assert!(
        spans
            .iter()
            .any(|span| span["kind"] == "tool_call" && span["label"] == "Read"),
        "{spans:?}"
    );
    assert!(
        spans
            .iter()
            .any(|span| span["kind"] == "llm_request" && span["label"] == "LLM:deepseek-chat"),
        "{spans:?}"
    );
    assert!(
        spans
            .iter()
            .any(|span| span["label"] == "ContextProjection:model_tool"),
        "{spans:?}"
    );
    for span in spans {
        let start = span["start_pct"].as_f64().expect("start_pct");
        let width = span["width_pct"].as_f64().expect("width_pct");
        assert!((0.0..=100.0).contains(&start), "{span}");
        assert!((0.0..=100.0).contains(&width), "{span}");
        assert!(
            span["id"].as_str().is_some_and(|id| !id.is_empty()),
            "{span}"
        );
        assert!(span["timing_source"].as_str().is_some(), "{span}");
        assert!(span["status"].as_str().is_some(), "{span}");
    }

    // Tool input/output never reaches the web payload.
    let raw = body.to_string();
    assert!(!raw.contains("mink.tool.input"), "{raw}");
    assert!(!raw.contains("mink.tool.output"), "{raw}");
}

#[tokio::test]
pub(super) async fn trace_html_is_a_self_contained_attachment() {
    let (app, dir) = test_router_with_session_dir();
    seed_trace_session(&dir);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/sessions/test-session/trace?format=html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(
        headers.get("content-type").unwrap(),
        "text/html; charset=utf-8"
    );
    let disposition = headers
        .get("content-disposition")
        .expect("content-disposition")
        .to_str()
        .unwrap()
        .to_string();
    assert!(disposition.contains("attachment"), "{disposition}");
    assert!(
        disposition.contains("session-test-session-trace.html"),
        "{disposition}"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let html = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(html.contains("<html"), "{}", &html[..html.len().min(200)]);
    assert!(!html.contains("src=\"http"), "external script in report");
    assert!(!html.contains("href=\"http"), "external link in report");
}

#[tokio::test]
pub(super) async fn trace_of_a_session_without_history_is_empty_not_an_error() {
    let (app, dir) = test_router_with_session_dir();
    // A session that was opened and never sent anything: no turns, no events,
    // no usage and no conversation rows.
    std::fs::remove_file(dir.join("conversation.jsonl")).unwrap();
    let (status, body) = req(&app, Method::GET, "/api/sessions/test-session/trace").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["session_id"], "test-session");
    assert_eq!(body["data"]["turns"].as_array().unwrap().len(), 0, "{body}");
    assert_eq!(body["data"]["summary"]["llm_calls"], 0, "{body}");
    assert_eq!(body["data"]["summary"]["tool_calls"], 0, "{body}");
    assert!(
        body["data"]["summary"]["cache_hit_rate"].is_null(),
        "{body}"
    );
}

#[tokio::test]
pub(super) async fn trace_falls_back_to_the_conversation_history_of_a_legacy_session() {
    // No `turns.jsonl`: the turns still exist in `conversation.jsonl`, so the
    // trace reports them instead of an empty list.
    let (app, _dir) = test_router_with_session_dir();
    let (status, body) = req(&app, Method::GET, "/api/sessions/test-session/trace").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let turns = body["data"]["turns"].as_array().expect("turns");
    assert_eq!(turns.len(), 2, "{body}");
    assert_eq!(turns[0]["turn_index"], 1, "{body}");
    assert_eq!(turns[0]["prompt_preview"], "one", "{body}");
    assert_eq!(turns[1]["turn_index"], 2, "{body}");
    assert_eq!(turns[1]["prompt_preview"], "three", "{body}");
}

#[tokio::test]
pub(super) async fn trace_load_failure_reports_a_sanitized_summary() {
    let (app, dir) = test_router_with_session_dir();
    // Invalid UTF-8 makes the turn projection unreadable after the session
    // directory itself resolves, so the trace load fails with a real error.
    std::fs::write(dir.join("turns.jsonl"), [0xffu8, 0xfe, b'\n']).unwrap();

    let (status, body) = req(&app, Method::GET, "/api/sessions/test-session/trace").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("failed to load session trace"),
        "{message}"
    );
    assert!(message.contains("turns.jsonl"), "{message}");
    assert!(message.contains("not valid UTF-8"), "{message}");
    assert!(
        !message.contains(&dir.display().to_string()),
        "absolute session directory leaked: {message}"
    );
}

#[tokio::test]
pub(super) async fn trace_rejects_an_unknown_format_and_an_unknown_session() {
    let (app, _dir) = test_router_with_session_dir();
    let (status, body) = req(
        &app,
        Method::GET,
        "/api/sessions/test-session/trace?format=pdf",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = req(&app, Method::GET, "/api/sessions/nope/trace").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // A session id that does not exist under the named project must not resolve
    // through another project's directory.
    let (status, body) = req(
        &app,
        Method::GET,
        "/api/sessions/test-session/trace?project=other",
    )
    .await;
    assert!(
        matches!(status, StatusCode::NOT_FOUND | StatusCode::CONFLICT),
        "{status}: {body}"
    );
}

#[tokio::test]
pub(super) async fn trace_reads_the_session_directory_without_writing_it() {
    let (app, dir) = test_router_with_session_dir();
    seed_trace_session(&dir);
    let before = directory_fingerprint(&dir);
    let (status, _) = req(&app, Method::GET, "/api/sessions/test-session/trace").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = req(
        &app,
        Method::GET,
        "/api/sessions/test-session/trace?format=html",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before, directory_fingerprint(&dir));

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/sessions/test-session/trace?format=html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(
        resp.headers().contains_key("content-security-policy"),
        "HTML trace response must carry Content-Security-Policy"
    );
}

#[tokio::test]
pub(super) async fn trace_json_preserves_dfs_tree_order_and_isolates_subagent_projections() {
    let (app, dir) = test_router_with_session_dir();
    std::fs::write(
        dir.join("turns.jsonl"),
        serde_json::json!({
            "version": 1,
            "billing_turn_id": "turn-1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:10.000Z",
            "elapsed_ms": 10_000,
            "status": "ok",
            "user": "run ptc",
            "assistant": "done",
            "tool_call_count": 2,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 2
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("events.jsonl"),
        [
            serde_json::json!({"type":"turn_start","model":"deepseek-chat","belief":0.8,"ts_ms": T0 + 10}).to_string(),
            // Equal start_ms for RunCode, PtcCall, and SubAgent: RunCode must precede its child PtcCall.
            serde_json::json!({"type":"tool_call","name":"RunCode","id":"zz_run_code","input":{},"ts_ms": T0 + 100}).to_string(),
            serde_json::json!({"type":"ptc_dispatch_start","parent_tool_use_id":"zz_run_code","sub_call_id":"aa_ptc","tool_name":"Read","input":{},"ts_ms": T0 + 100}).to_string(),
            serde_json::json!({"type":"ptc_dispatch_end","parent_tool_use_id":"zz_run_code","sub_call_id":"aa_ptc","tool_name":"Read","status":{"state":"succeeded"},"duration_ms":20,"ts_ms": T0 + 120}).to_string(),
            serde_json::json!({"type":"tool_result","version":2,"tool_use_id":"zz_run_code","name":"RunCode","content":"ok","status":{"state":"succeeded"},"started_at_ms": T0 + 100,"duration_ms":50,"ts_ms": T0 + 150}).to_string(),
            serde_json::json!({"type":"context_projection","trigger":"model_tool","outcome":"committed","view_generation":1,"before_tokens":10_000,"after_tokens":5_000,"omitted_ranges":[[0,1]],"ts_ms": T0 + 200}).to_string(),
            serde_json::json!({"type":"tool_call","name":"SubAgent","id":"call_sub","input":{},"ts_ms": T0 + 300}).to_string(),
            serde_json::json!({"type":"tool_result","version":2,"tool_use_id":"call_sub","name":"SubAgent","content":"done","status":{"state":"succeeded"},"started_at_ms": T0 + 300,"duration_ms":500,"ts_ms": T0 + 800}).to_string(),
        ]
        .join("\n")
            + "\n",
    )
    .unwrap();

    // Child subagent with its own higher-generation committed projection.
    let sub_dir = dir.join("subagents").join("sub-1");
    std::fs::create_dir_all(&sub_dir).unwrap();
    std::fs::write(
        sub_dir.join("session.json"),
        serde_json::json!({
            "version": 1,
            "id": "sub-1",
            "cwd": "/tmp/ws",
            "created_at": "2025-12-06T00:00:00.350Z",
            "updated_at": "2025-12-06T00:00:00.750Z",
            "subagent": {
                "version": 1,
                "origin": "sub_agent",
                "mode": "fresh",
                "depth": 1,
                "root_session_id": "test-session",
                "parent_turn_id": "turn-1",
                "parent_tool_use_id": "call_sub"
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        sub_dir.join("events.jsonl"),
        serde_json::json!({
            "type": "context_projection",
            "trigger": "model_tool",
            "outcome": "committed",
            "view_generation": 9,
            "before_tokens": 1_000,
            "after_tokens": 100,
            "omitted_ranges": [[0, 1]],
            "ts_ms": T0 + 400
        })
        .to_string()
            + "\n",
    )
    .unwrap();

    let (status, body) = req(&app, Method::GET, "/api/sessions/test-session/trace").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let turn = &body["data"]["turns"][0];
    // Root turn projection (gen=1, -50%) must NOT be overwritten by subagent (gen=9, -90%).
    assert_eq!(turn["projection_generation"], 1, "{turn}");
    let delta = turn["projection_delta_pct"].as_f64().unwrap();
    assert!((delta + 50.0).abs() < 1e-6, "{delta}");

    let spans = turn["spans"].as_array().unwrap();
    let run_pos = spans
        .iter()
        .position(|s| s["kind"] == "tool_call" && s["label"] == "RunCode")
        .unwrap();
    let ptc_pos = spans.iter().position(|s| s["kind"] == "ptc_call").unwrap();
    assert!(
        run_pos < ptc_pos,
        "parent RunCode must precede nested PtcCall even with equal start_ms: {spans:?}"
    );
    assert_eq!(spans[run_pos]["depth"], 0);
    assert_eq!(spans[ptc_pos]["depth"], 1);
}

#[tokio::test]
async fn trace_payload_includes_session_spans_and_html_export_redacts_non_allowlisted_attrs() {
    let (app, sdir) = test_router_with_session_dir();
    std::fs::write(
        sdir.join("turns.jsonl"),
        serde_json::json!({
            "version": 1,
            "billing_turn_id": "turn-1",
            "started_at": "2025-12-06T00:00:00.000Z",
            "completed_at": "2025-12-06T00:00:10.000Z",
            "elapsed_ms": 10_000,
            "status": "ok",
            "user": "hi",
            "assistant": "ok",
            "tool_call_count": 1,
            "tool_error_count": 0,
            "start_seq": 0,
            "end_seq": 3
        })
        .to_string()
            + "\n",
    )
    .unwrap();
    std::fs::write(
        sdir.join("events.jsonl"),
        [
            serde_json::json!({
                "type": "tool_call",
                "id": "c1",
                "name": "Bash",
                "input": {"cmd": "echo SECRET_TOKEN_XYZ"},
                "ts_ms": T0 + 100
            }),
            serde_json::json!({
                "type": "tool_result",
                "tool_use_id": "c1",
                "name": "Bash",
                "content": "SECRET_TOKEN_XYZ",
                "status": "succeeded",
                "duration_ms": 50,
                "ts_ms": T0 + 150
            }),
            serde_json::json!({
                "type": "compact",
                "version": 2,
                "trigger": "manual",
                "result": "manual_compact_detail",
                "ts_ms": T0 + 5_000
            }),
        ]
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join("\n")
            + "\n",
    )
    .unwrap();

    let (status, body) = req(&app, Method::GET, "/api/sessions/test-session/trace").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["summary"]["compactions"], 1);
    let session_spans = body["data"]["session_spans"].as_array().unwrap();
    assert_eq!(session_spans.len(), 1, "{session_spans:?}");
    assert_eq!(session_spans[0]["kind"], "compaction");
    assert!(session_spans[0]["meta"]["projection_trigger"].is_null());

    let html_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/test-session/trace?format=html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    let html_bytes = axum::body::to_bytes(html_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8(html_bytes.to_vec()).unwrap();
    assert!(!html.contains("SECRET_TOKEN_XYZ"));
    assert!(!html.contains("manual_compact_detail"));
}
