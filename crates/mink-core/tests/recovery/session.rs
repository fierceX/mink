use super::*;
use mink::runtime::HumanInput;
#[tokio::test]
async fn old_writer() {
    let f = Fixture::new("old_writer");
    let a = AgentRuntime::start(f.opts("test-one")).await.unwrap();
    let h = a.handle();
    a.shutdown().await.unwrap();
    let b = AgentRuntime::start(f.opts("test-one")).await.unwrap();
    let hb = b.handle();
    let n = hb.ext().conversation_lines().await.unwrap().len();
    assert!(h.backfill_session_title("stale").await.is_err());
    assert!(h.ext().write_artifact("probe", "old", "stale").is_err());
    assert!(h.ext().sync_conversation().await.is_err());
    let r = h
        .ext()
        .append_internal_tail("stale".into(), "test", serde_json::Value::Null)
        .await;
    assert_eq!(n, hb.ext().conversation_lines().await.unwrap().len());
    b.shutdown().await.unwrap();
    let c = AgentRuntime::start(f.opts("test-one")).await.unwrap();
    assert_eq!(
        n,
        c.handle().ext().conversation_lines().await.unwrap().len()
    );
    c.shutdown().await.unwrap();
    assert!(r.is_err());
}
#[tokio::test]
async fn old_inbox() {
    let f = Fixture::new("old_inbox");
    let a = AgentRuntime::start(f.opts("test-two")).await.unwrap();
    let h = a.handle();
    let inbox = h.input_inbox().clone();
    let (_, s) = h
        .stream_input(HumanInput {
            request_id: "one".into(),
            text: "abc".into(),
            attachment_ids: vec![],
            target_turn_id: None,
        })
        .unwrap();
    drop(s);
    a.shutdown().await.unwrap();
    let e = inbox.entries()[0].clone();
    let b = AgentRuntime::start(f.opts("test-two")).await.unwrap();
    let hb = b.handle();
    let rb = hb
        .input_inbox()
        .update("one", e.revision, Some("newer".into()));
    let ra = inbox.update("one", e.revision, Some("older".into()));
    b.shutdown().await.unwrap();
    let c = AgentRuntime::start(f.opts("test-two")).await.unwrap();
    assert_eq!(c.handle().input_inbox().entries()[0].input.text, "newer");
    c.shutdown().await.unwrap();
    assert!(rb.is_ok() && ra.is_err());
}
#[tokio::test]
async fn cancelled_shutdown() {
    let f = Fixture::new("cancelled_shutdown");
    let a = AgentRuntime::start(f.opts("test-three")).await.unwrap();
    let h = a.handle();
    let mut shutdown = Box::pin(a.shutdown());
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(shutdown.as_mut().poll(cx).is_pending()))
            .await
    );
    drop(shutdown);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            if let Ok(rt) = AgentRuntime::start(f.opts("test-three")).await {
                rt.shutdown().await.unwrap();
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown must finish while the handle is still retained");
    assert!(h.ext().is_closed());
}
use mink::runtime::CancellationToken;
use mink::runtime::tools::*;
struct Mock(AtomicUsize, bool);
#[async_trait::async_trait]
impl LlmBackend for Mock {
    fn name(&self) -> &str {
        "mock"
    }
    async fn stream(&self, _: LlmRequest) -> anyhow::Result<LlmResponseStream> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        let mut events = Vec::new();
        if n == 1 {
            events.push(Ok(LlmEvent::Text(LlmTextEvent {
                content: "done".into(),
            })));
        } else {
            let id = if self.1 || n == 0 {
                "same"
            } else {
                "different"
            };
            events.push(Ok(LlmEvent::ToolCall(LlmToolCallEvent {
                name: "Read".into(),
                id: id.into(),
                input_json: serde_json::json!({"path":"missing-file"}),
                fields: [("path".into(), "missing-file".into())].into(),
                parse_error: None,
                raw_arguments_digest: None,
            })));
        }
        events.push(Ok(LlmEvent::Stop(LlmStopEvent {
            reason: if n == 1 { "end_turn" } else { "tool_use" }.into(),
        })));
        Ok(LlmResponseStream {
            events: Box::pin(futures::stream::iter(events)),
            attempt_count: 1,
        })
    }
}
struct Gate(AtomicUsize, tokio::sync::Notify);
#[async_trait::async_trait]
impl ToolExecutionGate for Gate {
    fn id(&self) -> &str {
        "probe"
    }
    async fn check(
        &self,
        _: &ToolGateRequest<'_>,
        _: &CancellationToken,
    ) -> anyhow::Result<ToolGateDecision> {
        if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
            self.1.notify_one();
            std::future::pending::<()>().await;
        }
        Ok(ToolGateDecision::Allow)
    }
}
#[tokio::test]
async fn recover_crashed_tool_batch() {
    for same in [false, true] {
        let case = format!("case-{same}");
        if std::env::var("MINK_TEST_TOOL_CRASH_CHILD").as_deref() == Ok(&case) {
            let gate = Arc::new(Gate(AtomicUsize::new(0), tokio::sync::Notify::new()));
            let f = std::mem::ManuallyDrop::new(Fixture(std::env::current_dir().unwrap()));
            let a = AgentRuntime::start(
                f.opts(&case)
                    .with_llm_backend(Arc::new(Mock(AtomicUsize::new(0), same)))
                    .with_tool_execution_gate(gate.clone()),
            )
            .await
            .unwrap();
            a.run_turn("read the missing file").await.unwrap();
            let s = a
                .handle()
                .stream_turn("read the missing file again")
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), gate.1.notified())
                .await
                .unwrap();
            let _stream = s;
            std::process::exit(75);
        }
        if std::env::var("MINK_TEST_TOOL_CRASH_CHILD").is_ok() {
            continue;
        }
        let f = Fixture::new(&case);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .current_dir(&f.0)
            .env("MINK_TEST_TOOL_CRASH_CHILD", &case)
            .args([
                "--exact",
                "session::recover_crashed_tool_batch",
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(75));
        let b = AgentRuntime::start(f.opts(&case)).await.unwrap();
        let lines = b.handle().ext().conversation_lines().await.unwrap();
        let blocks: Vec<_> = lines
            .iter()
            .flat_map(|v| v["content"].as_array().into_iter().flatten())
            .filter_map(|v| v["type"].as_str())
            .collect();
        assert_eq!(blocks.iter().filter(|v| **v == "tool_use").count(), 2);
        assert_eq!(
            blocks.iter().filter(|v| **v == "tool_result").count(),
            2,
            "reused={same}"
        );
        assert_eq!(
            lines.last().unwrap()["content"][0]["_mink"]["status"]["state"],
            "interrupted"
        );
        let dir = b.session_info().session_dir();
        b.shutdown().await.unwrap();
        let report = mink::runtime::SessionReader::new(&dir)
            .integrity_check()
            .unwrap();
        assert_eq!(
            report.status,
            mink::runtime::IntegrityStatus::NeedsReview,
            "{report:?}"
        );
        assert!(report.findings.iter().any(|f| f.code == "outcome_unknown"));
        let c = AgentRuntime::start(f.opts(&case)).await.unwrap();
        let lines2 = c.handle().ext().conversation_lines().await.unwrap();
        assert_eq!(lines, lines2);
        c.shutdown().await.unwrap();
    }
}
#[tokio::test]
async fn torn_multibyte_tail_and_event_repair() {
    let f = Fixture::new("tails");
    let a = AgentRuntime::start(f.opts("tails")).await.unwrap();
    let path = a.session_info().conversation_path.clone();
    let events = a.session_info().events_path.clone();
    a.shutdown().await.unwrap();
    std::fs::write(&path, b"{\"role\":\"user\",\"content\":\"\xe4\xb8").unwrap();
    std::fs::write(&events, b"{\"type\":").unwrap();
    let b = AgentRuntime::start(f.opts("tails")).await.unwrap();
    assert!(
        b.handle()
            .ext()
            .conversation_lines()
            .await
            .unwrap()
            .is_empty()
    );
    b.handle()
        .ext()
        .emit_extension_event("probe", serde_json::Value::Null);
    b.shutdown().await.unwrap();
    assert!(std::fs::read(&path).unwrap().is_empty());
    assert!(
        std::fs::read_to_string(events)
            .unwrap()
            .lines()
            .all(|l| serde_json::from_str::<serde_json::Value>(l).is_ok())
    );
}

