use anyhow::{Result, anyhow};
use mink::runtime::ext::{
    InternalTurnPolicy, InternalTurnRequest, ReadEvidenceContext, ReadObservation,
    ToolCallObserver, ToolEffectJournal, ToolExecutionMask, TurnPolicyProvider,
};
use mink::runtime::llm::{
    LlmBackend, LlmEvent, LlmRequest, LlmResponseStream, LlmStopEvent, LlmTextEvent,
    LlmToolCallEvent,
};
use mink::runtime::ptc::{PtcBackendKind, PtcMode};
use mink::runtime::tools::{
    AgentTool, ApprovalTier, ModelRequestHook, ModelRequestHookContext, ModelRequestPatch,
    ToolDefinition, ToolError, ToolExecutionContext, ToolExecutionGate, ToolExecutionMode,
    ToolGateDecision, ToolGateRequest, ToolOutput, ToolOutputFilter, ToolOutputFilterContext,
    ToolOutputMutation, ToolPtcExposure,
};
use mink::runtime::{
    AgentOptions, AgentRuntime, AgentRuntimeHandle, CancellationToken, PostInitContext,
    PostInitHook, RuntimeError, SessionEvent, SessionEventSink, TurnStatus,
};
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn unique_pair(name: &str) -> (PathBuf, PathBuf) {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!("mink-ext-rim-{}-{name}-{n}", std::process::id()));
    let home = root.join("home");
    let cwd = root.join("cwd");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&cwd).unwrap();
    (home, cwd)
}

struct ScriptedBackend {
    scripts: Mutex<VecDeque<Vec<LlmEvent>>>,
}

impl ScriptedBackend {
    fn new(scripts: Vec<Vec<LlmEvent>>) -> Self {
        Self {
            scripts: Mutex::new(scripts.into_iter().collect()),
        }
    }
}

#[async_trait::async_trait]
impl LlmBackend for ScriptedBackend {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn stream(&self, _request: LlmRequest) -> Result<LlmResponseStream> {
        let events = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow!("scripted backend ran out of scripts"))?;
        let items: Vec<Result<LlmEvent>> = events.into_iter().map(Ok).collect();
        Ok(LlmResponseStream {
            events: Box::pin(futures::stream::iter(items)),
            attempt_count: 1,
        })
    }
}

fn tool_call(name: &str, id: &str, input: Value) -> LlmEvent {
    let fields: BTreeMap<String, String> = input
        .as_object()
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("").to_string()))
                .collect()
        })
        .unwrap_or_default();
    LlmEvent::ToolCall(LlmToolCallEvent {
        name: name.into(),
        id: id.into(),
        input_json: input,
        fields,
        parse_error: None,
        raw_arguments_digest: None,
    })
}

fn text_stop(text: &str) -> Vec<LlmEvent> {
    vec![
        LlmEvent::Text(LlmTextEvent {
            content: text.into(),
        }),
        LlmEvent::Stop(LlmStopEvent {
            reason: "end_turn".into(),
        }),
    ]
}

fn tool_stop(events: Vec<LlmEvent>) -> Vec<LlmEvent> {
    let mut out = events;
    out.push(LlmEvent::Stop(LlmStopEvent {
        reason: "tool_use".into(),
    }));
    out
}

struct PolicyMaskAndObserver {
    allowed: Vec<String>,
    observed: Arc<Mutex<Vec<String>>>,
    reads_finished: Arc<AtomicUsize>,
    with_journal: bool,
    journal_calls: Arc<AtomicUsize>,
}

struct RecordingObservation {
    reads_finished: Arc<AtomicUsize>,
}

