use super::*;
use crate::tools::runner::ToolExec;
use serde_json::json;

/// Write a crafted `conversation.jsonl` into the context session dir and drop
/// any `turns.jsonl` so reads exercise the read-only journal gap recovery.
fn write_conversation(
    tool_ctx: &ToolContext,
    rows: &[serde_json::Value],
) -> anyhow::Result<PathBuf> {
    let dir = session_dir(tool_ctx, None)?;
    let mut body = String::new();
    let mut tracker = crate::session::projection::TurnAddressTracker::new();
    for mut row in rows.iter().cloned() {
        if row["_mink"]["turn_seq"].is_null() {
            tracker.stamp_message(&mut row);
        }
        body.push_str(&serde_json::to_string(&row)?);
        body.push('\n');
    }
    std::fs::write(dir.join("conversation.jsonl"), body)?;
    let turns_path = dir.join("turns.jsonl");
    if turns_path.exists() {
        std::fs::remove_file(turns_path)?;
    }
    Ok(dir)
}

#[tokio::test]
async fn read_todo_via_session_resource() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("session-resource-todo").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());
    // 与 TodoRead 同一路径：会话内 store（空 todo）快照格式化
    let content = format_session_todo(&tool_ctx, None)?;
    assert!(content.starts_with("# session://current/todo"));
    assert!(content.contains("No todo items."));
    assert!(!content.contains("请使用 TodoRead")); // 透明委托：无引导提示
    Ok(())
}

#[test]
fn read_plan_via_session_resource() {
    let dir = std::path::Path::new("/tmp/mink-session-resource-test/sess-2");
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    std::fs::create_dir_all(dir).unwrap();
    let none = format_session_plan(dir).unwrap();
    assert!(none.contains("Status: none"));
    std::fs::write(dir.join("plan.draft"), "Draft plan: step 1").unwrap();
    let draft = format_session_plan(dir).unwrap();
    assert!(draft.contains("Status: draft"));
    std::fs::write(dir.join("plan.md"), "Confirmed plan: final").unwrap();
    let confirmed = format_session_plan(dir).unwrap();
    assert!(confirmed.contains("Status: confirmed"));
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
}

#[tokio::test]
async fn current_resource_lists_the_clean_turns_projection_first() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("session-resource-turns-index").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());

    // Fresh session: the projection exists but carries no turns yet.
    let empty = read_session_resource("session://current/turns", &tool_ctx)?;
    assert!(empty.contains("(no turns yet)"), "{empty}");

    write_conversation(
        &tool_ctx,
        &[
            json!({"role": "user", "content": "first ask"}),
            json!({"role": "assistant", "content": "first answer"}),
        ],
    )?;

    let content = read_session_resource("session://current", &tool_ctx)?;
    assert!(content.contains("turns: 1"), "{content}");
    let resources = content
        .split_once("Resources:")
        .map(|(_, tail)| tail)
        .expect("resource index present");
    let first = resources
        .lines()
        .find(|line| line.starts_with("- "))
        .expect("at least one resource entry");
    assert_eq!(first, "- session://current/turns", "{content}");

    // The minimal Markdown shape is part of the contract: header, then exactly
    // the User / Assistant fields, with no other noise.
    let turns = read_session_resource("session://current/turns", &tool_ctx)?;
    assert_eq!(
        turns,
        "# session://current/turns\n\n## Turn 1 (T1) [ok]\nUser: first ask\nAssistant: first answer\n"
    );
    Ok(())
}