#[tokio::test]
async fn incompatible_format_refuses_before_tail_repair() {
    let f = Fixture::new("format");
    let a = AgentRuntime::start(f.opts("format").with_project_scoped_sessions())
        .await
        .unwrap();
    let dir = a.session_info().session_dir();
    a.shutdown().await.unwrap();
    let path = dir.join("conversation.jsonl");
    std::fs::write(&path, b"{").unwrap();
    let healthy = AgentRuntime::start(
        f.opts("format")
            .with_project_scoped_sessions()
            .with_session(SessionPolicy::UseOrCreate("healthy".into())),
    )
    .await
    .unwrap();
    healthy.shutdown().await.unwrap();
    let catalog = mink::runtime::session::SessionCatalog::new(f.0.join("format"), &f.0);
    for format in [
        r#"{"version":99}"#,
        r#"{"version":1}"#,
        r#"{"version":2,"required_features":["future"]}"#,
    ] {
        std::fs::write(dir.join("session-format.json"), format).unwrap();
        let listed = catalog.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].alias.as_deref(), Some("healthy"));
        let err = AgentRuntime::start(
            f.opts("format")
                .with_project_scoped_sessions()
                .with_session(SessionPolicy::Resume("format".into())),
        )
        .await
        .err()
        .unwrap();
        assert!(
            format!("{err:#}").contains("unsupported session format"),
            "{err:#}"
        );
        assert!(
            AgentRuntime::start(f.opts("format").with_project_scoped_sessions())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
    }
}
#[tokio::test]
async fn invalid_interior_is_not_repaired() {
    let f = Fixture::new("interior");
    let a = AgentRuntime::start(f.opts("interior")).await.unwrap();
    let path = a.session_info().conversation_path.clone();
    a.shutdown().await.unwrap();
    let data = b"\n{bad}\n{\"role\":\"user\",\"content\":\"x\"}\n{";
    std::fs::write(&path, data).unwrap();
    let error = AgentRuntime::start(f.opts("interior"))
        .await
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("conversation.jsonl") && error.contains("line 2"),
        "{error}"
    );
    assert_eq!(std::fs::read(path).unwrap(), data);
}

