use super::*;

#[tokio::test]
async fn sub_agent_recursion_is_rejected_without_running_child() -> anyhow::Result<()> {
    let h = harness_with("sub-recursion", true, 300).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("nested task".into());
    let runner: SubAgentRunner = Arc::new(|_, _| {
        Box::pin(async {
            panic!("runner must not execute when recursion is blocked");
        })
    });
    let processed = coordinator.process_with_runner(vec![result], runner).await;
    assert_eq!(processed.len(), 1);
    assert!(processed[0].content.contains("exceeds sub_agent_max_depth"));
    assert!(!processed[0].succeeded());
    Ok(())
}

#[tokio::test]
async fn sub_agent_success_formats_result_and_records_usage() -> anyhow::Result<()> {
    let h = harness_with("sub-success", false, 300).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("task".into());
    let runner: SubAgentRunner = Arc::new(|_, _| {
        Box::pin(async {
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: "child thought".into(),
                text: "child text".into(),
                usage: crate::session::stats::Stats {
                    agent_request_count: 2,
                    total_input_tokens: 10,
                    total_output_tokens: 5,
                    total_cache_read_tokens: 3,
                    total_cache_creation_tokens: 1,
                    ..Default::default()
                },
            }
        })
    });
    let processed = coordinator.process_with_runner(vec![result], runner).await;

    assert_eq!(processed.len(), 1);
    assert!(processed[0].content.contains("] ok (in=10, out=5)"));
    assert!(processed[0].content.contains("child text"));
    assert!(!processed[0].content.contains("Thinking:"));
    assert!(processed[0].succeeded());
    let metadata = processed[0]
        .state_metadata
        .as_ref()
        .expect("sub-agent metadata");
    assert_eq!(metadata["sub_agent"]["status"], "ok");
    assert_eq!(metadata["sub_agent"]["stop_reason"], "completed");
    assert_eq!(metadata["sub_agent"]["label"], "task");
    assert_eq!(metadata["sub_agent"]["depth"], 1);
    assert_eq!(metadata["sub_agent"]["input_tokens"], 10);
    assert_eq!(metadata["sub_agent"]["output_tokens"], 5);
    let stats = h.ctx.stores.stats.snapshot().await;
    assert_eq!(stats.sub_agent_request_count, 1);
    assert_eq!(stats.agent_request_count, 2);
    assert_eq!(stats.total_input_tokens, 10);
    assert_eq!(stats.total_output_tokens, 5);
    Ok(())
}

#[tokio::test]
async fn sub_agent_runner_panic_is_reported_as_failed_result() -> anyhow::Result<()> {
    let h = harness_with("sub-panic", false, 300).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("panic task".into());
    let runner: SubAgentRunner = Arc::new(|_, _| {
        Box::pin(async {
            panic!("panic from test runner");
        })
    });
    let processed = coordinator.process_with_runner(vec![result], runner).await;

    assert_eq!(processed.len(), 1);
    assert!(processed[0].content.contains("] failed (in=0, out=0)"));
    assert!(
        processed[0]
            .content
            .contains("sub_agent_error: task panicked: panic from test runner"),
        "{}",
        processed[0].content
    );
    assert!(!processed[0].succeeded());
    assert!(
        h.display
            .info
            .lock()
            .unwrap()
            .iter()
            .any(|msg| msg.starts_with("error:[sub-agent ") && msg.contains("failed")),
        "{:?}",
        h.display.info.lock().unwrap()
    );
    Ok(())
}

#[tokio::test]
async fn sub_agent_runner_sync_panic_is_reported_as_failed_result() -> anyhow::Result<()> {
    let h = harness_with("sub-sync-panic", false, 300).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("sync panic task".into());
    let runner: SubAgentRunner = Arc::new(|_, _| {
        panic!("sync panic from test runner");
    });
    let processed = coordinator.process_with_runner(vec![result], runner).await;

    assert_eq!(processed.len(), 1);
    assert!(processed[0].content.contains("] failed (in=0, out=0)"));
    assert!(
        processed[0]
            .content
            .contains("sub_agent_error: task panicked: sync panic from test runner"),
        "{}",
        processed[0].content
    );
    Ok(())
}

#[tokio::test]
async fn sub_agent_timeout_reports_task_phase() -> anyhow::Result<()> {
    let h = harness_with("sub-timeout", false, 1).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("slow task".into());
    let runner: SubAgentRunner = Arc::new(|_, _| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: "late".into(),
                usage: Default::default(),
            }
        })
    });
    let processed = coordinator.process_with_runner(vec![result], runner).await;
    assert!(
        processed[0].content.contains("] timed_out (in="),
        "{}",
        processed[0].content
    );
    assert!(
        processed[0]
            .content
            .contains("sub_agent_timeout phase=setup"),
        "{}",
        processed[0].content
    );
    assert!(!processed[0].succeeded());
    let metadata = processed[0]
        .state_metadata
        .as_ref()
        .expect("timeout metadata");
    assert_eq!(metadata["sub_agent"]["usage_known"], false);
    assert!(metadata["sub_agent"].get("elapsed_known").is_none());
    assert!(
        metadata["sub_agent"]["elapsed_ms"].as_u64().unwrap() <= 1200,
        "timeout elapsed must exclude the 250ms grace: {}",
        metadata["sub_agent"]["elapsed_ms"]
    );
    Ok(())
}