#[tokio::test]
async fn turns_resource_returns_only_clean_projection_content() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("session-resource-turns-clean").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());
    write_conversation(
        &tool_ctx,
        &[
            json!({
                "role": "user",
                "content": "MIGRATE_MARKER: move the parser to AstNode"
            }),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Plan:\n1. read the parser\n2. swap Node for AstNode"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash",
                     "input": {"command": "grep -rn parser src"}}
                ]
            }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_1",
                    "content": "STDOUT_NOISE_LINE\nmore noise"
                }]
            }),
            json!({
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "toolu_2", "name": "Write",
                     "input": {"path": "src/parser.rs", "content": "fn a() {}"}},
                    {"type": "tool_use", "id": "toolu_3", "name": "SubAgent",
                     "input": {"prompt": "scan call sites"}}
                ]
            }),
            json!({
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_2",
                        "content": "ok",
                        "_mink": {"tool_name": "Write", "status": {"state": "succeeded"}, "artifacts": []}
                    },
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_3",
                        "content": "scanned 12 call sites",
                        "_mink": {
                            "tool_name": "SubAgent",
                            "status": {"state": "succeeded"},
                            "artifacts": [],
                            "sub_agent": {"session_id": "sub-42", "label": "scan", "status": "ok"}
                        }
                    }
                ]
            }),
            json!({
                "role": "assistant",
                "content": [{"type": "text", "text": "Parser migrated to AstNode."}]
            }),
            json!({
                "role": "user",
                "content": "INTERNAL_MARKER: engine self-check",
                "_mink": {"internal": true}
            }),
            json!({"role": "assistant", "content": "internal reply"}),
            json!({"role": "user", "content": "SECOND_MARKER: also update docs"}),
            json!({"role": "assistant", "content": "Docs updated."}),
        ],
    )?;

    let read = crate::tools::file::ReadTool
        .execute(&json!({"path": "session://current/turns"}), &tool_ctx)?;
    let content = read.content;
    assert!(content.contains("## Turn 1 (T1) [ok]"), "{content}");
    assert!(content.contains("User: MIGRATE_MARKER"), "{content}");
    assert!(
        content.contains("Assistant: Parser migrated to AstNode."),
        "{content}"
    );
    assert!(content.contains("Intermediate:"), "{content}");
    assert!(content.contains("swap Node for AstNode"), "{content}");
    assert!(content.contains("Files: src/parser.rs"), "{content}");
    assert!(
        content.contains("SubAgents: sub-42 (scan, ok)"),
        "{content}"
    );
    assert!(!content.contains("STDOUT_NOISE_LINE"), "{content}");
    assert!(!content.contains("toolu_1"), "{content}");
    assert!(!content.contains("INTERNAL_MARKER"), "{content}");
    assert!(content.contains("## Turn 2 (T2) [ok]"), "{content}");
    assert!(content.contains("SECOND_MARKER"), "{content}");

    let hit = crate::tools::search::GrepTool.execute(
        &json!({"pattern": "MIGRATE_MARKER", "path": "session://current/turns"}),
        &tool_ctx,
    )?;
    assert!(hit.content.contains("MIGRATE_MARKER"), "{}", hit.content);

    for absent in ["INTERNAL_MARKER", "STDOUT_NOISE_LINE", "toolu_1"] {
        let miss = crate::tools::search::GrepTool.execute(
            &json!({"pattern": absent, "path": "session://current/turns"}),
            &tool_ctx,
        )?;
        assert!(!miss.content.contains(absent), "{absent}: {}", miss.content);
    }
    Ok(())
}

#[tokio::test]
async fn turns_resource_recovers_early_user_request_after_compaction() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("session-resource-turns-compacted").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());

    // The first request is long enough that the compacted in-context projection
    // drops it once older turns are trimmed, while the disk journal keeps it.
    let requirement = format!(
        "EARLY_REQUIREMENT_SENTINEL {} REQUIREMENT_TAIL_SENTINEL",
        "必须逐条核对施工方案中的起重吊装条款。".repeat(60)
    );
    let mut rows = vec![
        json!({"role": "user", "content": requirement.clone()}),
        json!({"role": "assistant", "content": "Understood."}),
    ];
    for idx in 0..40 {
        rows.push(json!({"role": "user", "content": format!("follow-up {idx}")}));
        rows.push(json!({"role": "assistant", "content": format!("done {idx}")}));
    }
    let dir = write_conversation(&tool_ctx, &rows)?;

    let turns = crate::session::turns::read_turns(&dir)?;
    assert_eq!(turns.len(), 41);
    let compacted = crate::session::turns::format_turns_for_agent(&turns, 400);
    assert!(
        !compacted.contains("EARLY_REQUIREMENT_SENTINEL"),
        "compacted projection should have dropped the early request"
    );

    let content = read_session_resource("session://current/turns", &tool_ctx)?;
    assert!(content.contains("## Turn 1 (T1) [ok]"), "{content}");
    assert!(
        content.contains(&requirement),
        "early request lost: {content}"
    );
    assert!(
        content.contains("## Turn 41 (T41) [ok]") && content.contains("follow-up 39"),
        "{content}"
    );
    Ok(())
}

