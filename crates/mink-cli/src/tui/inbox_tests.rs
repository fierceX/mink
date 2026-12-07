use super::*;
use crate::runtime::llm::{LlmBackend, LlmRequest, LlmResponseStream};
use crate::runtime::{AgentOptions, AgentRuntime, InputStatus};
use crate::tui::command::{SlashCommand, parse_slash_command};
use crate::tui::input::{handle_ctrl_c, handle_event};
use crate::tui::state::{TuiState, WorkState};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use futures::StreamExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
struct BoundaryBackend {
    requests: Mutex<Vec<Vec<serde_json::Value>>>,
    release: Arc<tokio::sync::Notify>,
}
impl LlmBackend for BoundaryBackend {
    fn name(&self) -> &str {
        "tui-boundary-test"
    }
    fn stream<'a, 'b>(
        &'a self,
        request: LlmRequest,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = anyhow::Result<LlmResponseStream>> + Send + 'b>,
    >
    where
        'a: 'b,
        Self: 'b,
    {
        let mut requests = self.requests.lock().unwrap();
        let first = requests.is_empty();
        requests.push((*request.messages).clone());
        let release = self.release.clone();
        Box::pin(async move {
            let text = crate::runtime::llm::LlmEvent::Text(crate::runtime::llm::LlmTextEvent {
                content: if first { "answer one" } else { "guided answer" }.into(),
            });
            let stop = crate::runtime::llm::LlmEvent::Stop(crate::runtime::llm::LlmStopEvent {
                reason: "end_turn".into(),
            });
            let events = futures::stream::once(async move { Ok(text) }).chain(
                futures::stream::once(async move {
                    if first {
                        release.notified().await;
                    }
                    Ok(stop)
                }),
            );
            Ok(LlmResponseStream {
                events: Box::pin(events),
                attempt_count: 1,
            })
        })
    }
}

fn options(root: &std::path::Path, backend: Arc<BoundaryBackend>) -> AgentOptions {
    AgentOptions::new(root.join("home"), root.join("project"))
        .with_project_scoped_sessions()
        .with_session(crate::runtime::SessionPolicy::UseOrCreate(
            "guided-tui".into(),
        ))
        .with_llm_backend(backend)
        .with_api_key("test-key")
        .with_max_context_tokens(0)
        .with_log_events(true)
}
fn temp_root(label: &str) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "mink-tui-{label}-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    std::fs::create_dir_all(root.join("project")).unwrap();
    root
}
fn submit(
    state: &mut TuiState,
    tx: &tokio::sync::mpsc::UnboundedSender<crate::cli::RuntimeCmd>,
    text: &str,
) {
    state.input.buf = text.into();
    state.input.cursor = text.len();
    assert!(!handle_event(
        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        state,
        tx
    ));
}
async fn until(
    state: &mut TuiState,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<TuiSignal>,
    condition: impl Fn(&TuiState) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            drain_signals(rx, state, TuiMode::Full);
            state.refresh_inputs();
            if condition(state) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("TUI must receive reliable boundary/terminal signals");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_enter_uses_current_turn_and_formal_commit_handoff_without_breaking_stream() {
    let root = temp_root("guide");
    let backend = Arc::new(BoundaryBackend::default());
    let runtime = AgentRuntime::start(options(&root, backend.clone()))
        .await
        .unwrap();
    let (signals, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let tx = crate::cli::start_runtime_broker(
        runtime.handle(),
        None,
        Arc::new(TuiDisplay::new(signals.clone())),
    );
    let mut state = TuiState {
        admission: state::AdmissionState {
            runtime: Some(TuiRuntime {
                handle: runtime.handle(),
                goals: None,
                signals,
                mcp_status: None,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    submit(&mut state, &tx, "start task");
    until(&mut state, &mut rx, |s| {
        s.stream.stream_line.contains("answer one")
    })
    .await;
    let turn = state.stream.active_turn_id.clone();
    submit(&mut state, &tx, "keep the public API");
    assert_eq!(state.stream.active_turn_id, turn);
    assert!(state.stream.streaming);
    assert_eq!(state.stream.stream_line, "answer one");
    assert!(
        !state
            .transcript
            .lines
            .iter()
            .any(|line| line.text.contains("keep the public API"))
    );
    assert_eq!(state.admission.inputs.len(), 1);
    assert_eq!(state.admission.inputs[0].status, InputStatus::Pending);
    let input_id = state.admission.inputs[0].input_id.clone();
    for mode in [TuiMode::Full, TuiMode::Inline] {
        let mut surface = state.clone();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
        terminal
            .draw(|frame| super::render::render(frame, &mut surface, mode))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let text = (0..12)
            .map(|y| {
                (0..80)
                    .map(|x| buffer.cell((x, y)).unwrap().symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Enter: submit guidance"));
        assert!(text.contains("Accepted; waiting for safe boundary"));
    }
    // Submission leaves room for a new draft, preserved by the eventual final.
    state.input.buf = "next draft".into();
    backend.release.notify_one();
    until(&mut state, &mut rx, |s| s.stream.active_turn_id.is_none()).await;
    assert_eq!(state.input.buf, "next draft");
    assert_eq!(state.mirrors.stats.current_turn_count, 1);
    let texts = state
        .transcript
        .lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>();
    let guide = texts
        .iter()
        .position(|text| text.contains("[Added to context] keep the public API"))
        .unwrap();
    assert!(
        texts
            .iter()
            .position(|text| text.contains("answer one"))
            .unwrap()
            < guide
    );
    assert!(
        texts
            .iter()
            .position(|text| text.contains("guided answer"))
            .unwrap()
            > guide
    );
    assert_eq!(
        texts
            .iter()
            .filter(|text| text.contains("keep the public API"))
            .count(),
        1
    );
    state.apply(TuiSignal::GuidanceApplied {
        input_id,
        text: "keep the public API".into(),
    });
    assert_eq!(
        state
            .transcript
            .lines
            .iter()
            .filter(|l| l.text.contains("keep the public API"))
            .count(),
        1
    );
    let requests = backend.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .iter()
            .any(|row| row["content"].as_str() == Some("keep the public API"))
    );
    let replay = load_session(&runtime.session_info().events_path);
    let replay_text = replay.iter().map(|l| l.text.clone()).collect::<Vec<_>>();
    assert_eq!(
        replay_text
            .iter()
            .filter(|t| t.contains("keep the public API"))
            .count(),
        1
    );
    assert!(
        replay_text
            .iter()
            .position(|t| t.contains("answer one"))
            .unwrap()
            < replay_text
                .iter()
                .position(|t| t.contains("keep the public API"))
                .unwrap()
    );
    assert!(
        replay_text
            .iter()
            .position(|t| t.contains("keep the public API"))
            .unwrap()
            < replay_text
                .iter()
                .position(|t| t.contains("guided answer"))
                .unwrap()
    );
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_inputs_survive_reopen_and_only_explicit_resume_runs_them() {
    let root = temp_root("resume");
    let backend = Arc::new(BoundaryBackend::default());
    let runtime = AgentRuntime::start(options(&root, backend.clone()))
        .await
        .unwrap();
    let (signals, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let tx = crate::cli::start_runtime_broker(
        runtime.handle(),
        None,
        Arc::new(TuiDisplay::new(signals.clone())),
    );
    let mut state = TuiState {
        admission: state::AdmissionState {
            runtime: Some(TuiRuntime {
                handle: runtime.handle(),
                goals: None,
                signals: signals.clone(),
                mcp_status: None,
            }),
            ..Default::default()
        },
        ..Default::default()
    };
    submit(&mut state, &tx, "start task");
    until(&mut state, &mut rx, |s| s.stream.streaming).await;
    submit(&mut state, &tx, "resume this");
    submit(&mut state, &tx, "withdraw this");
    let first = state.admission.inputs[0].input_id.clone();
    let second = state.admission.inputs[1].input_id.clone();
    assert!(!handle_ctrl_c(&mut state, &tx));
    assert!(state.stream.stopping);
    submit(&mut state, &tx, "draft while stopping");
    assert_eq!(state.input.buf, "draft while stopping");
    until(&mut state, &mut rx, |s| s.stream.active_turn_id.is_none()).await;
    assert!(
        state
            .admission
            .inputs
            .iter()
            .all(|i| i.status == InputStatus::Unapplied)
    );
    assert_eq!(
        state.take_task_notification().unwrap().kind,
        super::notify::TaskNotificationKind::Interrupted
    );
    assert_eq!(backend.requests.lock().unwrap().len(), 1);
    runtime.shutdown().await.unwrap();
    let runtime = AgentRuntime::start(options(&root, backend.clone()))
        .await
        .unwrap();
    let tx = crate::cli::start_runtime_broker(
        runtime.handle(),
        None,
        Arc::new(TuiDisplay::new(signals.clone())),
    );
    state.admission.runtime = Some(TuiRuntime {
        handle: runtime.handle(),
        goals: None,
        signals,
        mcp_status: None,
    });
    state.refresh_inputs();
    assert_eq!(state.admission.inputs.len(), 2);
    assert_eq!(backend.requests.lock().unwrap().len(), 1);
    submit(&mut state, &tx, "/inputs");
    let panel = super::panels::panel_lines(&state, super::state::PanelKind::Inputs, 0);
    assert!(panel.iter().any(|line| {
        line.spans
            .iter()
            .any(|span| span.content.contains(&first) && span.content.contains("Unapplied"))
    }));
    handle_event(
        Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut state,
        &tx,
    );
    submit(&mut state, &tx, &format!("/withdraw {second}"));
    assert_eq!(state.admission.inputs.len(), 1);
    assert_eq!(backend.requests.lock().unwrap().len(), 1);
    submit(&mut state, &tx, &format!("/resume {first}"));
    until(&mut state, &mut rx, |s| s.stream.active_turn_id.is_none()).await;
    assert_eq!(backend.requests.lock().unwrap().len(), 2);
    assert!(state.admission.inputs.is_empty());
    // A stale UI turn identity is a rejected guide, never a new queued turn.
    state.stream.active_turn_id = Some("ended-turn".into());
    state.input.pending_images.push(super::state::PendingImage {
        path: root.join("attachments/image.png"),
        width: 1,
        height: 1,
        bytes: 3,
    });
    submit(&mut state, &tx, "late guide draft");
    assert_eq!(state.input.buf, "late guide draft");
    assert_eq!(state.input.pending_images.len(), 1);
    assert!(
        state
            .admission
            .input_notice
            .as_deref()
            .unwrap()
            .contains("Input rejected")
    );
    assert!(state.admission.inputs.is_empty());
    assert_eq!(backend.requests.lock().unwrap().len(), 2);
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn round_stop_and_stale_final_cannot_end_an_active_guided_turn() {
    let mut state = TuiState {
        stream: state::StreamState {
            active_turn_id: Some("current".into()),
            work_state: WorkState::RunningTool,
            ..Default::default()
        },
        ..Default::default()
    };
    state.arm_task_notification();
    state.apply(TuiSignal::Stop);
    state.apply(TuiSignal::TurnFinished {
        turn_id: "old".into(),
        status: crate::runtime::TurnStatus::Ok,
    });
    assert_eq!(state.stream.active_turn_id.as_deref(), Some("current"));
    assert!(state.take_task_notification().is_none());
    assert_eq!(
        parse_slash_command("/resume saved-id").unwrap(),
        Some(SlashCommand::Resume("saved-id".into()))
    );
    assert_eq!(
        parse_slash_command("/withdraw saved-id").unwrap(),
        Some(SlashCommand::Withdraw("saved-id".into()))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn asynchronous_admission_preserves_later_draft_and_stop_during_admission() {
    let root = temp_root("async");
    let backend = Arc::new(BoundaryBackend::default());
    let runtime = AgentRuntime::start(options(&root, backend.clone()))
        .await
        .unwrap();
    let (signals, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let tx = crate::cli::start_runtime_broker(
        runtime.handle(),
        None,
        Arc::new(TuiDisplay::new(signals.clone())),
    );
    let (ui_tx, mut ui_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState {
        admission: state::AdmissionState {
            runtime: Some(TuiRuntime {
                handle: runtime.handle(),
                goals: None,
                signals,
                mcp_status: None,
            }),
            ..Default::default()
        },
        async_load: state::AsyncLoadState {
            ui_tx: Some(ui_tx),
            ..Default::default()
        },
        ..Default::default()
    };
    submit(&mut state, &tx, "old draft");
    assert!(state.admission.admission_pending);
    state.input.buf = "new draft".into();
    state.input.revision += 1;
    assert!(!handle_ctrl_c(&mut state, &tx));
    assert!(state.stream.stopping);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            while let Ok(event) = ui_rx.try_recv() {
                state.apply_ui_event(event);
            }
            drain_signals(&mut rx, &mut state, TuiMode::Full);
            if !state.admission.admission_pending && state.stream.active_turn_id.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(state.input.buf, "new draft");
    assert!(!state.quit);
    assert!(!state.stream.stopping);
    assert!(
        state
            .transcript
            .lines
            .iter()
            .any(|line| line.text.contains("Turn interrupted"))
    );
    runtime.shutdown().await.unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

fn wait_ui_event(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<super::state::TuiUiEvent>,
    timeout: Duration,
) -> Option<super::state::TuiUiEvent> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match rx.try_recv() {
            Ok(event) => return Some(event),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return None,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn test_receipt(id: &str) -> crate::runtime::InputReceipt {
    let input = serde_json::json!({
        "request_id": id,
        "text": format!("do {id}"),
        "target_turn_id": null,
        "attachment_ids": [],
    });
    serde_json::from_value(serde_json::json!({
        "input_id": id,
        "revision": 1,
        "turn_id": "turn-1",
        "status": "pending",
        "guidance": false,
        "input": input,
        "original": input,
    }))
    .expect("input receipt")
}

#[test]
fn admission_worker_panic_resets_the_pending_flag_and_keeps_the_draft() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut state = TuiState::default();
    state.async_load.ui_tx = Some(ui_tx.clone());
    state.input.buf = "draft text".into();
    state.input.cursor = state.input.buf.len();
    // The real call sites set this before spawning the worker.
    state.admission.admission_pending = true;
    let draft = state.input.draft_snapshot();

    super::inbox::spawn_admission(
        &ui_tx,
        draft,
        tx,
        super::inbox::AdmissionAction::Submit,
        || panic!("injected admission worker panic"),
    );
    let event = wait_ui_event(&mut ui_rx, Duration::from_secs(5))
        .expect("a panicking admission worker must still report back");
    let super::state::TuiUiEvent::Admission(completion) = event else {
        panic!("unexpected event: {event:?}");
    };
    assert!(completion.result.is_err(), "the fallback must be a failure");
    assert!(matches!(
        completion.action,
        super::inbox::AdmissionAction::Submit
    ));
    state.apply_ui_event(super::state::TuiUiEvent::Admission(completion));

    // A stuck `admission_pending` disables Enter, /resume, /withdraw, the
    // /inputs keys and Ctrl+D for the rest of the session.
    assert!(
        !state.admission.admission_pending,
        "input must not stay disabled"
    );
    assert!(
        state
            .admission
            .input_notice
            .as_deref()
            .is_some_and(|notice| notice.contains("panicked")),
        "{:?}",
        state.admission.input_notice
    );
    assert!(
        state
            .transcript
            .lines
            .iter()
            .any(|item| item.kind == crate::tui::state::TranscriptKind::Error
                && item.text.contains("panicked")),
        "the failure must be visible in the transcript"
    );
    assert_eq!(state.input.buf, "draft text");
}

#[test]
fn admission_worker_reports_once_on_the_normal_path() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let (ui_tx, mut ui_rx) = tokio::sync::mpsc::unbounded_channel();
    let draft = TuiState::default().input.draft_snapshot();

    super::inbox::spawn_admission(
        &ui_tx,
        draft,
        tx,
        super::inbox::AdmissionAction::Edit,
        || Ok((test_receipt("e1"), None)),
    );
    let event = wait_ui_event(&mut ui_rx, Duration::from_secs(5)).expect("completion");
    assert!(
        matches!(event, super::state::TuiUiEvent::Admission(_)),
        "unexpected event: {event:?}"
    );
    assert!(
        wait_ui_event(&mut ui_rx, Duration::from_millis(100)).is_none(),
        "the unwind fallback must stay disarmed on the normal path"
    );
}