#[tokio::test]
async fn setup_timeout_cancels_before_grace_and_removes_partial_directory() -> anyhow::Result<()> {
    let h = harness_with("sub-setup-cleanup", false, 1).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("slow setup".into());
    let dir = std::env::temp_dir().join(format!(
        "mink-subagent-setup-cleanup-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let observed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runner_dir = dir.clone();
    let runner_observed = observed.clone();
    let runner: SubAgentRunner = Arc::new(move |_, spec| {
        let dir = runner_dir.clone();
        let observed = runner_observed.clone();
        Box::pin(async move {
            std::fs::create_dir_all(&dir).unwrap();
            spec.cancel.cancelled().await;
            let _ = std::fs::remove_dir_all(&dir);
            observed.store(true, std::sync::atomic::Ordering::SeqCst);
            SubAgentResult {
                status: SubAgentStatus::Failed,
                stop_reason: SubAgentStopReason::Error,
                diagnostic: Some("cancelled during setup".into()),
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: String::new(),
                usage: Default::default(),
            }
        })
    });
    let processed = coordinator.process_with_runner(vec![result], runner).await;
    assert!(
        processed[0]
            .content
            .contains("sub_agent_timeout phase=setup"),
        "{}",
        processed[0].content
    );
    assert!(
        observed.load(std::sync::atomic::Ordering::SeqCst),
        "the setup runner must observe cancellation before the timeout result is published"
    );
    assert!(
        !dir.exists(),
        "setup cancellation must remove the partial directory"
    );
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn twenty_one_sub_agents_queue_and_complete_in_input_order() -> anyhow::Result<()> {
    let h = harness_with("sub-queue", false, 10).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut calls = Vec::new();
    for idx in 0..21 {
        let mut result = internal_result("SubAgent");
        result.spawns_sub_agent = true;
        result.sub_agent_prompt = Some(format!("task {idx}"));
        calls.push(result);
    }
    let runner: SubAgentRunner = Arc::new(|_, spec| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: format!("done {}", spec.prompt),
                usage: Default::default(),
            }
        })
    });
    let processed = coordinator.process_with_runner(calls, runner).await;
    assert_eq!(processed.len(), 21);
    for (idx, result) in processed.iter().enumerate() {
        assert!(result.succeeded(), "slot {idx}: {}", result.content);
        assert!(
            result.content.contains(&format!("done task {idx}")),
            "slot {idx}: {}",
            result.content
        );
        assert!(!result.content.contains("limit_reached"));
    }
    Ok(())
}

#[tokio::test]
async fn sub_agent_batch_admits_at_most_twenty_children_at_once() -> anyhow::Result<()> {
    let h = harness_with("sub-concurrency", false, 30).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut calls = Vec::new();
    for idx in 0..21 {
        let mut result = internal_result("SubAgent");
        result.spawns_sub_agent = true;
        result.sub_agent_prompt = Some(format!("task {idx}"));
        calls.push(result);
    }
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let runner_active = active.clone();
    let runner_max = max_active.clone();
    let runner: SubAgentRunner = Arc::new(move |_, spec| {
        let active = runner_active.clone();
        let max_active = runner_max.clone();
        Box::pin(async move {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_active.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(150)).await;
            active.fetch_sub(1, Ordering::SeqCst);
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: format!("done {}", spec.prompt),
                usage: Default::default(),
            }
        })
    });
    let processed = coordinator.process_with_runner(calls, runner).await;
    assert_eq!(processed.len(), 21);
    for (idx, result) in processed.iter().enumerate() {
        assert!(result.succeeded(), "slot {idx}: {}", result.content);
    }
    assert_eq!(max_active.load(Ordering::SeqCst), 20);
    Ok(())
}