#[tokio::test]
async fn turns_resource_labels_skip_a_pre_user_row_and_blank_lines() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("session-resource-turns-label").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());
    let dir = session_dir(&tool_ctx, None)?;

    // Physical layout (1-based, blank lines counted):
    //   1 user "first ask"         | turn 1 starts here
    //   2 assistant "first answer"
    //   3 user <todo-sync>         | pre-user row: `reconcile_todo_state` runs
    //                              before `add_user`, so it lands first and is
    //                              addressed to the turn already running
    //   4 user "second ask"        | turn 2 starts here
    //   5 assistant "second answer"
    //   6 <blank>
    //   7 <blank>
    //   8 <blank>                  `start_seq` for turn 3 is 8: `committed_len`
    //                              counts physical lines, not messages
    //   9 user "third ask"         | turn 3 starts here
    //  10 assistant "third answer"
    //  11 user "fourth ask"        | turn 4 starts here
    //  12 assistant "fourth answer"
    let rows = vec![
        json!({"role": "user", "content": "first ask", "_mink": {"turn_seq": 1, "step_seq": 0}}),
        json!({"role": "assistant", "content": "first answer", "_mink": {"turn_seq": 1, "step_seq": 1}}),
        json!({
            "role": "user",
            "content": "<todo-sync revision=\"1\">\nThe persisted todo state changed.\n</todo-sync>",
            "_mink": {"todo_state_kind": "sync", "todo_revision": 1, "turn_seq": 1, "step_seq": 2}
        }),
        json!({"role": "user", "content": "second ask", "_mink": {"turn_seq": 2, "step_seq": 0}}),
        json!({"role": "assistant", "content": "second answer", "_mink": {"turn_seq": 2, "step_seq": 1}}),
        json!({"role": "user", "content": "third ask", "_mink": {"turn_seq": 3, "step_seq": 0}}),
        json!({"role": "assistant", "content": "third answer", "_mink": {"turn_seq": 3, "step_seq": 1}}),
        json!({"role": "user", "content": "fourth ask", "_mink": {"turn_seq": 4, "step_seq": 0}}),
        json!({"role": "assistant", "content": "fourth answer", "_mink": {"turn_seq": 4, "step_seq": 1}}),
    ];
    let mut body = String::new();
    for (idx, row) in rows.iter().enumerate() {
        if idx == 5 {
            // Physical seq 6, 7 and 8 are blank lines.
            body.push_str("\n\n\n");
        }
        body.push_str(&serde_json::to_string(row)?);
        body.push('\n');
    }
    std::fs::write(dir.join("conversation.jsonl"), body)?;

    // Persisted records as the runtime writes them: `start_seq` is the physical
    // line count captured before the turn, `end_seq` the one after it.
    let turns = vec![
        turn_record("first ask", "first answer", 0, 2),
        turn_record("second ask", "second answer", 2, 5),
        turn_record("third ask", "third answer", 8, 10),
        turn_record("fourth ask", "fourth answer", 10, 12),
    ];
    let mut journal = String::new();
    for (index, mut record) in turns.into_iter().enumerate() {
        record["addressed_turn"] = json!(index + 1);
        journal.push_str(&serde_json::to_string(&record)?);
        journal.push('\n');
    }
    std::fs::write(dir.join("turns.jsonl"), journal)?;

    let content = read_session_resource("session://current/turns", &tool_ctx)?;
    assert!(!content.contains("(T0)"), "{content}");
    for (label, ask) in [
        (1, "first ask"),
        (2, "second ask"),
        (3, "third ask"),
        (4, "fourth ask"),
    ] {
        assert!(
            content.contains(&format!("## Turn {label} (T{label}) [ok]\nUser: {ask}")),
            "turn {label} mislabelled: {content}"
        );
    }

    // The label must agree with the span resource, or a curator that reads one
    // and proposes the other folds a range it never inspected. The pre-user row
    // is addressed to the turn that was already running (T1.2), so `T2` starts
    // at the record's own opening row.
    let t1 = read_session_resource("session://current/turn/T1", &tool_ctx)?;
    assert!(t1.contains("first ask"), "{t1}");
    assert!(t1.contains("todo-sync"), "{t1}");
    assert!(!t1.contains("second ask"), "{t1}");
    let t2 = read_session_resource("session://current/turn/T2", &tool_ctx)?;
    assert!(t2.contains("second ask"), "{t2}");
    assert!(!t2.contains("todo-sync"), "{t2}");
    assert!(!t2.contains("third ask"), "{t2}");
    let t3 = read_session_resource("session://current/turn/T3", &tool_ctx)?;
    assert!(t3.contains("third ask"), "{t3}");
    assert!(!t3.contains("second ask"), "{t3}");
    assert!(!t3.contains("todo-sync"), "{t3}");
    Ok(())
}

