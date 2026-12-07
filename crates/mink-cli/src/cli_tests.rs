//! CLI broker tests for control-operation output (audit F4).
//!
//! These tests exercise the CLI adaptation layer (not core): the broker must
//! surface `CompactOutcome`, model-switch success, the resolved model label /
//! title snapshot, and errors exactly once, even though core renders those
//! through an event emitter that has no current turn during control
//! operations.

use super::*;
use mink::runtime::ui::StatsSnapshot;

#[derive(Default)]
struct RecordingDisplay {
    infos: std::sync::Mutex<Vec<String>>,
    errors: std::sync::Mutex<Vec<String>>,
    titles: std::sync::Mutex<Vec<(String, StatsSnapshot)>>,
}

impl RecordingDisplay {
    fn infos(&self) -> Vec<String> {
        self.infos.lock().unwrap().clone()
    }
    fn errors(&self) -> Vec<String> {
        self.errors.lock().unwrap().clone()
    }
    fn titles(&self) -> Vec<(String, StatsSnapshot)> {
        self.titles.lock().unwrap().clone()
    }
}

impl Display for RecordingDisplay {
    fn render_thinking(&self, _content: &str) {}
    fn render_text(&self, _content: &str) {}
    fn render_tool_call(&self, _call: &ToolCallDisplay<'_>) {}
    fn render_tool_result(&self, _result: &PresentedToolResultDisplay<'_>) {}
    fn render_stop(&self, _reason: &str) {}
    fn render_signal(&self, _signal_kind: &str, _severity: f64, _message: &str) {}
    fn render_error(&self, message: &str) {
        self.errors.lock().unwrap().push(message.to_string());
    }
    fn render_retry(&self) {}
    fn render_info(&self, msg: &str) {
        self.infos.lock().unwrap().push(msg.to_string());
    }
    fn render_title_update(&self, model: &str, stats: &StatsSnapshot) {
        self.titles
            .lock()
            .unwrap()
            .push((model.to_string(), stats.clone()));
    }
    fn render_sub_agent_status(
        &self,
        _session_id: &str,
        _status: &str,
        _in_tokens: u64,
        _out_tokens: u64,
    ) {
    }
    fn render_sub_agent_output(
        &self,
        _session_id: &str,
        _status: &str,
        _thinking: &str,
        _text: &str,
        _in_tokens: u64,
        _out_tokens: u64,
    ) {
    }
    fn render_prompt(&self) {}
    fn render_clear_line(&self) {}
}

/// Control tests never enter a turn, so the stub only needs to satisfy the
/// trait; an accidental call fails fast instead of hanging.
struct StubBackend;

impl mink::runtime::llm::LlmBackend for StubBackend {
    fn name(&self) -> &str {
        "cli-control-stub"
    }

    fn stream<'life0, 'async_trait>(
        &'life0 self,
        _request: mink::runtime::llm::LlmRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = anyhow::Result<mink::runtime::llm::LlmResponseStream>>
                + Send
                + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(std::future::ready(Err(anyhow::anyhow!(
            "stub backend must not be called in control tests"
        ))))
    }
}

fn unique_dir(name: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "mink-cli-broker-{name}-{}-{nanos}",
        std::process::id()
    ))
}

async fn start_test_runtime(name: &str) -> (AgentRuntime, std::path::PathBuf) {
    let base = unique_dir(name);
    let home = base.join("home");
    let cwd = base.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let options = AgentOptions::new(home, cwd)
        .with_llm_backend(std::sync::Arc::new(StubBackend))
        .with_model_alias("flash", "deepseek-v4-flash")
        .with_api_key("test-key")
        .with_base_url("https://example.invalid/v1");
    let runtime = AgentRuntime::start(options).await.unwrap();
    (runtime, base)
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    for _ in 0..300 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition was not reached within the test timeout");
}

#[cfg(feature = "tui")]
#[tokio::test]
async fn tui_launcher_outcome_matrix() {
    // Success must not be reported as a failure; failure must carry context.
    launch_tui_with(async { Ok(()) })
        .await
        .expect("launcher success must stay Ok");
    let error = launch_tui_with(async { anyhow::bail!("terminal init failed") })
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("TUI error: terminal init failed"),
        "{error}"
    );
}

#[tokio::test]
async fn finish_turn_still_runs_shutdown_after_failure() {
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_flag = flag.clone();
    let result = finish_turn(
        Err(anyhow::anyhow!("TUI error: terminal init failed")),
        async move {
            shutdown_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        },
    )
    .await;
    assert!(
        flag.load(std::sync::atomic::Ordering::SeqCst),
        "shutdown must run even when the turn/TUI failed"
    );
    assert!(result.is_err());
}