#[tokio::test]
async fn sub_agent_executor_with_mock_llm_captures_child_output() -> anyhow::Result<()> {
    let llm = Arc::new(MockLlmBackend::new(
        "flash",
        vec![vec![
            Ok(Event::Text(TextEvent {
                content: "child answer".into(),
            })),
            Ok(Event::Usage(UsageEvent {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_input_tokens: 3,
                cache_creation_input_tokens: 1,
            })),
            Ok(Event::Stop(StopEvent {
                reason: "end_turn".into(),
            })),
        ]],
    ));
    let h = harness_with_backend("sub-executor-mock", llm.clone()).await?;
    h.ctx.stores.store.add_user("parent context").await?;
    let parent = h.ctx.clone();
    let executor = SubAgentExecutor::new(
        parent.clone(),
        "sub_mock".into(),
        true,
        parent.config.clone(),
    )
    .await?;
    let result = executor.execute("child task".into()).await;
    assert_eq!(result.status, SubAgentStatus::Succeeded);
    assert_eq!(result.text, "child answer");
    assert!(
        result.thinking.is_empty(),
        "unexpected thinking: {}",
        result.thinking
    );
    assert_eq!(h.ctx.stores.store.lines().await?.len(), 1);
    let records = h.ctx.stores.usage.all_records()?;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, crate::session::usage::UsageKind::SubAgent);
    assert_eq!(records[0].origin_session_id, "sub_mock");
    Ok(())
}