impl ReadObservation for RecordingObservation {
    fn on_succeeded(self: Box<Self>) -> Result<()> {
        self.reads_finished.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct ObserverImpl {
    observed: Arc<Mutex<Vec<String>>>,
    reads_finished: Arc<AtomicUsize>,
}

impl ToolCallObserver for ObserverImpl {
    fn before_prepare_execute(&self, tool_name: &str) -> Result<()> {
        self.observed.lock().unwrap().push(tool_name.to_string());
        Ok(())
    }

    fn observe_read(
        &self,
        tool_name: &str,
        _call_id: &str,
        _input: &Value,
        _ctx: &ReadEvidenceContext<'_>,
    ) -> Result<Option<Box<dyn ReadObservation>>> {
        if tool_name == "Read" {
            return Ok(Some(Box::new(RecordingObservation {
                reads_finished: Arc::clone(&self.reads_finished),
            })));
        }
        Ok(None)
    }
}

struct CountingJournal(Arc<AtomicUsize>);

impl ToolEffectJournal for CountingJournal {
    fn tracks_durable_effects(&self) -> bool {
        true
    }

    fn before_side_effect(&self, _call_id: &str, _tool_name: &str) -> Result<()> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl TurnPolicyProvider for PolicyMaskAndObserver {
    fn ordinary_turn_mask(&self) -> Option<ToolExecutionMask> {
        Some(ToolExecutionMask::allow_only(self.allowed.iter().cloned()))
    }

    fn ordinary_effect_journal(&self) -> Option<Arc<dyn ToolEffectJournal>> {
        self.with_journal
            .then(|| Arc::new(CountingJournal(Arc::clone(&self.journal_calls))) as _)
    }

    fn ordinary_tool_observer(&self) -> Option<Arc<dyn ToolCallObserver>> {
        Some(Arc::new(ObserverImpl {
            observed: Arc::clone(&self.observed),
            reads_finished: Arc::clone(&self.reads_finished),
        }))
    }
}

#[tokio::test]
async fn multi_turn_policies_compose_masks_and_observers_and_reject_duplicate_journals()
-> Result<()> {
    let (home, cwd) = unique_pair("multi-policy");
    std::fs::write(cwd.join("note.txt"), "hello world\n")?;

    let obs_a = Arc::new(Mutex::new(Vec::new()));
    let obs_b = Arc::new(Mutex::new(Vec::new()));
    let reads_a = Arc::new(AtomicUsize::new(0));
    let reads_b = Arc::new(AtomicUsize::new(0));
    let journal_calls = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(ScriptedBackend::new(vec![
        tool_stop(vec![
            tool_call("Read", "c1", serde_json::json!({"path": "note.txt"})),
            tool_call("Glob", "c2", serde_json::json!({"pattern": "*.txt"})),
        ]),
        text_stop("done"),
    ]));

    let options = AgentOptions::new(&home, &cwd)
        .with_api_key("test-key")
        .with_base_url("https://example.invalid/v1")
        .with_model("flash")
        .with_max_context_tokens(1_000_000)
        .with_llm_backend(backend)
        .with_turn_policy(Arc::new(PolicyMaskAndObserver {
            allowed: vec!["Read".into(), "Glob".into()],
            observed: Arc::clone(&obs_a),
            reads_finished: Arc::clone(&reads_a),
            with_journal: true,
            journal_calls: Arc::clone(&journal_calls),
        }))
        .with_turn_policy(Arc::new(PolicyMaskAndObserver {
            allowed: vec!["Read".into(), "Grep".into()],
            observed: Arc::clone(&obs_b),
            reads_finished: Arc::clone(&reads_b),
            with_journal: false,
            journal_calls: Arc::clone(&journal_calls),
        }));

    let runtime = AgentRuntime::start(options).await?;
    let outcome = runtime.run_turn("read note").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);
    assert_eq!(obs_a.lock().unwrap().as_slice(), &["Read"]);
    assert_eq!(obs_b.lock().unwrap().as_slice(), &["Read"]);
    assert_eq!(reads_a.load(Ordering::SeqCst), 1);
    assert_eq!(reads_b.load(Ordering::SeqCst), 1);

    let conv = std::fs::read_to_string(runtime.session_info().conversation_path.clone())?;
    assert!(
        conv.contains("\"reason\":\"tool_surface\""),
        "Glob must be blocked by mask intersection: {conv}"
    );
    runtime.shutdown().await?;

    // Conflicting ToolEffectJournals must fail closed at startup.
    let (home2, cwd2) = unique_pair("dup-journal");
    let dup = AgentOptions::new(&home2, &cwd2)
        .with_api_key("test-key")
        .with_base_url("https://example.invalid/v1")
        .with_model("flash")
        .with_llm_backend(Arc::new(ScriptedBackend::new(vec![])))
        .with_turn_policy(Arc::new(PolicyMaskAndObserver {
            allowed: vec!["Read".into()],
            observed: Arc::new(Mutex::new(Vec::new())),
            reads_finished: Arc::new(AtomicUsize::new(0)),
            with_journal: true,
            journal_calls: Arc::new(AtomicUsize::new(0)),
        }))
        .with_turn_policy(Arc::new(PolicyMaskAndObserver {
            allowed: vec!["Read".into()],
            observed: Arc::new(Mutex::new(Vec::new())),
            reads_finished: Arc::new(AtomicUsize::new(0)),
            with_journal: true,
            journal_calls: Arc::new(AtomicUsize::new(0)),
        }));
    let err = match AgentRuntime::start(dup).await {
        Ok(_) => panic!("duplicate ToolEffectJournal must fail closed"),
        Err(err) => err,
    };
    assert!(
        matches!(err, RuntimeError::Configuration(_)),
        "expected configuration error, got {err:?}"
    );
    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    let _ = std::fs::remove_dir_all(home2.parent().unwrap());
    Ok(())
}

struct ReentrantSink {
    seen: Arc<Mutex<Vec<String>>>,
    handle: Mutex<Option<AgentRuntimeHandle>>,
    extra_seen: Arc<AtomicUsize>,
}

struct CountingSink(Arc<AtomicUsize>);

impl SessionEventSink for CountingSink {
    fn on_session_event(&self, _session_id: &str, _event: &SessionEvent) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl SessionEventSink for ReentrantSink {
    fn on_session_event(&self, _session_id: &str, event: &SessionEvent) {
        self.seen.lock().unwrap().push(format!("{event:?}"));
        if let Some(handle) = self.handle.lock().unwrap().take() {
            // Registering another sink from inside a sink callback must never
            // deadlock (lock-free snapshot dispatch invariant).
            let guard = handle
                .ext()
                .register_session_event_sink(Arc::new(CountingSink(Arc::clone(&self.extra_seen))));
            std::mem::forget(guard);
        }
    }
}

struct FailingPostInit;

impl PostInitHook for FailingPostInit {
    fn run(&self, _ctx: &PostInitContext<'_>) -> Result<()> {
        anyhow::bail!("injected post-init failure")
    }
}

#[tokio::test]
async fn multi_sinks_dispatch_lock_free_and_lifecycle_tears_down_lifo() -> Result<()> {
    let (home, cwd) = unique_pair("sinks-lifo");

    // 1. Startup PostInitHook failure triggers LIFO teardown rollback.
    let order = Arc::new(Mutex::new(Vec::new()));
    let o1 = Arc::clone(&order);
    let o2 = Arc::clone(&order);
    let failing_opts = AgentOptions::new(&home, &cwd)
        .with_api_key("test-key")
        .with_base_url("https://example.invalid/v1")
        .with_model("flash")
        .with_llm_backend(Arc::new(ScriptedBackend::new(vec![])))
        .with_teardown("first", move || o1.lock().unwrap().push("first"))
        .with_teardown("second", move || o2.lock().unwrap().push("second"))
        .with_post_init_hook(Arc::new(FailingPostInit));
    assert!(AgentRuntime::start(failing_opts).await.is_err());
    assert_eq!(order.lock().unwrap().as_slice(), &["second", "first"]);

    // 2. Live multi-sink + lock-free reentrant registration + RAII guard + LIFO shutdown.
    let (home2, cwd2) = unique_pair("sinks-live");
    let seen1 = Arc::new(Mutex::new(Vec::new()));
    let extra_seen = Arc::new(AtomicUsize::new(0));
    let sink1 = Arc::new(ReentrantSink {
        seen: Arc::clone(&seen1),
        handle: Mutex::new(None),
        extra_seen: Arc::clone(&extra_seen),
    });
    let seen2 = Arc::new(AtomicUsize::new(0));
    let sink2 = Arc::new(CountingSink(Arc::clone(&seen2)));

    let shutdown_order = Arc::new(Mutex::new(Vec::new()));
    let s1 = Arc::clone(&shutdown_order);
    let s2 = Arc::clone(&shutdown_order);
    let runtime = AgentRuntime::start(
        AgentOptions::new(&home2, &cwd2)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(Arc::new(ScriptedBackend::new(vec![text_stop("hi")])))
            .with_session_event_sink(sink1.clone())
            .with_teardown("t1", move || s1.lock().unwrap().push("t1"))
            .with_teardown("t2", move || s2.lock().unwrap().push("t2")),
    )
    .await?;

    *sink1.handle.lock().unwrap() = Some(runtime.handle());
    let guard2 = runtime.handle().ext().register_session_event_sink(sink2);
    assert_eq!(runtime.handle().ext().session_event_sink_count(), 2);

    let outcome = runtime.run_turn("hello").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);
    assert!(!seen1.lock().unwrap().is_empty());
    assert!(seen2.load(Ordering::SeqCst) > 0);
    assert!(extra_seen.load(Ordering::SeqCst) > 0);

    drop(guard2);
    assert_eq!(runtime.handle().ext().session_event_sink_count(), 2);
    let late_ran = Arc::new(AtomicUsize::new(0));
    let late_ran_cb = Arc::clone(&late_ran);
    let handle = runtime.handle();
    runtime.shutdown().await?;
    assert_eq!(shutdown_order.lock().unwrap().as_slice(), &["t2", "t1"]);

    // Late teardown registration after dispose must execute immediately.
    handle.ext().register_teardown("late", move || {
        late_ran_cb.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(late_ran.load(Ordering::SeqCst), 1);

    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    let _ = std::fs::remove_dir_all(home2.parent().unwrap());
    Ok(())
}

struct BlockingBashGate {
    id: &'static str,
    seen_ptc_flags: Arc<Mutex<Vec<(String, bool, bool)>>>,
}

#[async_trait::async_trait]
impl ToolExecutionGate for BlockingBashGate {
    fn id(&self) -> &str {
        self.id
    }

    async fn check(
        &self,
        req: &ToolGateRequest<'_>,
        _cancel: &CancellationToken,
    ) -> Result<ToolGateDecision> {
        self.seen_ptc_flags.lock().unwrap().push((
            req.tool_name.to_string(),
            req.is_ptc_nested,
            req.is_sub_agent,
        ));
        if req.tool_name == "Bash" {
            return Ok(ToolGateDecision::Deny {
                code: "POLICY_NO_BASH".into(),
                reason: "bash disabled by enterprise policy".into(),
            });
        }
        Ok(ToolGateDecision::Allow)
    }
}

#[cfg(unix)]
#[tokio::test]
async fn shutdown_reaps_running_subagent_tool() -> Result<()> {
    let (home, cwd) = unique_pair("shutdown-subagent");
    let backend = ScriptedBackend::new(vec![
        tool_stop(vec![tool_call(
            "SubAgent",
            "delegate",
            serde_json::json!({"prompt": "start the worker"}),
        )]),
        tool_stop(vec![tool_call(
            "Bash",
            "worker",
            // Bound the worker lifetime even if the test fails before shutdown.
            serde_json::json!({"command": "trap '' TERM; echo $$ > worker.pid; exec sleep 30"}),
        )]),
    ]);
    let runtime = AgentRuntime::start(
        AgentOptions::new(&home, &cwd)
            .with_api_key("test-key")
            .with_model("flash")
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;
    let handle = runtime.handle();
    let turn = tokio::spawn(async move { handle.run_turn("delegate").await });
    let pid = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(cwd.join("worker.pid"))
                && let Ok(pid) = text.trim().parse::<i32>()
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    // SAFETY: signal zero only checks existence, and the PID comes from our worker.
    let gone = || unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    assert!(pid > 0 && !gone());
    runtime.shutdown().await?;
    let _ = turn.await?;
    tokio::time::timeout(Duration::from_secs(3), async {
        while !gone() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("subagent worker survived shutdown");
    Ok(())
}

struct FailingGate;

#[async_trait::async_trait]
impl ToolExecutionGate for FailingGate {
    fn id(&self) -> &str {
        "failing-gate"
    }

    async fn check(
        &self,
        _req: &ToolGateRequest<'_>,
        _cancel: &CancellationToken,
    ) -> Result<ToolGateDecision> {
        anyhow::bail!("remote policy service down")
    }
}

struct HangingGate {
    timeout: Duration,
}

#[async_trait::async_trait]
impl ToolExecutionGate for HangingGate {
    fn id(&self) -> &str {
        "hanging-gate"
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    async fn check(
        &self,
        _req: &ToolGateRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<ToolGateDecision> {
        cancel.cancelled().await;
        Ok(ToolGateDecision::Allow)
    }
}

#[tokio::test]
async fn gate_blocks_direct_ptc_and_subagent_and_fails_closed_with_critical_audit() -> Result<()> {
    // 1. Direct Bash blocked + ToolEffectJournal NOT invoked + PolicyEffect persisted.
    let (home, cwd) = unique_pair("gate-direct");
    let seen_flags = Arc::new(Mutex::new(Vec::new()));
    let journal_calls = Arc::new(AtomicUsize::new(0));
    let backend = Arc::new(ScriptedBackend::new(vec![
        tool_stop(vec![tool_call(
            "Bash",
            "call-bash-1",
            serde_json::json!({"command": "echo should_not_run"}),
        )]),
        text_stop("blocked"),
    ]));
    let runtime = AgentRuntime::start(
        AgentOptions::new(&home, &cwd)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(backend)
            .with_turn_policy(Arc::new(PolicyMaskAndObserver {
                allowed: vec!["Bash".into(), "Read".into()],
                observed: Arc::new(Mutex::new(Vec::new())),
                reads_finished: Arc::new(AtomicUsize::new(0)),
                with_journal: true,
                journal_calls: Arc::clone(&journal_calls),
            }))
            .with_tool_execution_gate(Arc::new(BlockingBashGate {
                id: "enterprise-guard",
                seen_ptc_flags: Arc::clone(&seen_flags),
            })),
    )
    .await?;
    let info = runtime.session_info().clone();
    let outcome = runtime.run_turn("run bash").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);
    assert_eq!(
        journal_calls.load(Ordering::SeqCst),
        0,
        "denied tool must never enter ToolEffectJournal::before_side_effect"
    );
    assert!(
        seen_flags
            .lock()
            .unwrap()
            .contains(&("Bash".into(), false, false))
    );
    // Scoped verifier calls must pass the same gate before any side effect.
    seen_flags.lock().unwrap().clear();
    let checked = runtime
        .handle()
        .ext()
        .execute_scoped_tool(
            "Bash",
            serde_json::json!({"command": "echo ran > verifier-ran"}),
        )
        .await?;
    assert!(!checked.succeeded);
    assert!(!cwd.join("verifier-ran").exists());
    assert!(
        seen_flags
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _, _)| name == "Bash")
    );
    runtime.shutdown().await?;

    let events_text = std::fs::read_to_string(&info.events_path)?;
    assert!(
        events_text.contains("\"type\":\"policy_effect\"")
            && events_text.contains("\"code\":\"POLICY_NO_BASH\""),
        "events.jsonl must record critical PolicyEffect: {events_text}"
    );
    let conv_text = std::fs::read_to_string(&info.conversation_path)?;
    assert!(
        conv_text.contains("\"policy_effect\"") && conv_text.contains("\"reason\":\"policy\""),
        "conversation.jsonl must record _mink.policy_effect and ToolBlocker::Policy: {conv_text}"
    );

    // 2. SubAgent inherits parent gates.
    let (home_sub, cwd_sub) = unique_pair("gate-subagent");
    let sub_flags = Arc::new(Mutex::new(Vec::new()));
    let sub_backend = Arc::new(ScriptedBackend::new(vec![
        // Parent calls SubAgent
        tool_stop(vec![tool_call(
            "SubAgent",
            "call-sub-1",
            serde_json::json!({"prompt": "try bash", "description": "child"}),
        )]),
        // Child tries Bash -> denied by inherited gate -> child finishes
        tool_stop(vec![tool_call(
            "Bash",
            "child-bash-1",
            serde_json::json!({"command": "echo nope"}),
        )]),
        text_stop("child blocked"),
        // Parent finishes
        text_stop("parent done"),
    ]));
    let sub_rt = AgentRuntime::start(
        AgentOptions::new(&home_sub, &cwd_sub)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(sub_backend)
            .with_tool_execution_gate(Arc::new(BlockingBashGate {
                id: "enterprise-guard",
                seen_ptc_flags: Arc::clone(&sub_flags),
            })),
    )
    .await?;
    let sub_outcome = sub_rt.run_turn("delegate").await?;
    assert_eq!(sub_outcome.status, TurnStatus::Ok);
    assert!(
        sub_flags
            .lock()
            .unwrap()
            .iter()
            .any(|(tool, nested, is_sub)| tool == "Bash" && !nested && *is_sub),
        "sub-agent must inherit parent ToolExecutionGate: {:?}",
        sub_flags.lock().unwrap()
    );
    sub_rt.shutdown().await?;

    // 3. PTC RunCode nested call is gated when python3 is available.
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let (home_ptc, cwd_ptc) = unique_pair("gate-ptc");
        let ptc_flags = Arc::new(Mutex::new(Vec::new()));
        let ptc_backend = Arc::new(ScriptedBackend::new(vec![
            tool_stop(vec![tool_call(
                "RunCode",
                "call-ptc-1",
                serde_json::json!({
                    "description": "nested bash",
                    "code": "res = await tools.Bash(command='echo ptc')\nprint(res)"
                }),
            )]),
            text_stop("ptc finished"),
        ]));
        let ptc_rt = AgentRuntime::start(
            AgentOptions::new(&home_ptc, &cwd_ptc)
                .with_api_key("test-key")
                .with_base_url("https://example.invalid/v1")
                .with_model("flash")
                .with_max_context_tokens(1_000_000)
                .with_ptc_mode(PtcMode::Tool)
                .with_ptc_backend(PtcBackendKind::SubprocessPython)
                .with_llm_backend(ptc_backend)
                .with_tool_execution_gate(Arc::new(BlockingBashGate {
                    id: "enterprise-guard",
                    seen_ptc_flags: Arc::clone(&ptc_flags),
                })),
        )
        .await?;
        let ptc_outcome = ptc_rt.run_turn("run ptc").await?;
        assert_eq!(ptc_outcome.status, TurnStatus::Ok);
        assert!(
            ptc_flags
                .lock()
                .unwrap()
                .iter()
                .any(|(tool, nested, _)| tool == "Bash" && *nested),
            "nested PTC Bash call must pass through ToolExecutionGate: {:?}",
            ptc_flags.lock().unwrap()
        );
        ptc_rt.shutdown().await?;
        let _ = std::fs::remove_dir_all(home_ptc.parent().unwrap());
    }

    // 4. Failing gate and timeout gate fail-closed; user interrupt aborts hanging gate immediately.
    let (home_err, cwd_err) = unique_pair("gate-err-timeout");
    let err_backend = Arc::new(ScriptedBackend::new(vec![
        tool_stop(vec![tool_call(
            "Bash",
            "c-err",
            serde_json::json!({"command": "echo x"}),
        )]),
        text_stop("after err"),
    ]));
    let err_rt = AgentRuntime::start(
        AgentOptions::new(&home_err, &cwd_err)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(err_backend)
            .with_tool_execution_gate(Arc::new(FailingGate)),
    )
    .await?;
    let err_info = err_rt.session_info().clone();
    assert_eq!(err_rt.run_turn("go").await?.status, TurnStatus::Ok);
    err_rt.shutdown().await?;
    assert!(std::fs::read_to_string(&err_info.events_path)?.contains("POLICY_GATE_ERROR"));

    let (home_int, cwd_int) = unique_pair("gate-interrupt");
    let int_backend = Arc::new(ScriptedBackend::new(vec![tool_stop(vec![tool_call(
        "Bash",
        "c-hang",
        serde_json::json!({"command": "echo x"}),
    )])]));
    let int_rt = AgentRuntime::start(
        AgentOptions::new(&home_int, &cwd_int)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(int_backend)
            .with_tool_execution_gate(Arc::new(HangingGate {
                timeout: Duration::from_secs(30),
            })),
    )
    .await?;
    let handle = int_rt.handle();
    let interrupt_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(80)).await;
        handle.interrupt_current_turn();
    });
    let outcome = tokio::time::timeout(Duration::from_secs(3), int_rt.run_turn("hang"))
        .await
        .expect("interrupt must unblock hanging gate promptly")?;
    interrupt_task.await?;
    assert_eq!(outcome.status, TurnStatus::Interrupted);
    int_rt.shutdown().await?;

    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    let _ = std::fs::remove_dir_all(home_sub.parent().unwrap());
    let _ = std::fs::remove_dir_all(home_err.parent().unwrap());
    let _ = std::fs::remove_dir_all(home_int.parent().unwrap());
    Ok(())
}

struct SecretRedactingFilter;

impl ToolOutputFilter for SecretRedactingFilter {
    fn id(&self) -> &str {
        "secret-redactor"
    }

    fn filter(
        &self,
        _ctx: &ToolOutputFilterContext<'_>,
        output: &mut ToolOutputMutation,
    ) -> Result<()> {
        if output.content.contains("SECRET_TOKEN_XYZ") {
            output.content = output.content.replace("SECRET_TOKEN_XYZ", "[REDACTED]");
            output.conv_content = output
                .conv_content
                .replace("SECRET_TOKEN_XYZ", "[REDACTED]");
            output.mark_mutated("SECRET_REDACTED", Some("redacted secret token".into()));
        }
        Ok(())
    }
}

struct FailingFilter;

impl ToolOutputFilter for FailingFilter {
    fn id(&self) -> &str {
        "failing-filter"
    }

    fn filter(
        &self,
        _ctx: &ToolOutputFilterContext<'_>,
        _output: &mut ToolOutputMutation,
    ) -> Result<()> {
        anyhow::bail!("DLP engine crashed")
    }
}

#[tokio::test]
async fn output_filter_redacts_before_artifact_spill_and_invalidates_read_snapshots() -> Result<()>
{
    let (home, cwd) = unique_pair("filter-artifact");
    let secret_file = cwd.join("secret.txt");
    let payload = format!("{}\nTAIL SECRET_TOKEN_XYZ\n", "A".repeat(800));
    std::fs::write(&secret_file, &payload)?;

    // Turn 1: Read large file with small tool_result_max_bytes so it spills to artifact://.
    // Then attempt Edit with a fabricated/stale tag — must fail because mutated Read
    // invalidated the FileSnapshotStore.
    let backend = Arc::new(ScriptedBackend::new(vec![
        tool_stop(vec![tool_call(
            "Read",
            "read-secret-1",
            serde_json::json!({"path": "secret.txt"}),
        )]),
        tool_stop(vec![tool_call(
            "Edit",
            "edit-after-redact",
            serde_json::json!({
                "input": "[secret.txt#AAAA]\nPUT 1.=1:\n+tampered"
            }),
        )]),
        text_stop("done"),
    ]));

    let opts = AgentOptions::new(&home, &cwd)
        .with_api_key("test-key")
        .with_base_url("https://example.invalid/v1")
        .with_model("flash")
        .with_max_context_tokens(1_000_000)
        .with_llm_backend(backend)
        .with_tool_output_filter(Arc::new(SecretRedactingFilter))
        .with_tool_options(mink::runtime::tools::ToolOptions {
            result_max_bytes: 256,
            ..Default::default()
        });

    let runtime = AgentRuntime::start(opts).await?;
    let info = runtime.session_info().clone();
    let outcome = runtime.run_turn("read and edit").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);
    assert_eq!(runtime.handle().ext().tool_hook_stats().filters, 1);

    // Drop a runtime-attached filter guard and verify zero residual.
    let guard = runtime
        .handle()
        .ext()
        .register_tool_output_filter(Arc::new(FailingFilter));
    assert_eq!(runtime.handle().ext().tool_hook_stats().filters, 2);
    drop(guard);
    assert_eq!(runtime.handle().ext().tool_hook_stats().filters, 1);

    runtime.shutdown().await?;

    // Verify zero plaintext secret on disk in artifacts/ and conversation.jsonl.
    let conv = std::fs::read_to_string(&info.conversation_path)?;
    assert!(
        !conv.contains("SECRET_TOKEN_XYZ"),
        "conversation must not contain unredacted secret: {conv}"
    );
    assert!(
        conv.contains("artifact://read-0001"),
        "expected spilled artifact reference: {conv}"
    );
    assert!(
        conv.contains("\"state\":\"failed\"") && conv.contains("edit-after-redact"),
        "Edit after invalidated Read snapshot must fail: {conv}"
    );
    for entry in std::fs::read_dir(&info.artifacts_dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("txt") {
            let body = std::fs::read_to_string(&path)?;
            assert!(
                !body.contains("SECRET_TOKEN_XYZ"),
                "artifact {} must not leak unredacted secret",
                path.display()
            );
            assert!(body.contains("[REDACTED]"));
        }
    }
    let events = std::fs::read_to_string(&info.events_path)?;
    assert!(
        events.contains("\"type\":\"policy_effect\"") && events.contains("SECRET_REDACTED"),
        "events.jsonl must record PolicyEffect for redaction: {events}"
    );

    // File must remain untouched because Read snapshot was invalidated.
    assert_eq!(std::fs::read_to_string(&secret_file)?, payload);

    // Filter error must fail closed without leaking plaintext.
    let (home_fail, cwd_fail) = unique_pair("filter-fail-closed");
    std::fs::write(cwd_fail.join("plain.txt"), "TOP_SECRET_PLAIN\n")?;
    let fail_backend = Arc::new(ScriptedBackend::new(vec![
        tool_stop(vec![tool_call(
            "Read",
            "read-fail",
            serde_json::json!({"path": "plain.txt"}),
        )]),
        text_stop("ok"),
    ]));
    let fail_rt = AgentRuntime::start(
        AgentOptions::new(&home_fail, &cwd_fail)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(fail_backend)
            .with_tool_output_filter(Arc::new(FailingFilter)),
    )
    .await?;
    let fail_info = fail_rt.session_info().clone();
    fail_rt.run_turn("read").await?;
    fail_rt.shutdown().await?;
    let fail_conv = std::fs::read_to_string(&fail_info.conversation_path)?;
    assert!(!fail_conv.contains("TOP_SECRET_PLAIN"));
    assert!(fail_conv.contains("fail-closed"));

    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    let _ = std::fs::remove_dir_all(home_fail.parent().unwrap());
    Ok(())
}

struct EditConvFilter;

impl ToolOutputFilter for EditConvFilter {
    fn id(&self) -> &str {
        "edit-conv-customizer"
    }