#[test]
fn combine_reports_primary_and_cleanup_failures() {
    // Both failed: the primary error and the cleanup failure are both kept.
    let error = combine_turn_and_shutdown(
        Err(anyhow::anyhow!("turn failed")),
        Err(crate::runtime::RuntimeError::Command("flush failed".into())),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("turn failed"), "{message}");
    assert!(
        message.contains("cleanup also failed: runtime command failed: flush failed"),
        "{message}"
    );

    // Primary failure with successful cleanup stays primary.
    let error = combine_turn_and_shutdown(Err(anyhow::anyhow!("turn failed")), Ok(())).unwrap_err();
    assert!(error.to_string().contains("turn failed"), "{error}");

    // Cleanup failure without a primary failure is still reported.
    let error =
        combine_turn_and_shutdown(Ok(()), Err(crate::runtime::RuntimeError::ShutdownTimeout))
            .unwrap_err();
    assert!(error.to_string().contains("shutdown timed out"), "{error}");

    combine_turn_and_shutdown(Ok(()), Ok(())).unwrap();
}

#[test]
fn tui_and_stream_json_output_are_mutually_exclusive() {
    use crate::config::OutputFormat;

    assert!(
        super::tui_stream_conflict(true, false, OutputFormat::StreamJson).is_some(),
        "--tui --print must be rejected"
    );
    assert!(
        super::tui_stream_conflict(true, true, OutputFormat::Human).is_some(),
        "--tui --agent-jsonl must be rejected"
    );
    assert!(super::tui_stream_conflict(true, false, OutputFormat::Human).is_none());
    assert!(super::tui_stream_conflict(false, false, OutputFormat::StreamJson).is_none());
}

#[tokio::test]
async fn broker_renders_compact_skip_once() {
    let (runtime, base) = start_test_runtime("compact-skip").await;
    let recording = std::sync::Arc::new(RecordingDisplay::default());
    let cmd_tx = start_runtime_broker(runtime.handle(), None, recording.clone());

    cmd_tx.send(RuntimeCmd::Compact).unwrap();
    wait_until(|| {
        recording
            .infos()
            .iter()
            .any(|message| message.contains("Compaction skipped"))
    })
    .await;

    let skipped = recording
        .infos()
        .iter()
        .filter(|message| message.starts_with("Compaction skipped"))
        .count();
    assert_eq!(skipped, 1, "{:?}", recording.infos());

    runtime.shutdown().await.unwrap();
    let _ = tokio::fs::remove_dir_all(base).await;
}

#[tokio::test]
async fn broker_renders_set_model_success_label_and_title_once() {
    let (runtime, base) = start_test_runtime("set-model").await;
    let recording = std::sync::Arc::new(RecordingDisplay::default());
    let cmd_tx = start_runtime_broker(runtime.handle(), None, recording.clone());

    cmd_tx
        .send(RuntimeCmd::SetModel("flash".to_string()))
        .unwrap();
    wait_until(|| {
        recording
            .infos()
            .iter()
            .any(|message| message.contains("Switched to flash model"))
    })
    .await;

    let switched = recording
        .infos()
        .iter()
        .filter(|message| message.contains("Switched to flash model"))
        .count();
    assert_eq!(switched, 1, "{:?}", recording.infos());
    let titles = recording.titles();
    assert_eq!(titles.len(), 1, "{titles:?}");
    assert_eq!(titles[0].0, "flash");

    runtime.shutdown().await.unwrap();
    let _ = tokio::fs::remove_dir_all(base).await;
}

#[tokio::test]
async fn broker_renders_set_model_error_once() {
    let (runtime, base) = start_test_runtime("set-model-error").await;
    let recording = std::sync::Arc::new(RecordingDisplay::default());
    let cmd_tx = start_runtime_broker(runtime.handle(), None, recording.clone());

    cmd_tx.send(RuntimeCmd::SetModel(String::new())).unwrap();
    wait_until(|| {
        recording
            .errors()
            .iter()
            .any(|message| message.contains("must not be empty"))
    })
    .await;

    let errors = recording
        .errors()
        .iter()
        .filter(|message| message.contains("must not be empty"))
        .count();
    assert_eq!(errors, 1, "{:?}", recording.errors());

    runtime.shutdown().await.unwrap();
    let _ = tokio::fs::remove_dir_all(base).await;
}

#[tokio::test]
async fn broker_handles_non_create_goal_command_without_blocking_interrupt() {
    let (runtime, base) = start_test_runtime("broker-goal-nonblocking").await;
    let goals =
        mink_goal::GoalEngine::attach(runtime.handle(), mink_goal::GoalPlugin::new()).unwrap();
    let recording = std::sync::Arc::new(RecordingDisplay::default());
    let cmd_tx = start_runtime_broker(runtime.handle(), Some(goals), recording.clone());

    cmd_tx
        .send(RuntimeCmd::Goal(crate::local::GoalCommand::Status))
        .unwrap();
    cmd_tx.send(RuntimeCmd::Interrupt).unwrap();
    wait_until(|| {
        recording
            .infos()
            .iter()
            .any(|message| message.contains("No goal."))
    })
    .await;
    cmd_tx.send(RuntimeCmd::Exit).unwrap();

    runtime.shutdown().await.unwrap();
    let _ = tokio::fs::remove_dir_all(base).await;
}