#[tokio::test]
#[ignore = "requires MINK_REAL_API=1 and DEEPSEEK_API_KEY"]
async fn real_deepseek_api_smoke_streams_response() -> anyhow::Result<()> {
    if std::env::var("MINK_REAL_API").ok().as_deref() != Some("1") {
        eprintln!("skipping real API regression: set MINK_REAL_API=1");
        return Ok(());
    }
    let api_key = match std::env::var("DEEPSEEK_API_KEY") {
        Ok(value) if !value.trim().is_empty() => value,
        _ => {
            eprintln!("skipping real API regression: DEEPSEEK_API_KEY is not set");
            return Ok(());
        }
    };
    let h = harness("real-api").await?;
    let base_url = std::env::var("DEEPSEEK_BASE_URL")
        .unwrap_or_else(|_| "https://api.deepseek.com/v1".to_string());
    let api_url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let messages = vec![json!({"role":"user","content":"Reply with one short word: pong"})];
    let response = OpenAiCompatibleBackend::deepseek_defaults()
        .stream(LlmRequest {
            purpose: LlmPurpose::Agent,
            model: "deepseek-v4-flash".into(),
            model_alias: Some("flash".into()),
            api_url,
            api_key,
            system_prompt: "You are a concise regression smoke test.".into(),
            messages: Arc::new(messages),
            tools: Arc::new(Vec::new()),
            max_tokens: h.ctx.max_tokens(),
            cancel: h.ctx.cancel.clone(),
            verbose: h.ctx.verbose(),
            display: h.ctx.io.display.clone(),
        })
        .await?;
    let mut stream = response.events;
    let mut saw_text = false;
    let mut saw_stop = false;
    while let Some(event) = futures::StreamExt::next(&mut stream).await {
        match event? {
            Event::Text(text) if !text.content.trim().is_empty() => saw_text = true,
            Event::Stop(_) => {
                saw_stop = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_text, "real API stream did not yield text");
    assert!(saw_stop, "real API stream did not yield stop");
    Ok(())
}

#[tokio::test]
async fn interrupted_child_reports_interrupted_not_success() -> anyhow::Result<()> {
    let h = harness_with("child-interrupt-status", false, 30).await?;
    let child = SubAgentExecutor::new(
        h.ctx.clone(),
        "interrupted-child".into(),
        false,
        h.ctx.config.clone(),
    )
    .await?;
    h.ctx.interrupt.trigger();

    let result = tokio::time::timeout(Duration::from_secs(3), child.execute("task".into()))
        .await
        .expect("interrupted child must return promptly");

    assert_eq!(
        result.status,
        SubAgentStatus::Interrupted,
        "interrupted child must report Interrupted, got {:?}",
        result
    );
    Ok(())
}

#[tokio::test]
async fn coordinator_maps_sub_agent_terminal_states_to_tool_status() -> anyhow::Result<()> {
    use crate::tools::metadata::{ToolFailureKind, ToolStatus};

    let cases = [
        (SubAgentStatus::Interrupted, ToolStatus::Interrupted),
        (
            SubAgentStatus::TimedOut,
            ToolStatus::Failed(ToolFailureKind::Timeout),
        ),
        (
            SubAgentStatus::Failed,
            ToolStatus::Failed(ToolFailureKind::Unknown),
        ),
        (SubAgentStatus::Succeeded, ToolStatus::Succeeded),
    ];
    for (terminal, expected) in cases {
        let h = harness_with("child-status-map", false, 30).await?;
        let coordinator = SubAgentCoordinator::new(h.ctx.clone());
        let mut result = internal_result("SubAgent");
        result.spawns_sub_agent = true;
        result.sub_agent_prompt = Some("task".into());
        let runner: SubAgentRunner = Arc::new(move |_, _| {
            Box::pin(async move {
                SubAgentResult {
                    status: terminal,
                    stop_reason: SubAgentStopReason::Error,
                    diagnostic: None,
                    elapsed_ms: 0,
                    usage_known: true,
                    elapsed_known: true,
                    thinking: String::new(),
                    text: "child output".into(),
                    usage: Default::default(),
                }
            })
        });
        let processed = coordinator.process_with_runner(vec![result], runner).await;
        assert_eq!(processed.len(), 1);
        assert_eq!(
            processed[0].status, expected,
            "terminal {terminal:?} mapped incorrectly: {}",
            processed[0].content
        );
    }
    Ok(())
}

#[tokio::test]
async fn interrupt_wakes_pending_subagent_collection() -> anyhow::Result<()> {
    let h = harness_with("pending-sub-interrupt", false, 30).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("pending".into());

    // Deterministic phase barrier: the runner signals it is parked, so the
    // assertion does not guess the start moment with a sleep.
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_runner = entered.clone();
    let runner: SubAgentRunner = Arc::new(move |_, _| {
        let entered = entered_runner.clone();
        Box::pin(async move {
            entered.notify_one();
            futures::future::pending::<SubAgentResult>().await
        })
    });

    let mut task =
        tokio::spawn(async move { coordinator.process_with_runner(vec![result], runner).await });
    tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
    h.ctx.interrupt.trigger();

    let completed = tokio::time::timeout(Duration::from_millis(800), &mut task).await;
    let processed = match completed {
        Ok(Ok(processed)) => processed,
        Ok(Err(error)) => panic!("collection task failed: {error}"),
        Err(_) => {
            task.abort();
            let _ = task.await;
            panic!("collection did not observe interrupt while a child remained pending");
        }
    };
    assert_eq!(processed.len(), 1);
    assert_eq!(
        processed[0].status,
        crate::tools::metadata::ToolStatus::Interrupted,
        "pending children must map interrupt to Interrupted, not ToolFailed"
    );
    assert!(
        processed[0].signals.is_empty(),
        "capacity failure signal leaked"
    );
    assert!(!processed[0].content.contains("limit_reached"));
    let metadata = processed[0]
        .state_metadata
        .as_ref()
        .expect("pending result metadata");
    assert_eq!(metadata["sub_agent"]["status"], "cancelled");
    assert_eq!(metadata["sub_agent"]["stop_reason"], "aborted");
    assert_eq!(metadata["sub_agent"]["label"], "pending");
    assert_eq!(metadata["sub_agent"]["depth"], 1);
    assert_eq!(metadata["sub_agent"]["usage_known"], false);
    assert_eq!(metadata["sub_agent"]["elapsed_known"], false);
    Ok(())
}

#[tokio::test]
async fn runtime_cancel_wakes_pending_subagent_collection() -> anyhow::Result<()> {
    let h = harness_with("pending-sub-cancel", false, 30).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("pending".into());

    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_runner = entered.clone();
    let runner: SubAgentRunner = Arc::new(move |_, _| {
        let entered = entered_runner.clone();
        Box::pin(async move {
            entered.notify_one();
            futures::future::pending::<SubAgentResult>().await
        })
    });

    let mut task =
        tokio::spawn(async move { coordinator.process_with_runner(vec![result], runner).await });
    tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
    h.ctx.cancel.cancel();

    let completed = tokio::time::timeout(Duration::from_millis(800), &mut task).await;
    if completed.is_err() {
        task.abort();
        let _ = task.await;
    }
    assert!(
        completed.is_ok(),
        "collection did not observe runtime cancel while a child remained pending"
    );
    Ok(())
}

#[tokio::test]
async fn dropping_collection_releases_pending_subagent_task() -> anyhow::Result<()> {
    struct NotifyOnDrop(Arc<tokio::sync::Notify>);
    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    let h = harness_with("pending-sub-drop", false, 30).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("pending".into());

    let entered = Arc::new(tokio::sync::Notify::new());
    let released = Arc::new(tokio::sync::Notify::new());
    let runner_entered = entered.clone();
    let runner_released = released.clone();
    let runner: SubAgentRunner = Arc::new(move |_, _| {
        let entered = runner_entered.clone();
        let released = runner_released.clone();
        Box::pin(async move {
            let _guard = NotifyOnDrop(released);
            entered.notify_one();
            futures::future::pending::<SubAgentResult>().await
        })
    });

    let task =
        tokio::spawn(async move { coordinator.process_with_runner(vec![result], runner).await });
    tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;
    task.abort();
    let _ = task.await;

    tokio::time::timeout(Duration::from_secs(2), released.notified())
        .await
        .expect("aborted collection must release the spawned child task");
    Ok(())
}

#[tokio::test]
async fn sub_agent_results_follow_input_order_and_count_usage_per_child() -> anyhow::Result<()> {
    let h = harness_with("sub-order", false, 30).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut normal = internal_result("Read");
    normal.content = "read ok".into();
    let mut first = internal_result("SubAgent");
    first.spawns_sub_agent = true;
    first.sub_agent_prompt = Some("slow".into());
    let mut second = internal_result("SubAgent");
    second.spawns_sub_agent = true;
    second.sub_agent_prompt = Some("fast".into());

    let runner: SubAgentRunner = Arc::new(|_, spec| {
        Box::pin(async move {
            let prompt = spec.prompt;
            let (delay, input_tokens) = if prompt == "slow" {
                (120, 10)
            } else {
                (10, 20)
            };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: format!("answer for {prompt}"),
                usage: crate::session::stats::Stats {
                    agent_request_count: 1,
                    total_input_tokens: input_tokens,
                    total_output_tokens: 1,
                    ..Default::default()
                },
            }
        })
    });

    let processed = coordinator
        .process_with_runner(vec![normal, first, second], runner)
        .await;

    assert_eq!(processed.len(), 3);
    assert_eq!(processed[0].tool_name, "Read");
    assert_eq!(processed[0].content, "read ok");
    assert!(
        processed[1].content.contains("answer for slow"),
        "{}",
        processed[1].content
    );
    assert!(
        processed[2].content.contains("answer for fast"),
        "{}",
        processed[2].content
    );
    assert!(processed.iter().all(|result| result.succeeded()));

    // Each child is accounted exactly once (completion order differs):
    // request_count counts children, token totals sum both.
    let stats = h.ctx.stores.stats.snapshot().await;
    assert_eq!(stats.sub_agent_request_count, 2);
    assert_eq!(stats.total_input_tokens, 30);
    assert_eq!(stats.total_output_tokens, 2);
    Ok(())
}

#[tokio::test]
async fn timed_out_child_does_not_reuse_parent_usage() -> anyhow::Result<()> {
    let h = harness_with("sub-timeout-parent-stats", false, 1).await?;
    h.ctx
        .stores
        .stats
        .record_usage(&crate::protocol::UsageEvent {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_input_tokens: 2,
            cache_creation_input_tokens: 1,
        })
        .await;
    let before = h.ctx.stores.stats.snapshot().await;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("slow task".into());
    let runner: SubAgentRunner = Arc::new(|_, _| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: "late".into(),
                usage: crate::session::stats::Stats {
                    agent_request_count: 99,
                    total_input_tokens: 999,
                    total_output_tokens: 999,
                    ..Default::default()
                },
            }
        })
    });
    let processed = coordinator.process_with_runner(vec![result], runner).await;
    assert!(!processed[0].succeeded());
    assert!(
        processed[0].content.contains("(in=0, out=0)"),
        "timeout usage must not inherit parent stats: {}",
        processed[0].content
    );
    let metadata = processed[0]
        .state_metadata
        .as_ref()
        .expect("sub-agent metadata");
    assert_eq!(metadata["sub_agent"]["input_tokens"], 0);
    assert_eq!(metadata["sub_agent"]["output_tokens"], 0);
    assert_eq!(metadata["sub_agent"]["usage_known"], false);
    assert!(metadata["sub_agent"].get("elapsed_known").is_none());
    let after = h.ctx.stores.stats.snapshot().await;
    assert_eq!(after.agent_request_count, before.agent_request_count);
    assert_eq!(after.total_input_tokens, before.total_input_tokens);
    assert_eq!(after.total_output_tokens, before.total_output_tokens);
    Ok(())
}