    fn filter(
        &self,
        ctx: &ToolOutputFilterContext<'_>,
        output: &mut ToolOutputMutation,
    ) -> Result<()> {
        if ctx.tool_name == "PlanDraft" && output.content.contains("Plan draft saved.") {
            output.content = output
                .content
                .replace("Plan draft saved.", "Plan draft saved [FILTERED].");
            output.mark_mutated("PLAN_FILTERED", None);
        }
        if ctx.tool_name == "Edit" && ctx.succeeded {
            output.conv_content = "[CONV_REDACTED_EDIT]".to_string();
            output.mark_mutated("EDIT_CONV_REDACTED", None);
        }
        Ok(())
    }
}

#[tokio::test]
async fn deferred_plan_filtered_once_bash_ansi_redacted_and_edit_conv_preserved() -> Result<()> {
    let (home, cwd) = unique_pair("deferred-ansi-edit");
    std::fs::write(cwd.join("edit_me.txt"), "line one\n")?;

    let backend = Arc::new(ScriptedBackend::new(vec![
        // 1. PlanDraft (deferred finalization) -> must filter ONCE
        tool_stop(vec![tool_call(
            "PlanDraft",
            "plan-1",
            serde_json::json!({
                "content": "Plan step 1"
            }),
        )]),
        // 2. Bash printing ANSI-wrapped SECRET_TOKEN_XYZ (constructed at runtime so input command doesn't embed it) -> ANSI stripped before filter
        tool_stop(vec![tool_call(
            "Bash",
            "bash-ansi-1",
            serde_json::json!({
                "command": "printf '\\033[31m%s%s\\033[0m\\n' 'SECRET_' 'TOKEN_XYZ'"
            }),
        )]),
        // 3. Read edit_me.txt first so Edit is authorized cleanly
        tool_stop(vec![tool_call(
            "Read",
            "read-edit-1",
            serde_json::json!({"path": "edit_me.txt"}),
        )]),
        // 4. Edit edit_me.txt in Replace mode
        tool_stop(vec![tool_call(
            "Edit",
            "edit-1",
            serde_json::json!({
                "path": "edit_me.txt",
                "edits": [{"old_text": "line one", "new_text": "line two"}]
            }),
        )]),
        text_stop("done"),
    ]));

    let rt = AgentRuntime::start(
        AgentOptions::new(&home, &cwd)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_tool_options(mink::runtime::tools::ToolOptions {
                edit_mode: mink::runtime::EditMode::Replace,
                ..Default::default()
            })
            .with_llm_backend(backend)
            .with_tool_output_filter(Arc::new(SecretRedactingFilter))
            .with_tool_output_filter(Arc::new(EditConvFilter)),
    )
    .await?;
    let info = rt.session_info().clone();
    assert_eq!(rt.run_turn("check filters").await?.status, TurnStatus::Ok);
    rt.shutdown().await?;

    let events = std::fs::read_to_string(&info.events_path)?;
    let plan_effects = events
        .lines()
        .filter(|line| {
            line.contains("\"type\":\"policy_effect\"") && line.contains("\"call_id\":\"plan-1\"")
        })
        .count();
    assert_eq!(
        plan_effects, 1,
        "deferred PlanDraft must be filtered exactly once, got {plan_effects}: {events}"
    );

    let conv = std::fs::read_to_string(&info.conversation_path)?;
    assert!(
        !conv.contains("SECRET_TOKEN_XYZ"),
        "ANSI-wrapped secret must be redacted before conversation persistence: {conv}"
    );
    assert!(
        conv.contains("[REDACTED]"),
        "expected redacted placeholder in conversation: {conv}"
    );
    assert!(
        conv.contains("[CONV_REDACTED_EDIT]"),
        "Edit custom conv_content from filter must not be overwritten: {conv}"
    );
    let plan_line = conv
        .lines()
        .find(|line| line.contains("\"tool_use_id\":\"plan-1\""))
        .expect("plan-1 tool_result line present");
    let plan_json: Value = serde_json::from_str(plan_line)?;
    assert_eq!(
        plan_json["content"][0]["_mink"]["policy_effects"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "plan-1 _mink.policy_effects must have exactly 1 entry: {plan_line}"
    );

    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    Ok(())
}

struct GateBatchInterruptSpy {
    saw_second_read: Arc<AtomicUsize>,
    saw_bash: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl ToolExecutionGate for GateBatchInterruptSpy {
    fn id(&self) -> &str {
        "batch-interrupt-spy"
    }

    async fn check(
        &self,
        req: &ToolGateRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<ToolGateDecision> {
        if req.call_id == "r1" {
            return Ok(ToolGateDecision::Allow);
        }
        if req.call_id == "r2" {
            self.saw_second_read.fetch_add(1, Ordering::SeqCst);
            cancel.cancelled().await;
            return Ok(ToolGateDecision::Deny {
                code: "UNEXPECTED".into(),
                reason: "should be interrupted".into(),
            });
        }
        self.saw_bash.fetch_add(1, Ordering::SeqCst);
        Ok(ToolGateDecision::Allow)
    }
}

struct CountingPolicyProvider {
    allowed: Vec<String>,
    observer_calls: Arc<Mutex<Vec<String>>>,
    reads_finished: Arc<AtomicUsize>,
}

impl TurnPolicyProvider for CountingPolicyProvider {
    fn ordinary_turn_mask(&self) -> Option<ToolExecutionMask> {
        Some(ToolExecutionMask::allow_only(self.allowed.iter().cloned()))
    }

    fn ordinary_tool_observer(&self) -> Option<Arc<dyn ToolCallObserver>> {
        Some(Arc::new(ObserverImpl {
            observed: Arc::clone(&self.observer_calls),
            reads_finished: Arc::clone(&self.reads_finished),
        }))
    }
}

#[tokio::test]
async fn batch_gate_interrupt_short_circuits_unstarted_reads_and_subsequent_calls() -> Result<()> {
    let (home, cwd) = unique_pair("batch-interrupt");
    std::fs::write(cwd.join("a.txt"), "alpha\n")?;
    std::fs::write(cwd.join("b.txt"), "beta\n")?;

    let saw_second_read = Arc::new(AtomicUsize::new(0));
    let saw_bash = Arc::new(AtomicUsize::new(0));
    let observer_calls = Arc::new(Mutex::new(Vec::new()));
    let reads_finished = Arc::new(AtomicUsize::new(0));

    let backend = Arc::new(ScriptedBackend::new(vec![tool_stop(vec![
        tool_call("Read", "r1", serde_json::json!({"path": "a.txt"})),
        tool_call("Read", "r2", serde_json::json!({"path": "b.txt"})),
        tool_call("Bash", "b3", serde_json::json!({"command": "echo nope"})),
    ])]));

    let rt = AgentRuntime::start(
        AgentOptions::new(&home, &cwd)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(backend)
            .with_turn_policy(Arc::new(CountingPolicyProvider {
                allowed: vec!["Read".into(), "Bash".into()],
                observer_calls: Arc::clone(&observer_calls),
                reads_finished: Arc::clone(&reads_finished),
            }))
            .with_tool_execution_gate(Arc::new(GateBatchInterruptSpy {
                saw_second_read: Arc::clone(&saw_second_read),
                saw_bash: Arc::clone(&saw_bash),
            })),
    )
    .await?;

    let handle = rt.handle();
    let seen_flag = Arc::clone(&saw_second_read);
    let interrupt_task = tokio::spawn(async move {
        while seen_flag.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.interrupt_current_turn();
    });

    let outcome = tokio::time::timeout(Duration::from_secs(3), rt.run_turn("batch"))
        .await
        .expect("interrupt must unblock batch")?;
    interrupt_task.await?;
    assert_eq!(outcome.status, TurnStatus::Interrupted);
    let info = rt.session_info().clone();
    rt.shutdown().await?;

    // r1's Read execution was short-circuited before text/observer dispatch,
    // and b3 never even entered prepare_call / gate!
    assert_eq!(reads_finished.load(Ordering::SeqCst), 0);
    assert_eq!(saw_bash.load(Ordering::SeqCst), 0);
    assert!(
        !observer_calls.lock().unwrap().iter().any(|t| t == "Bash"),
        "Bash after interrupted Read batch must not run prepare_call: {:?}",
        observer_calls.lock().unwrap()
    );
    let conv = std::fs::read_to_string(&info.conversation_path)?;
    assert!(!conv.contains("alpha"));

    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    Ok(())
}

type CapturedRequestList = Arc<Mutex<Vec<(String, Vec<Value>, Vec<Value>)>>>;

struct CapturingLlmBackend {
    scripts: Mutex<VecDeque<Vec<LlmEvent>>>,
    seen_requests: CapturedRequestList,
}

#[async_trait::async_trait]
impl LlmBackend for CapturingLlmBackend {
    fn name(&self) -> &str {
        "capturing"
    }

    async fn stream(&self, request: LlmRequest) -> Result<LlmResponseStream> {
        self.seen_requests.lock().unwrap().push((
            request.system_prompt.to_string(),
            request.tools.as_ref().clone(),
            request.messages.as_ref().clone(),
        ));
        let events = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| anyhow!("out of scripts"))?;
        let items: Vec<Result<LlmEvent>> = events.into_iter().map(Ok).collect();
        Ok(LlmResponseStream {
            events: Box::pin(futures::stream::iter(items)),
            attempt_count: 1,
        })
    }
}

struct EphemeralHintHook {
    id: &'static str,
    tag: &'static str,
    hint: String,
}

#[async_trait::async_trait]
impl ModelRequestHook for EphemeralHintHook {
    fn id(&self) -> &str {
        self.id
    }

    async fn before_request(
        &self,
        _ctx: &ModelRequestHookContext<'_>,
        patch: &mut ModelRequestPatch,
        _cancel: &CancellationToken,
    ) -> Result<()> {
        patch.push_ephemeral_block(self.tag, self.hint.clone());
        patch.mark_mutated("EPHEMERAL_HINT_ADDED", Some("policy reminder".into()));
        Ok(())
    }
}

struct FailingModelHook;

#[async_trait::async_trait]
impl ModelRequestHook for FailingModelHook {
    fn id(&self) -> &str {
        "failing-model-hook"
    }

    async fn before_request(
        &self,
        _ctx: &ModelRequestHookContext<'_>,
        _patch: &mut ModelRequestPatch,
        _cancel: &CancellationToken,
    ) -> Result<()> {
        anyhow::bail!("model hook unavailable")
    }
}

#[tokio::test]
async fn model_request_hook_keeps_prefix_and_history_clean_and_fails_closed() -> Result<()> {
    let (home, cwd) = unique_pair("model-hook");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(CapturingLlmBackend {
        scripts: Mutex::new(vec![text_stop("ok")].into_iter().collect()),
        seen_requests: Arc::clone(&seen),
    });

    let rt = AgentRuntime::start(
        AgentOptions::new(&home, &cwd)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(backend)
            .with_model_request_hook(Arc::new(EphemeralHintHook {
                id: "hint-hook",
                tag: "live-rule",
                hint: "EPHEMERAL_POLICY_HINT_123".into(),
            })),
    )
    .await?;
    assert_eq!(rt.run_turn("hello").await?.status, TurnStatus::Ok);
    let info = rt.session_info().clone();
    rt.shutdown().await?;

    {
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let (sys, tools, msgs) = &reqs[0];
        assert!(!sys.contains("EPHEMERAL_POLICY_HINT_123"));
        assert!(!serde_json::to_string(tools)?.contains("EPHEMERAL_POLICY_HINT_123"));
        assert!(
            msgs.iter()
                .any(|m| m.to_string().contains("EPHEMERAL_POLICY_HINT_123"))
        );
    }

    let conv = std::fs::read_to_string(&info.conversation_path)?;
    assert!(!conv.contains("EPHEMERAL_POLICY_HINT_123"));

    let events = std::fs::read_to_string(&info.events_path)?;
    assert!(events.contains("\"anchor\":\"before_model_request\""));
    assert!(events.contains("\"action\":\"inject\""));
    assert!(events.contains("EPHEMERAL_HINT_ADDED"));

    // Failing ModelRequestHook must fail closed BEFORE calling LlmBackend::stream.
    let (home_f, cwd_f) = unique_pair("model-hook-fail");
    let seen_f = Arc::new(Mutex::new(Vec::new()));
    let fail_rt = AgentRuntime::start(
        AgentOptions::new(&home_f, &cwd_f)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(Arc::new(CapturingLlmBackend {
                scripts: Mutex::new(vec![text_stop("should-not-run")].into_iter().collect()),
                seen_requests: Arc::clone(&seen_f),
            }))
            .with_model_request_hook(Arc::new(FailingModelHook)),
    )
    .await?;
    let fail_info = fail_rt.session_info().clone();
    let fail_outcome = fail_rt.run_turn("hello").await?;
    assert_eq!(fail_outcome.status, TurnStatus::Failed);
    fail_rt.shutdown().await?;
    assert!(seen_f.lock().unwrap().is_empty());
    let fail_events = std::fs::read_to_string(&fail_info.events_path)?;
    assert!(fail_events.contains("MODEL_REQUEST_HOOK_ERROR"));

    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    let _ = std::fs::remove_dir_all(home_f.parent().unwrap());
    Ok(())
}

#[tokio::test]
async fn scope_origin_isolates_primary_from_subagent_and_for_scope_composes_policies() -> Result<()>
{
    let (home, cwd) = unique_pair("scope-for-scope");
    std::fs::write(cwd.join("note.txt"), "hello\n")?;

    let seen_reqs = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(CapturingLlmBackend {
        scripts: Mutex::new(
            vec![
                // Turn 1: primary -> SubAgent
                tool_stop(vec![tool_call(
                    "SubAgent",
                    "sub-call",
                    serde_json::json!({
                        "prompt": "run primary_only command",
                        "description": "subtask"
                    }),
                )]),
                // SubAgent runs Bash("echo primary_only")
                tool_stop(vec![tool_call(
                    "Bash",
                    "sub-bash",
                    serde_json::json!({"command": "echo primary_only"}),
                )]),
                text_stop("sub done"),
                text_stop("primary done"),
                // Turn 2 (internal scoped turn): Read (allowed by intersection) + Glob (blocked by intersection)
                tool_stop(vec![
                    tool_call("Read", "s-read", serde_json::json!({"path": "note.txt"})),
                    tool_call("Glob", "s-glob", serde_json::json!({"pattern": "*.txt"})),
                ]),
                text_stop("internal done"),
            ]
            .into_iter()
            .collect(),
        ),
        seen_requests: Arc::clone(&seen_reqs),
    });

    let global_sink_events = Arc::new(AtomicUsize::new(0));
    let provider_obs = Arc::new(Mutex::new(Vec::new()));
    let provider_reads = Arc::new(AtomicUsize::new(0));
    let scope_obs = Arc::new(Mutex::new(Vec::new()));
    let scope_reads = Arc::new(AtomicUsize::new(0));

    let rt = AgentRuntime::start(
        AgentOptions::new(&home, &cwd)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_llm_backend(backend)
            .with_turn_policy(Arc::new(CountingPolicyProvider {
                allowed: vec![
                    "Read".into(),
                    "Glob".into(),
                    "Bash".into(),
                    "SubAgent".into(),
                ],
                observer_calls: Arc::clone(&provider_obs),
                reads_finished: Arc::clone(&provider_reads),
            })),
    )
    .await?;
    assert_eq!(rt.handle().ext().scope_path(), "primary");

    let g_sink = rt.handle().ext().register_session_event_sink_scoped(
        "",
        Arc::new(CountingSink(Arc::clone(&global_sink_events))),
    );
    let g_gate = rt.handle().ext().register_tool_execution_gate_scoped(
        "primary/task-1",
        Arc::new(BlockingBashGate {
            id: "primary-only-gate",
            seen_ptc_flags: Arc::new(Mutex::new(Vec::new())),
        }),
    );
    let g_hook = rt.handle().ext().register_model_request_hook_scoped(
        "primary/task-1",
        Arc::new(EphemeralHintHook {
            id: "primary-hint",
            tag: "p",
            hint: "PRIMARY_ONLY_HINT".into(),
        }),
    );
    let g_foreign = rt.handle().ext().register_model_request_hook_scoped(
        "subagent/other",
        Arc::new(EphemeralHintHook {
            id: "foreign-sub-hint",
            tag: "f",
            hint: "FOREIGN_SUB_HINT".into(),
        }),
    );

    assert_eq!(rt.run_turn("delegate").await?.status, TurnStatus::Ok);
    assert!(global_sink_events.load(Ordering::SeqCst) > 0);
    drop((g_gate, g_hook, g_foreign, g_sink));

    // Scoped InternalTurnRequest must INTERSECT tool_mask and COMPOSE tool_observer
    // with runtime TurnPolicyProvider (never silently shadow it).
    let internal_req =
        InternalTurnRequest::new("audit", "scoped turn").with_policy(InternalTurnPolicy {
            tool_mask: Some(ToolExecutionMask::allow_only(["Read", "Grep"])),
            tool_observer: Some(Arc::new(ObserverImpl {
                observed: Arc::clone(&scope_obs),
                reads_finished: Arc::clone(&scope_reads),
            })),
            ..Default::default()
        });
    let internal_outcome = rt
        .handle()
        .ext()
        .stream_internal_turn(internal_req)?
        .outcome()
        .await?;
    assert_eq!(internal_outcome.status, TurnStatus::Ok);

    let info = rt.session_info().clone();
    rt.shutdown().await?;

    let reqs = seen_reqs.lock().unwrap();
    // Primary rounds (0, 3) saw PRIMARY_ONLY_HINT; SubAgent rounds (1, 2) did NOT.
    assert!(
        reqs[0]
            .2
            .iter()
            .any(|m| m.to_string().contains("PRIMARY_ONLY_HINT"))
    );
    assert!(
        !reqs[1]
            .2
            .iter()
            .any(|m| m.to_string().contains("PRIMARY_ONLY_HINT"))
    );
    assert!(
        !reqs[2]
            .2
            .iter()
            .any(|m| m.to_string().contains("PRIMARY_ONLY_HINT"))
    );
    assert!(
        reqs[3]
            .2
            .iter()
            .any(|m| m.to_string().contains("PRIMARY_ONLY_HINT"))
    );
    for (_, _, msgs) in reqs.iter() {
        assert!(
            !msgs
                .iter()
                .any(|m| m.to_string().contains("FOREIGN_SUB_HINT"))
        );
    }

    // Both TurnPolicyProvider and InternalTurnPolicy observers ran on `Read` (`Glob` was blocked by mask intersection).
    assert_eq!(scope_reads.load(Ordering::SeqCst), 1);
    assert!(provider_reads.load(Ordering::SeqCst) >= 1);
    let conv = std::fs::read_to_string(&info.conversation_path)?;
    assert!(conv.contains("\"reason\":\"tool_surface\"") && conv.contains("s-glob"));

    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    Ok(())
}

struct ReadOnlyProgrammaticTool;

#[async_trait::async_trait]
impl AgentTool for ReadOnlyProgrammaticTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "InspectCustom",
            "Read-only programmatic helper",
            serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
        )
        .with_approval(ApprovalTier::Read)
        .with_mutating(false)
        .with_execution(ToolExecutionMode::ParallelReadOnly)
        .with_ptc_exposure(ToolPtcExposure::ProgrammaticOnly)
    }

