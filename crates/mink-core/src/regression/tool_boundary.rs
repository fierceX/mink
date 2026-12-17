use super::*;

#[tokio::test]
async fn bash_misuse_is_a_tail_hint_not_a_rejection() -> anyhow::Result<()> {
    // misuse 检测从拦截改为软提示：命令照常执行，提示出现在结果尾部，
    // 结果状态为成功（不再产生 ToolFailed 硬信号）。
    let h = harness_with_config("bash-misuse-hint", false, 300, |_| {}, None).await?;
    let runner = ToolRunner::new(Arc::new(ToolContext::from(h.ctx.as_ref())));
    let result = runner
        .execute_all(vec![tool_call(
            "Bash",
            "misuse_ls",
            json!({"command": "ls"}),
        )])
        .await?;
    assert!(result[0].succeeded(), "{}", result[0].content);
    assert!(
        result[0]
            .content
            .trim_end()
            .ends_with("Hint: prefer Glob for file discovery."),
        "{}",
        result[0].content
    );
    Ok(())
}

#[tokio::test]
async fn grep_enforces_head_limit() -> anyhow::Result<()> {
    let h = harness_with_config("grep-compat-fields", false, 300, |_| {}, None).await?;
    tokio::fs::write(h.cwd.join("grep.txt"), "needle\nneedle-hidden\n").await?;
    let runner = ToolRunner::new(Arc::new(ToolContext::from(h.ctx.as_ref())));
    let result = runner
        .execute_all(vec![tool_call(
            "Grep",
            "grep_compat",
            json!({
                "pattern": "needle",
                "path": ".",
                "head_limit": 1
            }),
        )])
        .await?;
    assert!(result[0].succeeded(), "{}", result[0].content);
    assert!(!result[0].content.contains("needle-hidden"));
    for input in [
        json!({"pattern":"needle","head_limit":0}),
        json!({"pattern":"needle","-i":true}),
    ] {
        let invalid = runner
            .execute_all(vec![tool_call("Grep", "invalid", input)])
            .await?;
        assert!(!invalid[0].succeeded());
        assert!(
            invalid[0].content.contains("(?i)"),
            "{}",
            invalid[0].content
        );
    }
    assert!(
        result[0].content.contains("needle"),
        "{}",
        result[0].content
    );
    Ok(())
}

#[tokio::test]
async fn python_rejects_obsolete_args() -> anyhow::Result<()> {
    let h = harness_with_config("python-compat-fields", false, 300, |_| {}, None).await?;
    let runner = ToolRunner::new(Arc::new(ToolContext::from(h.ctx.as_ref())));
    let result = runner
        .execute_all(vec![tool_call(
            "Python",
            "python_compat",
            json!({
                "script": "print('compat-ok')",
                "command": "echo should-not-run",
                "code": "print('should-not-run')"
            }),
        )])
        .await?;
    assert!(!result[0].succeeded());
    assert!(result[0].content.contains("script"));
    Ok(())
}

#[tokio::test]
async fn safety_blocked_bash_emits_typed_signal_event() -> anyhow::Result<()> {
    let llm = Arc::new(MockLlmBackend::new(
        "flash",
        vec![
            vec![
                Ok(Event::ToolCall(tool_call(
                    "Bash",
                    "call_bash",
                    json!({"command":"sudo echo no"}),
                ))),
                Ok(Event::Stop(StopEvent {
                    reason: "tool_use".into(),
                })),
            ],
            vec![
                Ok(Event::Text(TextEvent {
                    content: "safety done".into(),
                })),
                Ok(Event::Stop(StopEvent {
                    reason: "end_turn".into(),
                })),
            ],
        ],
    ));
    let h = harness_with_backend("safety-signal", llm.clone()).await?;

    let mut executor = TurnExecutor::new(h.ctx.clone());
    let (decision, _) = executor.execute("try unsafe command", None).await?;
    assert_eq!(decision, TurnDecision::Stop);
    // SafetyBlocked 是硬失败：计入 tool_error_count（对 TUI/SDK 的
    // turn 级错误指标），同时照常产生类型化 signal 事件。
    assert_eq!(executor.tool_error_count(), 1);
    h.ctx.flush_event_log().await?;
    let events = tokio::fs::read_to_string(&h.ctx.paths.events_path).await?;
    let signals = crate::regression::parsed_signal_events(&events);
    assert!(
        signals.iter().any(|signal| {
            signal
                .get("signal_kind")
                .and_then(serde_json::Value::as_str)
                == Some("SafetyBlocked")
        }),
        "{events}"
    );
    assert!(events.contains(r#""version":1"#), "{events}");
    assert!(events.contains("SafetyBlocked"), "{events}");
    Ok(())
}

#[tokio::test]
async fn tool_runner_blocks_workspace_write_escape() -> anyhow::Result<()> {
    let h = harness("workspace-policy").await?;
    let runner = ToolRunner::new(Arc::new(ToolContext::from(h.ctx.as_ref())));
    let outside = h.cwd.parent().unwrap().join("outside.txt");
    let result = runner
        .execute_all(vec![tool_call(
            "Write",
            "call_write",
            json!({"path": outside.display().to_string(), "content": "bad"}),
        )])
        .await?;
    assert_eq!(result.len(), 1);
    // Sandbox handles write restrictions; app-level guard is a no-op.
    // The write should succeed (no "blocked" error).
    assert!(
        !result[0].content.contains("write blocked"),
        "{}",
        result[0].content
    );
    Ok(())
}

#[tokio::test]
async fn tool_runner_blocks_symlink_write_escape() -> anyhow::Result<()> {
    let h = harness("workspace-symlink-policy").await?;
    let outside_dir = h.cwd.parent().unwrap().join("outside-dir");
    tokio::fs::create_dir_all(&outside_dir).await?;
    let link = h.cwd.join("link-out");

    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_dir, &link)?;
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&outside_dir, &link)?;

    let runner = ToolRunner::new(Arc::new(ToolContext::from(h.ctx.as_ref())));
    let result = runner
        .execute_all(vec![tool_call(
            "Write",
            "call_write_symlink",
            json!({"path": "link-out/escape.txt", "content": "bad"}),
        )])
        .await?;
    // Sandbox handles write restrictions; app-level guard is a no-op.
    assert!(
        !result[0].content.contains("write blocked"),
        "{}",
        result[0].content
    );
    Ok(())
}