#[tokio::test]
async fn slow_child_timeout_does_not_cancel_its_sibling() -> anyhow::Result<()> {
    let h = harness_with("sub-slow-sibling", false, 1).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut slow = internal_result("SubAgent");
    slow.spawns_sub_agent = true;
    slow.sub_agent_prompt = Some("slow".into());
    let mut fast = internal_result("SubAgent");
    fast.spawns_sub_agent = true;
    fast.sub_agent_prompt = Some("fast".into());
    let runner: SubAgentRunner = Arc::new(|_, spec| {
        Box::pin(async move {
            if spec.prompt == "slow" {
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: format!("done {}", spec.prompt),
                usage: Default::default(),
            }
        })
    });
    let processed = coordinator
        .process_with_runner(vec![slow, fast], runner)
        .await;
    assert!(
        processed[0].content.contains("] timed_out"),
        "{}",
        processed[0].content
    );
    assert!(!processed[0].succeeded());
    assert!(processed[1].succeeded(), "{}", processed[1].content);
    assert!(processed[1].content.contains("done fast"));
    Ok(())
}

#[tokio::test]
async fn queued_child_gets_its_full_budget_after_admission() -> anyhow::Result<()> {
    let h = harness_with("sub-queue-budget", false, 2).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());
    let mut calls = Vec::new();
    for idx in 0..21 {
        let mut result = internal_result("SubAgent");
        result.spawns_sub_agent = true;
        result.sub_agent_prompt = Some(format!("task {idx}"));
        calls.push(result);
    }
    let runner: SubAgentRunner = Arc::new(|_, spec| {
        Box::pin(async move {
            // The twenty-first child waits for a permit (~500ms), then needs
            // 1.8s; the old shared 2s batch deadline would have killed it.
            let delay = if spec.prompt == "task 20" { 1800 } else { 500 };
            tokio::time::sleep(Duration::from_millis(delay)).await;
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: format!("done {}", spec.prompt),
                usage: Default::default(),
            }
        })
    });
    let processed = coordinator.process_with_runner(calls, runner).await;
    assert_eq!(processed.len(), 21);
    for (idx, result) in processed.iter().enumerate() {
        assert!(result.succeeded(), "slot {idx}: {}", result.content);
    }
    let elapsed = |idx: usize| {
        processed[idx]
            .state_metadata
            .as_ref()
            .and_then(|meta| meta["sub_agent"]["elapsed_ms"].as_u64())
            .expect("elapsed_ms")
    };
    // Permit starts the clock: the first wave runs ~500ms, while the queued
    // twenty-first child runs ~1800ms after admission. Use relative,
    // CI-tolerant bounds rather than pinning scheduler latency.
    assert!(elapsed(0) >= 300, "first={}", elapsed(0));
    assert!(elapsed(0) <= 1500, "first={}", elapsed(0));
    assert!(elapsed(20) >= 1500, "queued={}", elapsed(20));
    assert!(elapsed(20) <= 2500, "queued={}", elapsed(20));
    assert!(
        elapsed(20) > elapsed(0),
        "queued={} first={}",
        elapsed(20),
        elapsed(0)
    );
    Ok(())
}