/// Minimal persisted `TurnRecord` for resource tests.
fn turn_record(user: &str, assistant: &str, start_seq: usize, end_seq: usize) -> serde_json::Value {
    json!({
        "version": 1,
        "billing_turn_id": format!("billing-{start_seq}"),
        "started_at": "",
        "completed_at": "",
        "elapsed_ms": 0,
        "status": "ok",
        "user": user,
        "assistant": assistant,
        "tool_call_count": 0,
        "tool_error_count": 0,
        "start_seq": start_seq,
        "end_seq": end_seq,
    })
}

#[tokio::test]
async fn messages_resource_uses_zero_based_logical_indices_ignoring_blank_lines()
-> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("session-resource-zero-based").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());
    let dir = session_dir(&tool_ctx, None)?;
    let body = format!(
        "{}\n\n{}\n   \n{}\n",
        json!({"role": "user", "content": "msg zero","_mink":{"turn_seq":1,"step_seq":0}}),
        json!({"role": "assistant", "content": "msg one","_mink":{"turn_seq":1,"step_seq":1}}),
        json!({"role": "user", "content": "msg two","_mink":{"turn_seq":2,"step_seq":0}}),
    );
    std::fs::write(dir.join("conversation.jsonl"), body)?;

    let summary = read_session_resource("session://current/messages", &tool_ctx)?;
    assert!(summary.contains("#0 user: msg zero"), "{summary}");
    assert!(summary.contains("#1 assistant: msg one"), "{summary}");
    assert!(summary.contains("#2 user: msg two"), "{summary}");
    assert!(!summary.contains("#3 "), "{summary}");

    let single = read_session_resource("session://current/message/2", &tool_ctx)?;
    assert!(single.contains("## message #2 (user)"), "{single}");
    assert!(single.contains("msg two"), "{single}");
    Ok(())
}