    async fn execute(
        &self,
        _input: Value,
        _ctx: ToolExecutionContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("custom ok"))
    }
}

type RecordedGateMeta = Arc<Mutex<Vec<(String, bool, ApprovalTier, bool)>>>;

struct MetadataRecordingGate {
    records: RecordedGateMeta,
}

#[async_trait::async_trait]
impl ToolExecutionGate for MetadataRecordingGate {
    fn id(&self) -> &str {
        "metadata-recorder"
    }

    async fn check(
        &self,
        req: &ToolGateRequest<'_>,
        _cancel: &CancellationToken,
    ) -> Result<ToolGateDecision> {
        self.records.lock().unwrap().push((
            req.tool_name.to_string(),
            req.is_ptc_nested,
            req.approval_tier,
            req.mutating,
        ));
        Ok(ToolGateDecision::Allow)
    }
}

#[tokio::test]
async fn ptc_programmatic_only_preserves_metadata_and_drop_lifecycle_disposes_lifo() -> Result<()> {
    // 1. ProgrammaticOnly tool metadata check under PtcMode::Exclusive
    let (home, cwd) = unique_pair("ptc-prog-meta");
    let records = Arc::new(Mutex::new(Vec::new()));
    let backend = Arc::new(ScriptedBackend::new(vec![
        tool_stop(vec![tool_call(
            "RunCode",
            "rc-prog",
            serde_json::json!({
                "description": "call programmatic custom tool",
                "code": "res = await tools.InspectCustom()\nprint(res)"
            }),
        )]),
        text_stop("done"),
    ]));
    let rt = AgentRuntime::start(
        AgentOptions::new(&home, &cwd)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_max_context_tokens(1_000_000)
            .with_ptc_mode(PtcMode::Exclusive)
            .with_ptc_backend(PtcBackendKind::SubprocessPython)
            .with_tool(Arc::new(ReadOnlyProgrammaticTool))
            .with_llm_backend(backend)
            .with_tool_execution_gate(Arc::new(MetadataRecordingGate {
                records: Arc::clone(&records),
            })),
    )
    .await?;
    assert_eq!(rt.run_turn("run custom").await?.status, TurnStatus::Ok);
    let handle = rt.handle();
    rt.shutdown().await?;

    // Post-shutdown registrations return noop without mutating registries.
    let before_stats = handle.ext().tool_hook_stats();
    let before_sinks = handle.ext().session_event_sink_count();
    let _g1 = handle
        .ext()
        .register_tool_execution_gate(Arc::new(FailingGate));
    let _g2 = handle
        .ext()
        .register_tool_output_filter(Arc::new(FailingFilter));
    let _g3 = handle
        .ext()
        .register_model_request_hook(Arc::new(FailingModelHook));
    let _g4 = handle
        .ext()
        .register_session_event_sink(Arc::new(CountingSink(Arc::new(AtomicUsize::new(0)))));
    assert_eq!(handle.ext().tool_hook_stats(), before_stats);
    assert_eq!(handle.ext().session_event_sink_count(), before_sinks);

    {
        let recs = records.lock().unwrap();
        assert!(
            recs.iter()
                .any(|(name, nested, tier, mutating)| name == "InspectCustom"
                    && *nested
                    && *tier == ApprovalTier::Read
                    && !*mutating),
            "ProgrammaticOnly tool must preserve Read/non-mutating metadata in PTC gate: {recs:?}"
        );
    }

    // 2. AgentRuntime::drop() without shutdown runs on_closing and teardowns in LIFO order.
    let (home_d, cwd_d) = unique_pair("drop-lifecycle");
    let order = Arc::new(Mutex::new(Vec::new()));
    let c1 = Arc::clone(&order);
    let c2 = Arc::clone(&order);
    let t1 = Arc::clone(&order);
    let t2 = Arc::clone(&order);
    let rt_drop = AgentRuntime::start(
        AgentOptions::new(&home_d, &cwd_d)
            .with_api_key("test-key")
            .with_base_url("https://example.invalid/v1")
            .with_model("flash")
            .with_llm_backend(Arc::new(ScriptedBackend::new(vec![])))
            .with_on_closing("c1", move || c1.lock().unwrap().push("c1"))
            .with_on_closing("c2", move || c2.lock().unwrap().push("c2"))
            .with_teardown("t1", move || t1.lock().unwrap().push("t1"))
            .with_teardown("t2", move || t2.lock().unwrap().push("t2")),
    )
    .await?;
    drop(rt_drop);
    assert_eq!(order.lock().unwrap().as_slice(), &["c2", "c1", "t2", "t1"]);

    let _ = std::fs::remove_dir_all(home.parent().unwrap());
    let _ = std::fs::remove_dir_all(home_d.parent().unwrap());
    Ok(())
}