#[tokio::test]
async fn nested_delegation_is_allowed_when_depth_budget_remains() -> anyhow::Result<()> {
    let h = harness_with_config(
        "sub-depth2",
        false,
        30,
        |config| {
            config.sub_agent_max_depth = 2;
        },
        None,
    )
    .await?;
    let child = SubAgentExecutor::new(
        h.ctx.clone(),
        "depth2-child".into(),
        false,
        h.ctx.config.clone(),
    )
    .await?;
    assert_eq!(child.context().delegation.sub_agent_depth, 1);
    assert!(
        child.context().tools.tool_surface.has("SubAgent"),
        "a child below the configured maximum must retain SubAgent"
    );

    let coordinator = SubAgentCoordinator::new(child.context().clone());
    let mut result = internal_result("SubAgent");
    result.spawns_sub_agent = true;
    result.sub_agent_prompt = Some("grandchild task".into());
    let runner: SubAgentRunner = Arc::new(|_, spec| {
        assert_eq!(spec.depth, 2);
        Box::pin(async move {
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: "grandchild done".into(),
                usage: Default::default(),
            }
        })
    });
    let processed = coordinator.process_with_runner(vec![result], runner).await;
    assert!(processed[0].succeeded(), "{}", processed[0].content);
    Ok(())
}

#[tokio::test]
async fn sub_agent_model_is_forwarded_and_invalid_values_do_not_spawn() -> anyhow::Result<()> {
    let h = harness_with("sub-model", false, 30).await?;
    let coordinator = SubAgentCoordinator::new(h.ctx.clone());

    let mut selected = internal_result("SubAgent");
    selected.spawns_sub_agent = true;
    selected.sub_agent_prompt = Some("task".into());
    selected.sub_agent_model = Some("pro".into());
    let runner: SubAgentRunner = Arc::new(|_, spec| {
        assert_eq!(spec.model.as_deref(), Some("pro"));
        Box::pin(async move {
            SubAgentResult {
                status: SubAgentStatus::Succeeded,
                stop_reason: SubAgentStopReason::Completed,
                diagnostic: None,
                elapsed_ms: 0,
                usage_known: true,
                elapsed_known: true,
                thinking: String::new(),
                text: "model ok".into(),
                usage: Default::default(),
            }
        })
    });
    let processed = coordinator
        .process_with_runner(vec![selected], runner)
        .await;
    assert!(processed[0].succeeded(), "{}", processed[0].content);

    let mut invalid = internal_result("SubAgent");
    invalid.spawns_sub_agent = true;
    invalid.sub_agent_prompt = Some("task".into());
    invalid.sub_agent_model = Some("not-a-configured-model".into());
    let runner: SubAgentRunner = Arc::new(|_, _| {
        panic!("an invalid model must not start a child");
    });
    let processed = coordinator.process_with_runner(vec![invalid], runner).await;
    assert_eq!(
        processed[0].status,
        crate::tools::metadata::ToolStatus::Failed(
            crate::tools::metadata::ToolFailureKind::ArgumentInvalid
        )
    );
    assert!(processed[0].content.contains("sub_agent_model_not_allowed"));
    assert_eq!(
        processed[0].failure_source,
        Some(crate::tools::metadata::ToolFailureSource::ModelFormat)
    );
    Ok(())
}