/// Goal boundary rows decode into typed signals from the structured payload
/// alone; a guidance row or a plain user turn produces none.
#[cfg(feature = "tui")]
#[test]
fn goal_boundary_rows_decode_to_typed_signals() {
    let start = serde_json::json!({
        "role": "user",
        "content": "<current-goal>\nGoal ID: goal-1\n</current-goal>",
        "_mink": {
            "internal": true,
            "source": "goal_continuation",
            "goal_message": {
                "kind": "start",
                "goal_id": "goal-1",
                "contract_revision": 2,
                "iteration": 1,
                "objective": "ship the parser",
                "acceptance_criteria": ["a"],
                "constraints": [],
                "prior_decision": null
            }
        }
    });
    match goal_boundary_signal(&start) {
        Some(crate::tui::TuiSignal::GoalCard(message)) => {
            assert_eq!(message.goal_id, "goal-1");
            assert_eq!(message.kind, mink_goal::GoalMessageKind::Start);
            assert_eq!(message.objective, "ship the parser");
        }
        other => panic!("expected a goal card, got {other:?}"),
    }

    let ended = serde_json::json!({
        "_mink": { "internal": true, "goal_id": "goal-1", "goal_revision": 9, "goal_state_kind": "ended" }
    });
    match goal_boundary_signal(&ended) {
        Some(crate::tui::TuiSignal::GoalEnded { goal_id, revision }) => {
            assert_eq!(goal_id, "goal-1");
            assert_eq!(revision, 9);
        }
        other => panic!("expected goal ended, got {other:?}"),
    }

    assert!(goal_boundary_signal(&serde_json::json!({"_mink":{"guidance":true}})).is_none());
    assert!(goal_boundary_signal(&serde_json::json!({"role":"user","content":"hi"})).is_none());
}

#[tokio::test]
async fn trace_export_command_exports_perfetto_and_otlp_offline() {
    let base = unique_dir("trace-export");
    let session_dir = base.join("session");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(
        session_dir.join("session.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "id": "cli_trace_1",
            "created_at": "2025-12-06T00:00:00Z",
            "updated_at": "2025-12-06T00:00:02Z",
            "cwd": "/workspace"
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        session_dir.join("events.jsonl"),
        "{\"type\":\"tool_call\",\"name\":\"Read\",\"id\":\"c1\",\"input\":{\"path\":\"a\"},\"ts_ms\":1765000000500}\n\
         {\"type\":\"tool_result\",\"version\":2,\"tool_use_id\":\"c1\",\"name\":\"Read\",\"content\":\"hello\",\"started_at_ms\":1765000000500,\"duration_ms\":50,\"ts_ms\":1765000000560}\n",
    )
    .unwrap();

    let perfetto_out = base.join("out/trace.perfetto.json");
    let exit = super::main_entry(vec![
        "trace".into(),
        "export".into(),
        session_dir.display().to_string(),
        "--format".into(),
        "perfetto".into(),
        "-o".into(),
        perfetto_out.display().to_string(),
    ])
    .await
    .unwrap();
    assert_eq!(exit.code, 0);
    let perfetto: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&perfetto_out).unwrap()).unwrap();
    assert!(perfetto["traceEvents"].is_array());

    let otlp_out = base.join("out/trace.otlp.json");
    let exit = super::main_entry(vec![
        "trace".into(),
        "export".into(),
        session_dir.display().to_string(),
        "--format=otlp".into(),
        "--no-subagents".into(),
        "--include-tool-io".into(),
        "-o".into(),
        otlp_out.display().to_string(),
    ])
    .await
    .unwrap();
    assert_eq!(exit.code, 0);
    let otlp: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&otlp_out).unwrap()).unwrap();
    assert!(otlp["resourceSpans"].is_array());

    let html_out = base.join("out/trace.html");
    let exit = super::main_entry(vec![
        "trace".into(),
        "export".into(),
        session_dir.display().to_string(),
        "--format=html".into(),
        "--include-tool-io".into(),
        "-o".into(),
        html_out.display().to_string(),
    ])
    .await
    .unwrap();
    assert_eq!(exit.code, 0);
    let html_text = std::fs::read_to_string(&html_out).unwrap();
    assert!(html_text.starts_with("<!doctype html>"));
    assert!(html_text.contains(r#"<script id="mink-trace-data" type="application/json">"#));

    let _ = std::fs::remove_dir_all(base);
}