#[tokio::test]
async fn message_and_range_resources_return_full_untruncated_tool_output_with_selectors_and_grep()
-> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("session-resource-raw-message").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());
    let long_tail = format!("LINE_1\nLINE_2\n{}\nRAW_TAIL_NEEDLE", "x".repeat(600));
    write_conversation(
        &tool_ctx,
        &[
            json!({"role": "user", "content": "check build"}),
            json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "call_1",
                    "name": "Bash",
                    "input": {"command": "cargo test"}
                }]
            }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "call_1",
                    "content": long_tail,
                    "_mink": {"tool_name": "Bash", "status": {"state": "failed"}}
                }]
            }),
            json!({"role": "assistant", "content": "done"}),
        ],
    )?;

    let msg2 = read_session_resource("session://current/message/2", &tool_ctx)?;
    assert!(msg2.contains("## message #2 (user)"), "{msg2}");
    assert!(
        msg2.contains("[tool_result tool_use_id=call_1 status=failed]"),
        "{msg2}"
    );
    assert!(msg2.contains("RAW_TAIL_NEEDLE"), "{msg2}");
    assert!(msg2.len() > 600);

    // Works through ReadTool with line selectors.
    let sliced = crate::tools::file::ReadTool.execute(
        &json!({"path": "session://current/message/2:5-6"}),
        &tool_ctx,
    )?;
    assert!(sliced.content.contains("LINE_1"), "{}", sliced.content);
    assert!(sliced.content.contains("LINE_2"), "{}", sliced.content);
    assert!(
        !sliced.content.contains("RAW_TAIL_NEEDLE"),
        "{}",
        sliced.content
    );

    // Works through GrepTool.
    let hit = crate::tools::search::GrepTool.execute(
        &json!({"pattern": "RAW_TAIL_NEEDLE", "path": "session://current/message/2"}),
        &tool_ctx,
    )?;
    assert!(hit.content.contains("RAW_TAIL_NEEDLE"), "{}", hit.content);

    // Half-open range endpoint.
    let range = read_session_resource("session://current/messages/1..3", &tool_ctx)?;
    assert!(range.contains("## message #1 (assistant)"), "{range}");
    assert!(range.contains("[tool_use id=call_1 name=Bash]"), "{range}");
    assert!(range.contains("## message #2 (user)"), "{range}");
    assert!(!range.contains("## message #3"), "{range}");

    // Validation errors.
    assert!(read_session_resource("session://current/message/abc", &tool_ctx).is_err());
    assert!(read_session_resource("session://current/message/99", &tool_ctx).is_err());
    assert!(read_session_resource("session://current/messages/3..3", &tool_ctx).is_err());
    assert!(read_session_resource("session://current/messages/3..1", &tool_ctx).is_err());
    assert!(read_session_resource("session://current/messages/bad", &tool_ctx).is_err());
    let span_err =
        read_session_resource("session://current/messages/0..51", &tool_ctx).unwrap_err();
    assert!(
        span_err.to_string().contains("exceeds maximum of 50"),
        "{span_err}"
    );
    Ok(())
}

#[tokio::test]
async fn turn_span_resource_addresses_hierarchical_ids_and_enforces_span_cap() -> anyhow::Result<()>
{
    let ctx = crate::regression::test_context_for_agent("session-resource-turn-span").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());
    write_conversation(
        &tool_ctx,
        &[
            json!({"role": "user", "content": "turn one ask"}),
            json!({
                "role": "assistant",
                "content": [{
                    "type": "tool_use",
                    "id": "c1",
                    "name": "Read",
                    "input": {"path": "a.rs"}
                }]
            }),
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "c1",
                    "content": "file a body"
                }]
            }),
            json!({"role": "assistant", "content": "turn one answer"}),
            json!({"role": "user", "content": "turn two ask"}),
            json!({"role": "assistant", "content": "turn two answer"}),
        ],
    )?;

    // Whole turn T1 includes T1.0, T1.1 (paired call+result), T1.2.
    let t1 = read_session_resource("session://current/turn/T1", &tool_ctx)?;
    assert!(t1.contains("## message #0 (user) [T1.0]"), "{t1}");
    assert!(t1.contains("## message #1 (assistant) [T1.1]"), "{t1}");
    assert!(t1.contains("## message #2 (user) [T1.1]"), "{t1}");
    assert!(t1.contains("## message #3 (assistant) [T1.2]"), "{t1}");
    assert!(!t1.contains("turn two ask"), "{t1}");

    // Single atomic step T1.1 returns both tool_use and paired tool_result.
    let t1_1 = read_session_resource("session://current/turn/T1.1", &tool_ctx)?;
    assert!(t1_1.contains("## message #1 (assistant) [T1.1]"), "{t1_1}");
    assert!(t1_1.contains("## message #2 (user) [T1.1]"), "{t1_1}");
    assert!(!t1_1.contains("turn one ask"), "{t1_1}");
    assert!(!t1_1.contains("turn one answer"), "{t1_1}");

    // Cross-turn span T1.2..T2 covers msg #3 through msg #5.
    let span = read_session_resource("session://current/turn/T1.2..T2", &tool_ctx)?;
    assert!(span.contains("turn one answer"), "{span}");
    assert!(span.contains("turn two ask"), "{span}");
    assert!(span.contains("turn two answer"), "{span}");
    assert!(!span.contains("file a body"), "{span}");

    // History view carries T<n>.<m> prefixes too.
    let history = read_session_resource("session://current/history", &tool_ctx)?;
    assert!(history.contains("## T1.0 user"), "{history}");
    assert!(history.contains("## T1.1 assistant"), "{history}");
    assert!(history.contains("## T2.0 user"), "{history}");

    // Validation errors.
    assert!(read_session_resource("session://current/turn/T99", &tool_ctx).is_err());
    assert!(read_session_resource("session://current/turn/T2..T1", &tool_ctx).is_err());
    assert!(read_session_resource("session://current/turn/invalid", &tool_ctx).is_err());

    // Span cap (> 50 messages).
    let mut many = vec![json!({"role": "user", "content": "huge turn"})];
    for i in 0..55 {
        many.push(json!({"role": "assistant", "content": format!("step {i}")}));
    }
    write_conversation(&tool_ctx, &many)?;
    let cap_err = read_session_resource("session://current/turn/T1", &tool_ctx).unwrap_err();
    assert!(
        cap_err.to_string().contains("exceeding maximum of 50"),
        "{cap_err}"
    );
    for spec in ["T1.0..T1.49", "T1.50..T1.55"] {
        let path = format!("session://current/turn/{spec}");
        assert!(cap_err.to_string().contains(&path), "{cap_err}");
        read_session_resource(&path, &tool_ctx)?;
    }
    assert!(cap_err.to_string().contains("session://current/history"));
    let mut paired = vec![];
    for step in 0..=31 {
        for _ in 0..if step == 0 || step == 31 { 1 } else { 2 } {
            paired.push(json!({"role":"assistant","content":"sample","_mink":{"turn_seq":36,"step_seq":step}}));
        }
    }
    write_conversation(&tool_ctx, &paired)?;
    let error = read_session_resource("session://current/turn/T36", &tool_ctx)
        .unwrap_err()
        .to_string();
    for spec in ["T36.0..T36.24", "T36.25..T36.31"] {
        let path = format!("session://current/turn/{spec}");
        assert!(error.contains(&path), "{error}");
        read_session_resource(&path, &tool_ctx)?;
    }
    Ok(())
}