#[tokio::test]
async fn recursive_subagent_tree_anchors_fork_isolation_and_turns_projection() -> anyhow::Result<()>
{
    use crate::llm::client::{LlmBackend, LlmPurpose, LlmRequest, LlmResponseStream};
    use crate::protocol::{Event, StopEvent, TextEvent, UsageEvent};
    use crate::runtime::{AgentOptions, AgentRuntime, SessionPolicy, SessionReader};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TreeBackend {
        agent_calls: AtomicUsize,
        sub_calls: Mutex<std::collections::HashMap<String, usize>>,
    }

    #[async_trait::async_trait]
    impl LlmBackend for TreeBackend {
        fn name(&self) -> &str {
            "tree-backend"
        }

        async fn stream(&self, request: LlmRequest) -> anyhow::Result<LlmResponseStream> {
            let usage = UsageEvent {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
            };
            let events = match request.purpose {
                LlmPurpose::Agent => {
                    let round = self.agent_calls.fetch_add(1, Ordering::SeqCst);
                    if round == 0 {
                        vec![
                            Ok(Event::Text(TextEvent {
                                content: "先调研一下".into(),
                            })),
                            Ok(Event::ToolCall(tool_call(
                                "SubAgent",
                                "call_sub_fresh",
                                json!({"prompt": "run depth 1 fresh", "fork": false, "description": "fresh-d1"}),
                            ))),
                            Ok(Event::ToolCall(tool_call(
                                "SubAgent",
                                "call_sub_fork",
                                json!({"prompt": "run depth 1 fork", "fork": true, "description": "fork-d1"}),
                            ))),
                            Ok(Event::Stop(StopEvent {
                                reason: "tool_use".into(),
                            })),
                        ]
                    } else {
                        vec![
                            Ok(Event::Text(TextEvent {
                                content: "root final answer".into(),
                            })),
                            Ok(Event::Usage(usage)),
                            Ok(Event::Stop(StopEvent {
                                reason: "end_turn".into(),
                            })),
                        ]
                    }
                }
                LlmPurpose::SubAgent { session_id } => {
                    let mut counts = self.sub_calls.lock().unwrap();
                    let count = counts.entry(session_id.clone()).or_insert(0);
                    let idx = *count;
                    *count += 1;
                    drop(counts);

                    let last_user_text = request
                        .messages
                        .iter()
                        .rev()
                        .find_map(|m| {
                            (m.get("role").and_then(|v| v.as_str()) == Some("user"))
                                .then(|| m.get("content").and_then(|v| v.as_str()))
                                .flatten()
                        })
                        .unwrap_or("");

                    if idx == 0 && last_user_text.contains("depth 1 fresh") {
                        vec![
                            Ok(Event::ToolCall(tool_call(
                                "SubAgent",
                                "call_sub_d2",
                                json!({"prompt": "run depth 2", "fork": false, "description": "fresh-d2"}),
                            ))),
                            Ok(Event::Stop(StopEvent {
                                reason: "tool_use".into(),
                            })),
                        ]
                    } else {
                        vec![
                            Ok(Event::Text(TextEvent {
                                content: format!("reply from {session_id}"),
                            })),
                            Ok(Event::Usage(usage)),
                            Ok(Event::Stop(StopEvent {
                                reason: "end_turn".into(),
                            })),
                        ]
                    }
                }
                LlmPurpose::Compaction => unreachable!("no compaction expected"),
            };
            Ok(LlmResponseStream {
                events: Box::pin(futures::stream::iter(events)),
                attempt_count: 1,
            })
        }
    }

    let root_tmp = std::env::temp_dir().join(format!(
        "mink-tree-reg-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root_tmp);
    let home = root_tmp.join("home");
    let cwd = root_tmp.join("cwd");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&cwd)?;

    let backend = Arc::new(TreeBackend {
        agent_calls: AtomicUsize::new(0),
        sub_calls: Mutex::new(std::collections::HashMap::new()),
    });
    let options = AgentOptions::new(&home, &cwd)
        .with_direct_sessions()
        .with_session(SessionPolicy::New)
        .with_model("deepseek-chat")
        .with_sub_agent_max_depth(2)
        .with_sub_agent_timeout_secs(30)
        .with_log_events(true)
        .with_llm_backend(backend);

    let runtime = AgentRuntime::start(options).await?;
    let handle = runtime.handle();
    let root_dir = handle.session_info().session_dir().to_path_buf();
    let root_id = handle.session_info().session_id.clone();

    let outcome = handle.run_turn("delegate two levels").await?;
    assert!(outcome.text.contains("root final answer"));
    runtime.shutdown().await?;

    let reader = SessionReader::new(&root_dir);
    let root_turns = reader.turns()?;
    assert_eq!(root_turns.len(), 1);
    assert_eq!(root_turns[0].user, "delegate two levels");
    assert_eq!(root_turns[0].assistant, "root final answer");
    assert!(root_turns[0].intermediate_outputs.is_empty());
    assert_eq!(root_turns[0].subagents.len(), 2);

    let root_billing_id = &root_turns[0].billing_turn_id;
    let catalog = reader.subagent_catalog()?;
    assert_eq!(catalog.len(), 2);
    for entry in &catalog {
        assert_eq!(
            entry.parent_turn_id.as_deref(),
            Some(root_billing_id.as_str())
        );
        assert!(matches!(
            entry.parent_tool_use_id.as_deref(),
            Some("call_sub_fresh") | Some("call_sub_fork")
        ));
    }

    let tree = reader.tree()?;
    assert_eq!(tree.session_id, root_id);
    assert_eq!(tree.children.len(), 2);

    let fresh_d1 = tree
        .children
        .iter()
        .find(|n| {
            n.metadata
                .subagent
                .as_ref()
                .and_then(|s| s.label.as_deref())
                == Some("fresh-d1")
        })
        .expect("fresh-d1 child");
    let fork_d1 = tree
        .children
        .iter()
        .find(|n| {
            n.metadata
                .subagent
                .as_ref()
                .and_then(|s| s.label.as_deref())
                == Some("fork-d1")
        })
        .expect("fork-d1 child");
    assert_eq!(fresh_d1.children.len(), 1);
    let fresh_d2 = &fresh_d1.children[0];

    let root_usage = reader.directory().join("usage.jsonl");
    let usage_records = crate::session::usage::read_records(&root_usage)?;
    assert!(!usage_records.is_empty());
    let root_billing_id = &root_turns[0].billing_turn_id;
    assert!(
        usage_records
            .iter()
            .any(|r| r.billing_turn_id == *root_billing_id)
    );

    // Check causal anchors across all 3 levels.
    let d1_meta = fresh_d1.metadata.subagent.as_ref().unwrap();
    assert_eq!(d1_meta.root_session_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(
        d1_meta.parent_turn_id.as_deref(),
        Some(root_billing_id.as_str())
    );
    assert_eq!(
        d1_meta.parent_tool_use_id.as_deref(),
        Some("call_sub_fresh")
    );
    assert_eq!(d1_meta.fork_start_seq, None);

    let fork_meta = fork_d1.metadata.subagent.as_ref().unwrap();
    assert_eq!(fork_meta.root_session_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(
        fork_meta.parent_turn_id.as_deref(),
        Some(root_billing_id.as_str())
    );
    assert_eq!(
        fork_meta.parent_tool_use_id.as_deref(),
        Some("call_sub_fork")
    );
    assert!(fork_meta.fork_start_seq.is_some());

    let d2_meta = fresh_d2.metadata.subagent.as_ref().unwrap();
    assert_eq!(d2_meta.root_session_id.as_deref(), Some(root_id.as_str()));
    assert_eq!(
        d2_meta.parent_turn_id.as_deref(),
        Some(root_billing_id.as_str())
    );
    assert_eq!(d2_meta.parent_tool_use_id.as_deref(), Some("call_sub_d2"));

    // Usage records for depth-2 child also share root_billing_id.
    assert!(usage_records.iter().any(|r| {
        r.origin_session_id == fresh_d2.session_id && r.billing_turn_id == *root_billing_id
    }));

    // Verify fork child has its own turns.jsonl (not parent's) and read-only
    // backfill after deleting turns.jsonl only reconstructs the child's own turn.
    let fork_turns = SessionReader::new(&fork_d1.dir).turns()?;
    assert_eq!(fork_turns.len(), 1);
    assert_eq!(fork_turns[0].user, "run depth 1 fork");
    assert!(!fork_turns[0].user.contains("delegate two levels"));

    std::fs::remove_file(fork_d1.dir.join("turns.jsonl"))?;
    let fork_backfilled = SessionReader::new(&fork_d1.dir).turns()?;
    assert!(!fork_d1.dir.join("turns.jsonl").exists());
    assert_eq!(fork_backfilled.len(), 1);
    assert_eq!(fork_backfilled[0].user, "run depth 1 fork");
    assert_eq!(fork_backfilled[0].assistant, fork_turns[0].assistant);

    // Verify root read-only backfill matches live turns.jsonl.
    std::fs::remove_file(root_dir.join("turns.jsonl"))?;
    let root_backfilled = reader.turns()?;
    assert!(!root_dir.join("turns.jsonl").exists());
    assert_eq!(root_backfilled.len(), 1);
    assert_eq!(root_backfilled[0].user, root_turns[0].user);
    assert_eq!(root_backfilled[0].assistant, root_turns[0].assistant);
    assert_eq!(root_backfilled[0].subagents, root_turns[0].subagents);
    assert_eq!(root_backfilled[0].start_seq, root_turns[0].start_seq);
    assert_eq!(root_backfilled[0].end_seq, root_turns[0].end_seq);

    let _ = std::fs::remove_dir_all(&root_tmp);
    Ok(())
}