#[tokio::test]
async fn unmarked_session_is_rejected_and_snapshot_versions_precede_recovery() {
    let f = Fixture::new("legacy");
    let a = AgentRuntime::start(f.opts("legacy")).await.unwrap();
    let dir = a.session_info().session_dir();
    a.shutdown().await.unwrap();
    let marker = dir.join("session-format.json");
    std::fs::remove_file(&marker).unwrap();
    assert!(AgentRuntime::start(f.opts("legacy")).await.is_err());
    assert!(!marker.exists());
    std::fs::write(&marker, r#"{"version":2}"#).unwrap();
    let history = dir.join("conversation.jsonl");
    for name in ["todos.json", "plan-transaction.json"] {
        std::fs::write(&history, b"{").unwrap();
        std::fs::write(dir.join(name), r#"{"version":99}"#).unwrap();
        assert!(AgentRuntime::start(f.opts("legacy")).await.is_err());
        assert_eq!(std::fs::read(&history).unwrap(), b"{");
        std::fs::remove_file(dir.join(name)).unwrap();
    }
}

struct ExitAfterRead;
impl ToolOutputFilter for ExitAfterRead {
    fn id(&self) -> &str {
        "exit-after-read"
    }
    fn filter(
        &self,
        _: &ToolOutputFilterContext<'_>,
        output: &mut ToolOutputMutation,
    ) -> anyhow::Result<()> {
        assert!(output.content.contains("probe-payload"));
        std::process::exit(77);
    }
}

#[tokio::test]
async fn interrupted_tool_output_and_teardown_do_not_replay() -> anyhow::Result<()> {
    const CHILD: &str = "MINK_TEST_EXIT_AFTER_READ";
    if let Ok(case) = std::env::var(CHILD) {
        let f = std::mem::ManuallyDrop::new(Fixture(std::env::current_dir()?));
        let mut opts = f
            .opts(&case)
            .with_llm_backend(Arc::new(Mock(AtomicUsize::new(0), true)));
        if case == "output" {
            opts = opts.with_tool_output_filter(Arc::new(ExitAfterRead));
        } else {
            opts = opts.with_teardown("exit", || std::process::exit(78));
        }
        let a = AgentRuntime::start(opts).await?;
        a.run_turn("read the file").await?;
        a.shutdown().await?;
        panic!("interruption missed")
    }
    for (case, code) in [("output", 77), ("teardown", 78)] {
        let f = Fixture::new(case);
        std::fs::write(f.0.join("missing-file"), "probe-payload")?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .current_dir(&f.0)
            .env(CHILD, case)
            .args([
                "--exact",
                "session::interrupted_tool_output_and_teardown_do_not_replay",
                "--nocapture",
            ])
            .status()?;
        assert_eq!(child.code(), Some(code));
        let mut previous = None;
        for _ in 0..2 {
            let model = Arc::new(Mock(AtomicUsize::new(0), true));
            let a = AgentRuntime::start(f.opts(case).with_llm_backend(model.clone())).await?;
            let dir = a.session_info().session_dir();
            a.shutdown().await?;
            assert_eq!(model.0.load(Ordering::SeqCst), 0);
            let report = mink::runtime::SessionReader::new(&dir).integrity_check()?;
            assert_eq!(
                report.findings.iter().any(|f| f.code == "outcome_unknown"),
                case == "output",
                "{report:?}"
            );
            assert!(
                report.status <= mink::runtime::IntegrityStatus::NeedsReview,
                "{report:?}"
            );
            let data = std::fs::read(dir.join("conversation.jsonl"))?;
            if case == "teardown" {
                let turns = std::fs::read_to_string(dir.join("turns.jsonl"))?;
                assert_eq!(turns.lines().count(), 1);
            }
            if let Some(last) = previous {
                assert_eq!(last, data)
            }
            previous = Some(data);
        }
    }
    Ok(())
}

#[tokio::test]
async fn offline_metadata_respects_the_active_owner() -> anyhow::Result<()> {
    use mink::runtime::session::{SessionPaths, SessionSeed, ensure_metadata};
    let f = Fixture::new("offline-title");
    let runtime = AgentRuntime::start(f.opts("metadata")).await?;
    let info = runtime.session_info();
    let paths = SessionPaths::from_session_dir(&info.session_id, info.session_dir());
    let before = std::fs::read(&paths.metadata)?;
    let seed = SessionSeed {
        first_prompt: Some("unowned".into()),
        ..Default::default()
    };
    let result = ensure_metadata(&paths, &f.0, seed.clone()).await;
    runtime.shutdown().await?;
    assert!(result.is_err());
    assert_eq!(std::fs::read(&paths.metadata)?, before);
    ensure_metadata(&paths, &f.0, seed).await?;
    let after: serde_json::Value = serde_json::from_slice(&std::fs::read(&paths.metadata)?)?;
    assert_eq!(after["first_prompt"], "unowned");
    Ok(())
}

struct RejectStartup;
impl mink::runtime::PostInitHook for RejectStartup {
    fn run(&self, _: &mink::runtime::PostInitContext<'_>) -> anyhow::Result<()> {
        anyhow::bail!("injected startup failure")
    }
}

#[tokio::test]
async fn failed_start_does_not_block_healthy_resume() -> anyhow::Result<()> {
    use mink::runtime::SessionLayout::*;
    for layout in [ProjectScoped, HomeScoped, Direct, Isolated] {
        let f = Fixture::new("startup-isolation");
        let opts = |name: &str| {
            let home = if layout == Isolated {
                f.0.join(name)
            } else {
                f.0.clone()
            };
            AgentOptions::new(home, &f.0)
                .with_session_layout(layout)
                .with_session(SessionPolicy::UseOrCreate(name.into()))
        };
        let good = AgentRuntime::start(opts("healthy")).await?;
        let id = good.session_info().session_id.clone();
        let history = good.session_info().session_dir().join("conversation.jsonl");
        good.shutdown().await?;
        let before = std::fs::read(&history)?;
        let error =
            AgentRuntime::start(opts("second").with_post_init_hook(Arc::new(RejectStartup)))
                .await
                .err()
                .unwrap();
        assert!(
            error.to_string().contains("injected startup failure"),
            "{layout:?}: {error}"
        );
        let resumed =
            AgentRuntime::start(opts("healthy").with_session(SessionPolicy::Resume(id.clone())))
                .await?;
        assert_eq!(resumed.session_info().session_id, id);
        resumed.shutdown().await?;
        assert_eq!(std::fs::read(&history)?, before);
    }
    Ok(())
}

#[tokio::test]
async fn failed_start_cleans_up_unpublished_directory_and_allows_retry() -> anyhow::Result<()> {
    fn has_initializing_marker(dir: &std::path::Path) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_name() == ".mink-initializing" {
                return true;
            }
            if path.is_dir() && has_initializing_marker(&path) {
                return true;
            }
        }
        false
    }

    use mink::runtime::SessionLayout::*;
    for layout in [ProjectScoped, HomeScoped, Direct] {
        let f = Fixture::new("startup-retry-cleanup");
        let opts = |name: &str| {
            AgentOptions::new(&f.0, &f.0)
                .with_session_layout(layout)
                .with_session(SessionPolicy::UseOrCreate(name.into()))
        };
        let error =
            AgentRuntime::start(opts("retry-me").with_post_init_hook(Arc::new(RejectStartup)))
                .await
                .err()
                .unwrap();
        assert!(
            error.to_string().contains("injected startup failure"),
            "{layout:?}: {error}"
        );
        assert!(
            !has_initializing_marker(&f.0),
            "{layout:?}: failed start left .mink-initializing behind"
        );
        if layout == HomeScoped || layout == Direct {
            assert!(
                !f.0.join("retry-me").exists() && !f.0.join("sessions/retry-me").exists(),
                "{layout:?}: failed start left unpublished directory behind"
            );
        }
        let runtime = AgentRuntime::start(opts("retry-me")).await?;
        runtime.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn unpublished_directory_is_isolated_after_exit_but_corruption_still_fails_closed()
-> anyhow::Result<()> {
    struct Exit;
    impl mink::runtime::PostInitHook for Exit {
        fn run(&self, _: &mink::runtime::PostInitContext<'_>) -> anyhow::Result<()> {
            std::process::exit(71)
        }
    }
    let opts = |home: &std::path::Path, policy| {
        AgentOptions::new(home, home)
            .with_direct_sessions()
            .with_session(policy)
    };
    if std::env::var_os("MINK_TEST_EXIT_AT_INIT").is_some() {
        AgentRuntime::start(
            opts(
                &std::env::current_dir()?,
                SessionPolicy::UseOrCreate("partial".into()),
            )
            .with_post_init_hook(Arc::new(Exit)),
        )
        .await?;
        panic!("hook did not exit");
    }
    let f = Fixture::new("startup-exit");
    let healthy = || opts(&f.0, SessionPolicy::Resume("healthy".into()));
    AgentRuntime::start(opts(&f.0, SessionPolicy::UseOrCreate("healthy".into())))
        .await?
        .shutdown()
        .await?;
    let status = std::process::Command::new(std::env::current_exe()?)
        .current_dir(&f.0).env("MINK_TEST_EXIT_AT_INIT", "1")
        .args(["--exact", "session::unpublished_directory_is_isolated_after_exit_but_corruption_still_fails_closed"]).status()?;
    assert_eq!(status.code(), Some(71));
    let dir = f.0.join("partial");
    assert!(dir.join(".mink-initializing").is_file());
    assert!(!f.0.join("healthy/.mink-initializing").exists());
    for policy in [
        SessionPolicy::ContinueLatest,
        SessionPolicy::Resume("healthy".into()),
    ] {
        let rt = AgentRuntime::start(opts(&f.0, policy)).await?;
        assert_eq!(rt.session_info().session_id, "healthy");
        rt.shutdown().await?;
    }
    for policy in [
        SessionPolicy::Resume("partial".into()),
        SessionPolicy::UseOrCreate("partial".into()),
    ] {
        assert!(AgentRuntime::start(opts(&f.0, policy)).await.is_err());
    }
    assert!(!dir.join("session.json").exists());
    std::fs::write(dir.join("session-format.json"), r#"{"version":2}"#)?;
    std::fs::write(dir.join("session.json"), "{broken")?;
    assert!(AgentRuntime::start(healthy()).await.is_err());
    assert_eq!(std::fs::read(dir.join("session.json"))?, b"{broken");
    std::fs::remove_file(dir.join("session.json"))?;
    std::fs::write(dir.join("conversation.jsonl"), b"{}\n")?;
    assert!(AgentRuntime::start(healthy()).await.is_err());
    std::fs::write(dir.join("conversation.jsonl"), b"")?;
    std::fs::write(dir.join("session-format.json"), r#"{"version":2}"#)?;
    AgentRuntime::start(healthy()).await?.shutdown().await?;
    std::fs::write(dir.join("session-format.json"), r#"{"version":1}"#)?;
    assert!(AgentRuntime::start(healthy()).await.is_err());
    Ok(())
}

#[tokio::test]
async fn cancelled_initialization_does_not_hide_unmarked_damage() -> anyhow::Result<()> {
    use std::task::Poll;
    let f = Fixture::new("startup-cancel");
    let opts = |policy| {
        AgentOptions::new(&f.0, &f.0)
            .with_direct_sessions()
            .with_session(policy)
    };
    AgentRuntime::start(opts(SessionPolicy::UseOrCreate("healthy".into())))
        .await?
        .shutdown()
        .await?;
    let partial = f.0.join("cancelled");
    {
        // Cancel at the first await after reserving the session name. Do not
        // use a sleep or depend on an executor scheduling the canceller first.
        let mut start = std::pin::pin!(AgentRuntime::start(opts(SessionPolicy::UseOrCreate(
            "cancelled".into()
        ))));
        std::future::poll_fn(|cx| {
            assert!(start.as_mut().poll(cx).is_pending());
            if partial.join(".mink-initializing").is_file() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }
    assert!(!partial.join("session.json").exists());
    let resume = || opts(SessionPolicy::Resume("healthy".into()));
    AgentRuntime::start(resume()).await?.shutdown().await?;
    // Missing metadata alone must never turn a directory into an unpublished one.
    std::fs::remove_file(partial.join(".mink-initializing"))?;
    let error = AgentRuntime::start(resume()).await.err().unwrap();
    assert!(
        error.to_string().contains("session metadata missing"),
        "{error}"
    );
    Ok(())
}

#[tokio::test]
async fn startup_lifecycle_disposes_once_in_reverse_order_across_normal_error_cancel_and_restart() {
    use std::sync::{Arc, Mutex};
    use std::task::Poll;

    struct Installed(Arc<Mutex<Vec<&'static str>>>, bool);
    impl mink::runtime::PostInitHook for Installed {
        fn run(&self, _: &mink::runtime::PostInitContext<'_>) -> anyhow::Result<()> {
            self.0.lock().unwrap().push("installed");
            if self.1 {
                anyhow::bail!("post init failed")
            }
            Ok(())
        }
    }

    fn wire_lifecycle(
        mut options: AgentOptions,
        events: Arc<Mutex<Vec<&'static str>>>,
        fail_hook: bool,
    ) -> AgentOptions {
        options = options.with_post_init_hook(Arc::new(Installed(events.clone(), fail_hook)));
        let closing = events.clone();
        options.add_on_closing("close", move || closing.lock().unwrap().push("close"));
        for name in ["first", "last"] {
            let log = events.clone();
            options.add_teardown(name, move || log.lock().unwrap().push(name));
        }
        options
    }

    let expected = ["installed", "close", "last", "first"];

    // 1. Normal start + shutdown
    let f_normal = Fixture::new("lifecycle-normal");
    let normal_events = Arc::new(Mutex::new(Vec::new()));
    AgentRuntime::start(wire_lifecycle(
        f_normal.opts("startup"),
        normal_events.clone(),
        false,
    ))
    .await
    .unwrap()
    .shutdown()
    .await
    .unwrap();
    assert_eq!(*normal_events.lock().unwrap(), expected);

    // 2. Explicit error in PostInitHook
    let f_err = Fixture::new("lifecycle-err");
    let err_events = Arc::new(Mutex::new(Vec::new()));
    assert!(
        AgentRuntime::start(wire_lifecycle(
            f_err.opts("startup"),
            err_events.clone(),
            true
        ))
        .await
        .is_err()
    );
    assert_eq!(*err_events.lock().unwrap(), expected);

    // 3. Cancellation after PostInitHook during AgentRuntime::start
    let f_cancel = Fixture::new("cancel-hooks");
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut start = Box::pin(AgentRuntime::start(wire_lifecycle(
        f_cancel.opts("startup"),
        events.clone(),
        false,
    )));
    std::future::poll_fn(|cx| {
        assert!(start.as_mut().poll(cx).is_pending());
        if events.lock().unwrap().is_empty() {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    drop(start);
    assert_eq!(*events.lock().unwrap(), expected);

    // 4. Cancellation after PostInitHook during SessionRestart::start keeps lease recoverable
    let f_restart = Fixture::new("cancel-restart-hooks");
    let rt = AgentRuntime::start(f_restart.opts("startup"))
        .await
        .unwrap();
    let sid = rt.session_info().session_id.clone();
    let mut restart = rt.shutdown_for_restart().await.unwrap();
    let restart_events = Arc::new(Mutex::new(Vec::new()));
    let resume_opts = |with_hooks: bool| {
        let opts = AgentOptions::new(f_restart.0.join("startup"), &f_restart.0)
            .with_session(SessionPolicy::Resume(sid.clone()));
        if with_hooks {
            wire_lifecycle(opts, restart_events.clone(), false)
        } else {
            opts
        }
    };
    {
        let mut restarting = Box::pin(restart.start(resume_opts(true)));
        std::future::poll_fn(|cx| {
            assert!(restarting.as_mut().poll(cx).is_pending());
            if restart_events.lock().unwrap().is_empty() {
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }
    assert_eq!(*restart_events.lock().unwrap(), expected);
    restart
        .start(resume_opts(false))
        .await
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}