#[tokio::test]
async fn guidance_keeps_turns_and_turn_span_on_the_same_numbering() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("session-resource-guidance").await?;
    let tool_ctx = crate::context::ToolContext::from(ctx.as_ref());
    write_conversation(
        &tool_ctx,
        &[
            json!({"role": "user", "content": "first ask", "_mink": {"input_id": "r1", "turn_id": "t1", "guidance": false, "attachment_ids": []}}),
            json!({"role": "assistant", "content": "working"}),
            json!({"role": "user", "content": "GUIDANCE_MARKER: also check tests", "_mink": {"input_id": "r2", "turn_id": "t1", "guidance": true, "attachment_ids": []}}),
            json!({"role": "assistant", "content": "checked"}),
            json!({"role": "user", "content": "second ask", "_mink": {"input_id": "r3", "turn_id": "t2", "guidance": false, "attachment_ids": []}}),
            json!({"role": "assistant", "content": "done"}),
        ],
    )?;

    // Guidance steers the running turn, so the projection must show two turns,
    // not three.
    let turns = read_session_resource("session://current/turns", &tool_ctx)?;
    assert!(turns.contains("## Turn 1 (T1) [ok]"), "{turns}");
    assert!(turns.contains("## Turn 2 (T2) [ok]"), "{turns}");
    assert!(!turns.contains("## Turn 3"), "{turns}");

    // The span resource must cover exactly the same rows under the same T
    // number; otherwise a curator that reads one and proposes the other folds a
    // range it never inspected.
    let t1 = read_session_resource("session://current/turn/T1", &tool_ctx)?;
    assert!(t1.contains("first ask"), "{t1}");
    assert!(t1.contains("GUIDANCE_MARKER"), "{t1}");
    assert!(!t1.contains("second ask"), "{t1}");

    let t2 = read_session_resource("session://current/turn/T2", &tool_ctx)?;
    assert!(t2.contains("second ask"), "{t2}");
    assert!(!t2.contains("GUIDANCE_MARKER"), "{t2}");
    Ok(())
}