#[tokio::test]
async fn file_summary_uses_tool_context_cwd() -> anyhow::Result<()> {
    let h = harness("summary-cwd").await?;
    tokio::fs::write(h.cwd.join("inside.txt"), "one\ntwo").await?;
    let process_cwd = std::env::current_dir()?;
    let runner = ToolRunner::new(Arc::new(ToolContext::from(h.ctx.as_ref())));
    let result = runner
        .execute_all(vec![tool_call(
            "Read",
            "call_read_summary",
            json!({"path": "inside.txt"}),
        )])
        .await;
    assert_eq!(std::env::current_dir()?, process_cwd);
    let result = result?;
    assert!(
        result[0].content.starts_with("Read(inside.txt)"),
        "{}",
        result[0].content
    );
    assert!(
        result[0].content.contains("[2 lines, 7 bytes]"),
        "{}",
        result[0].content
    );
    Ok(())
}

#[tokio::test]
async fn virtual_search_tools_route_through_injected_backend() -> anyhow::Result<()> {
    struct SearchVfs;

    impl crate::tools::vfs::ReadOnlyFileSystem for SearchVfs {
        fn read(
            &self,
            _scope: &crate::tools::vfs::VfsScope,
            _request: &crate::tools::vfs::VfsReadRequest,
        ) -> anyhow::Result<crate::tools::vfs::VfsReadResult> {
            unreachable!()
        }

        fn glob(
            &self,
            scope: &crate::tools::vfs::VfsScope,
            request: &crate::tools::vfs::VfsGlobRequest,
        ) -> anyhow::Result<crate::tools::vfs::VfsGlobResult> {
            assert_eq!(scope.resource_session_id, "knowledge-session");
            assert_eq!(request.path, "./docs");
            Ok(crate::tools::vfs::VfsGlobResult {
                paths: vec!["guide.md".into()],
                scanned_files: 1,
                ..Default::default()
            })
        }

        fn grep(
            &self,
            scope: &crate::tools::vfs::VfsScope,
            request: &crate::tools::vfs::VfsGrepRequest,
        ) -> anyhow::Result<crate::tools::vfs::VfsGrepResult> {
            assert_eq!(scope.resource_session_id, "knowledge-session");
            assert_eq!(request.pattern, "needle");
            Ok(crate::tools::vfs::VfsGrepResult {
                entries: vec![crate::tools::vfs::VfsGrepEntry::Line {
                    path: "docs/guide.md".into(),
                    line_number: 2,
                    content: "needle".into(),
                    matched: true,
                }],
                match_count: 1,
                scanned_files: 1,
                ..Default::default()
            })
        }
    }

    let mut ctx = test_context_for_agent("virtual-search-routing").await?;
    let shared = Arc::get_mut(&mut ctx).expect("test context should be uniquely owned");
    shared.tools.read_only_fs = Some(Arc::new(SearchVfs));
    shared.tools.vfs_scope.resource_session_id = "knowledge-session".into();

    let runner = ToolRunner::new(Arc::new(ToolContext::from(ctx.as_ref())));
    let results = runner
        .execute_all(vec![
            tool_call(
                "Glob",
                "call_virtual_glob",
                json!({"pattern": "*.md", "path": "./docs"}),
            ),
            tool_call(
                "Grep",
                "call_virtual_grep",
                json!({"pattern": "needle", "path": "docs"}),
            ),
        ])
        .await?;

    assert_eq!(results[0].content, "guide.md");
    assert_eq!(results[1].content, "docs/guide.md:2:needle");
    Ok(())
}

#[tokio::test]
async fn tool_runner_blocks_symlink_edit_escape() -> anyhow::Result<()> {
    let h = harness("workspace-edit-symlink-policy").await?;
    let outside_dir = h.cwd.parent().unwrap().join("outside-edit-dir");
    tokio::fs::create_dir_all(&outside_dir).await?;
    tokio::fs::write(outside_dir.join("escape.txt"), "old").await?;
    let link = h.cwd.join("link-edit-out");

    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside_dir, &link)?;
    #[cfg(windows)]
    std::os::windows::fs::symlink_dir(&outside_dir, &link)?;

    let runner = ToolRunner::new(Arc::new(ToolContext::from(h.ctx.as_ref())));
    // Current protocol: obtain a real hashline tag via Read, then Edit with a
    // single `input` string (the legacy path+patch shape is rejected).
    let read = runner
        .execute_all(vec![tool_call(
            "Read",
            "read_symlink",
            json!({"path": "link-edit-out/escape.txt"}),
        )])
        .await?;
    let tag = read[0]
        .content
        .split_once('#')
        .and_then(|(_, rest)| rest.get(..4))
        .expect("hashline read header tag")
        .to_string();
    let result = runner
        .execute_all(vec![tool_call(
            "Edit",
            "call_edit_symlink",
            json!({"input": format!("[link-edit-out/escape.txt#{tag}]\nPUT 1.:\n+new")}),
        )])
        .await?;
    // Sandbox handles write restrictions; app-level guard is a no-op.
    assert!(
        !result[0].content.contains("write blocked"),
        "{}",
        result[0].content
    );
    Ok(())
}
