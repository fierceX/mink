use super::*;
use tokio;

fn temp_store() -> ConversationStore {
    use std::sync::atomic::{AtomicU64, Ordering};
    static CNT: AtomicU64 = AtomicU64::new(0);
    let n = CNT.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("conv-test-{}-{}", std::process::id(), n));
    let _ = std::fs::create_dir_all(&dir);
    ConversationStore::new(dir.join("conversation.jsonl"))
}

#[tokio::test]
async fn append_failure_keeps_the_address_tracker_on_the_durable_log() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("first ask").await.unwrap();
    store.add_assistant("first answer", "", &[]).await.unwrap();

    let path = store.path().clone();
    let durable = std::fs::read(&path).unwrap();
    // Make the append fail without disturbing the cached sequence: replace the
    // log with a directory so opening it for append returns EISDIR.
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    let failed = store.add_user("lost ask").await;
    assert!(
        failed.is_err(),
        "append must fail while the log is unreadable"
    );
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, &durable).unwrap();

    // The failed append must not have advanced `turn`/`step`: the next real
    // message continues the numbering the disk holds, exactly as a restart
    // would re-derive it.
    store.add_assistant("second answer", "", &[]).await.unwrap();
    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 3, "{lines:?}");
    let id = |index: usize| {
        let meta = &lines[index]["_mink"];
        (
            meta["turn_seq"].as_u64().unwrap(),
            meta["step_seq"].as_u64().unwrap(),
        )
    };
    assert_eq!(id(0), (1, 0));
    assert_eq!(id(1), (1, 1));
    assert_eq!(id(2), (1, 2));

    // A restart re-scans the same log and must agree with the live tracker.
    let reopened = ConversationStore::new(path);
    reopened
        .add_assistant("third answer", "", &[])
        .await
        .unwrap();
    let reopened_lines = reopened.lines().await.unwrap();
    assert_eq!(
        reopened_lines[3]["_mink"]["step_seq"].as_u64(),
        Some(3),
        "{reopened_lines:?}"
    );
}

#[tokio::test]
async fn add_user_and_read_back() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("hello").await.unwrap();
    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["role"], "user");
    assert_eq!(lines[0]["content"], "hello");
}

#[tokio::test]
async fn ensure_does_not_truncate_existing_conversation() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("keep-me").await.unwrap();
    store.ensure().await.unwrap();
    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["content"], "keep-me");
}

#[tokio::test]
async fn last_assistant_with_text_skips_blank_final_messages() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_assistant("older answer", "", &[]).await.unwrap();
    store.add_assistant("", "", &[]).await.unwrap();

    let with_text = store
        .last_assistant_message_with_text()
        .await
        .unwrap()
        .expect("older answer");
    assert_eq!(with_text["content"][1]["text"], "older answer");

    // Disk-only path must select the same message as the cache.
    let disk = ConversationStore::new(store.path().to_path_buf());
    let from_disk = disk
        .last_assistant_message_with_text()
        .await
        .unwrap()
        .expect("older answer from disk");
    assert_eq!(from_disk["content"][1]["text"], "older answer");

    let empty = temp_store();
    empty.ensure().await.unwrap();
    empty.add_assistant("", "", &[]).await.unwrap();
    assert!(
        empty
            .last_assistant_message_with_text()
            .await
            .unwrap()
            .is_none()
    );

    // Legacy sessions may store assistant content as a plain string.
    let legacy = temp_store();
    legacy.ensure().await.unwrap();
    legacy
        .append_runtime_message_durable(serde_json::json!({
            "role": "assistant",
            "content": "legacy answer"
        }))
        .await
        .unwrap();
    let legacy = ConversationStore::new(legacy.path().to_path_buf());
    let message = legacy
        .last_assistant_message_with_text()
        .await
        .unwrap()
        .expect("legacy string answer");
    assert_eq!(message["content"], "legacy answer");
}

#[tokio::test]
async fn add_assistant_with_thinking_and_text() {
    let store = temp_store();
    store.ensure().await.unwrap();
    let calls = vec![];
    store
        .add_assistant("response", "thinking...", &calls)
        .await
        .unwrap();
    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["role"], "assistant");
    let content = lines[0]["content"].as_array().unwrap();
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["thinking"], "thinking...");
    assert_eq!(content[1]["type"], "text");
    assert_eq!(content[1]["text"], "response");
}

#[tokio::test]
async fn add_tool_results_then_lines() {
    let store = temp_store();
    store.ensure().await.unwrap();
    let mut result =
        crate::tools::runner::ToolExecution::test_result("id1", "TodoAdvance", "output");
    result.state_metadata = Some(json!({
        "todo_revision": 3,
        "todo_state_kind": "progress",
    }));
    let results = vec![result];
    store.add_tool_results(&results).await.unwrap();
    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["role"], "user");
    assert_eq!(
        lines[0]["content"][0]["_mink"]["todo_revision"].as_u64(),
        Some(3)
    );
}

fn tool_call_event(id: &str) -> ToolCallEvent {
    ToolCallEvent {
        name: "Bash".into(),
        id: id.into(),
        input_json: json!({"command": "false"}),
        fields: Default::default(),
        parse_error: None,
        raw_arguments_digest: None,
    }
}

#[tokio::test]
async fn image_results_enter_history_like_text_results() {
    // Image read results are persisted exactly like text tool results: the
    // model-visible description text (tool_result) plus a plain-text
    // reference block. No pixel bytes are stored; the reference is a plain
    // text citation and is only removed by compaction.
    let store = temp_store();
    store.ensure().await.unwrap();
    let mut result =
        crate::tools::runner::ToolExecution::test_result("id_img", "Read", "img result");
    result.image_attachment = Some(crate::tools::image::ImageAttachment {
        image_id: "sha256:".to_string() + &"aa".repeat(32),
        format: crate::tools::image::ImageFormat::Png,
        width: 1024,
        height: 768,
        bytes: 118782,
        name: "page.png".to_string(),
    });
    store.add_tool_results(&[result]).await.unwrap();
    let lines = store.lines().await.unwrap();
    let content = lines[0]["content"].as_array().unwrap();
    // Text-equivalent: the tool_result carries the model-visible description.
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[0]["content"], "img result");
    // Followed by the plain-text label and reference (metadata only).
    assert_eq!(content[1]["type"], "text");
    assert!(content[1]["text"].as_str().unwrap().contains("page.png"));
    assert_eq!(content[2]["type"], "tool_attachment");
    assert_eq!(
        content[2]["url"],
        "image://sha256:".to_string() + &"aa".repeat(32)
    );
    assert_eq!(content[2]["bytes"], 118782);
    // No pixel data anywhere in the persisted message.
    let serialized = serde_json::to_string(&lines[0]).unwrap();
    assert!(!serialized.contains("base64"), "{serialized}");
}

#[tokio::test]
async fn repair_dangling_tool_uses_appends_synthetic_results() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("hi").await.unwrap();
    store
        .add_assistant("r", "", &[tool_call_event("id_a"), tool_call_event("id_b")])
        .await
        .unwrap();
    let results = vec![crate::tools::runner::ToolExecution::test_result(
        "id_a",
        "Bash",
        "Error: exit 1",
    )];
    store.add_tool_results(&results).await.unwrap();

    store.repair_dangling_tool_uses().await.unwrap();
    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 4);
    assert_eq!(lines[3]["role"], "user");
    let content = lines[3]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[0]["tool_use_id"], "id_b");

    // Idempotent: a second repair appends nothing.
    store.repair_dangling_tool_uses().await.unwrap();
    assert_eq!(store.lines().await.unwrap().len(), 4);
}

#[tokio::test]
async fn repair_dangling_tool_uses_noop_when_paired() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store
        .add_assistant("r", "", &[tool_call_event("id_a"), tool_call_event("id_b")])
        .await
        .unwrap();
    let results: Vec<crate::tools::runner::ToolExecution> = ["id_a", "id_b"]
        .iter()
        .map(|id| crate::tools::runner::ToolExecution::test_result(*id, "Bash", "ok"))
        .collect();
    store.add_tool_results(&results).await.unwrap();

    store.repair_dangling_tool_uses().await.unwrap();
    assert_eq!(store.lines().await.unwrap().len(), 2);
}

#[tokio::test]
async fn cache_appended_not_invalidated() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("a").await.unwrap();
    let _ = store.lines().await.unwrap(); // populate cache
    store.add_user("b").await.unwrap();
    // cache should be updated, not None
    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 2);
}

#[tokio::test]
async fn committed_len_uses_the_recovered_sequence_without_reopening_history() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("a").await.unwrap();
    store.add_assistant("b", "", &[]).await.unwrap();
    store.add_user("c").await.unwrap();
    store
        .observe_commits(std::sync::Arc::new(|_, _| {}))
        .await
        .unwrap();
    store.add_user("d").await.unwrap();
    store.prune_cache_before(4).await;

    let path = store.path().to_path_buf();
    let moved = path.with_extension("jsonl.moved");
    std::fs::rename(&path, &moved).unwrap();
    assert_eq!(store.committed_len().await.unwrap(), 4);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn committed_len_falls_back_to_the_active_suffix_cache() {
    let store = temp_store();
    store.ensure().await.unwrap();
    for value in ["a", "b", "c", "d"] {
        store.add_user(value).await.unwrap();
    }
    assert_eq!(store.lines_from(2).await.unwrap().len(), 2);
    store.prune_cache_before(4).await;

    let path = store.path().to_path_buf();
    let moved = path.with_extension("jsonl.moved");
    std::fs::rename(&path, &moved).unwrap();
    assert_eq!(store.committed_len().await.unwrap(), 4);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn committed_len_cache_preserves_physical_sequence_positions() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("a").await.unwrap();
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(store.path())
        .unwrap();
    std::io::Write::write_all(&mut file, b"\n").unwrap();
    store.add_user("b").await.unwrap();
    assert_eq!(store.lines_from(1).await.unwrap().len(), 1);

    let path = store.path().to_path_buf();
    let moved = path.with_extension("jsonl.moved");
    std::fs::rename(&path, &moved).unwrap();
    assert_eq!(store.committed_len().await.unwrap(), 3);
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[tokio::test]
async fn active_suffix_cache_stays_pruned_when_full_history_is_read() {
    let store = temp_store();
    store.ensure().await.unwrap();
    for value in ["a", "b", "c", "d"] {
        store.add_user(value).await.unwrap();
    }
    assert_eq!(store.lines_from(0).await.unwrap().len(), 4);

    store.prune_cache_before(2).await;
    let active = store.lines_from(2).await.unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(active[0]["content"], "c");

    assert_eq!(store.lines().await.unwrap().len(), 4);
    let cache = store.cache.read().await;
    let cache = cache.as_ref().unwrap();
    assert_eq!(cache.start, 2);
    assert_eq!(cache.lines.len(), 2);
}

#[tokio::test]
async fn active_suffix_cache_accepts_new_messages() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("old").await.unwrap();
    store.add_user("active").await.unwrap();
    let _ = store.lines_from(0).await.unwrap();
    store.prune_cache_before(1).await;

    store.add_user("new").await.unwrap();

    let active = store.lines_from(1).await.unwrap();
    assert_eq!(active.len(), 2);
    assert_eq!(active[0]["content"], "active");
    assert_eq!(active[1]["content"], "new");
}

#[tokio::test]
async fn lines_from_rejects_boundary_beyond_history() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("only").await.unwrap();

    let error = store.lines_from(2).await.unwrap_err().to_string();
    assert!(error.contains("exceeds history length 1"), "{error}");
}

#[tokio::test]
async fn strict_lines_errors_on_bad_json_with_line_number() {
    let store = temp_store();
    store.ensure().await.unwrap();
    tokio::fs::write(
        store.path(),
        "{\"role\":\"user\",\"content\":\"ok\"}\nnot-json\n",
    )
    .await
    .unwrap();
    let err = store.lines().await.unwrap_err().to_string();
    assert!(err.contains("line 2"), "{err}");
}

#[tokio::test]
async fn lossy_lines_skips_bad_json() {
    let store = temp_store();
    store.ensure().await.unwrap();
    tokio::fs::write(
            store.path(),
            "{\"role\":\"user\",\"content\":\"ok\"}\nnot-json\n{\"role\":\"user\",\"content\":\"ok2\"}\n",
        )
        .await
        .unwrap();
    let lines = store.lines_lossy_with_warnings(|_| {}).await.unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["content"], "ok");
    assert_eq!(lines[1]["content"], "ok2");
}

#[tokio::test]
async fn lossy_lines_reports_bad_json_warnings() {
    let store = temp_store();
    store.ensure().await.unwrap();
    tokio::fs::write(store.path(), "{\"role\":\"user\"}\nnot-json\n")
        .await
        .unwrap();
    let mut warnings = Vec::new();
    let lines = store
        .lines_lossy_with_warnings(|warning| warnings.push(warning))
        .await
        .unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("line 2"), "{}", warnings[0]);
}

#[tokio::test]
async fn strict_lines_skips_partial_trailing_jsonl_without_newline() {
    let store = temp_store();
    store.ensure().await.unwrap();
    tokio::fs::write(
        store.path(),
        "{\"role\":\"user\",\"content\":\"ok\"}\n{\"role\":\"assistant\"",
    )
    .await
    .unwrap();
    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["content"], "ok");
}

#[tokio::test]
async fn malformed_metadata_cannot_advance_addresses_or_mutate_history() -> Result<()> {
    let store = temp_store();
    store.ensure().await?;
    let invalid = serde_json::json!({"role":"user","content":"bad","_mink":"invalid"});
    assert!(store.append_runtime_message_durable(invalid).await.is_err());
    store.add_user("first").await?;
    let rows = store.lines().await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["_mink"]["turn_seq"], 1);
    assert_eq!(rows[0]["_mink"]["step_seq"], 0);
    Ok(())
}

#[tokio::test]
async fn append_repairs_partial_trailing_record_before_writing() {
    let store = temp_store();
    store.ensure().await.unwrap();
    tokio::fs::write(
        store.path(),
        "{\"role\":\"user\",\"content\":\"kept\",\"_mink\":{\"turn_seq\":1,\"step_seq\":0}}\n{\"role\":\"assistant\"",
    )
    .await
    .unwrap();
    assert_eq!(store.lines().await.unwrap().len(), 1);

    store.add_user("next").await.unwrap();

    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["content"], "kept");
    assert_eq!(lines[1]["content"], "next");
}

#[tokio::test]
async fn append_preserves_valid_record_without_final_newline() {
    let store = temp_store();
    store.ensure().await.unwrap();
    tokio::fs::write(
        store.path(),
        "{\"role\":\"user\",\"content\":\"kept\",\"_mink\":{\"turn_seq\":1,\"step_seq\":0}}",
    )
    .await
    .unwrap();
    assert_eq!(store.lines().await.unwrap().len(), 1);

    store.add_user("next").await.unwrap();

    let lines = store.lines().await.unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["content"], "kept");
    assert_eq!(lines[1]["content"], "next");
}

#[test]
fn build_tool_call_summary_labels() {
    let mut f = std::collections::BTreeMap::new();
    f.insert("path".into(), "/tmp/test.txt".into());
    assert!(build_tool_call_summary("Read", &f).contains("test.txt"));

    let hashline = std::collections::BTreeMap::from([(
        "input".into(),
        "[src/a.rs#A1B2]\nPUT 1.=1:\n+new\n[src/b.rs#C3D4]\nCUT 2".into(),
    )]);
    let summary = build_tool_call_summary("Edit", &hashline);
    assert_eq!(summary, "Edit(2 sections, 2 ops: src/a.rs, src/b.rs)");

    let replace = std::collections::BTreeMap::from([
        ("path".into(), "src/a.rs".into()),
        ("edits".into(), "[{},{}]".into()),
    ]);
    assert_eq!(
        build_tool_call_summary("Edit", &replace),
        "Edit(src/a.rs, 2 edits)"
    );

    let mut f2 = std::collections::BTreeMap::new();
    f2.insert("command".into(), "echo hello".into());
    assert!(build_tool_call_summary("Bash", &f2).contains("echo hello"));

    let mut f3 = std::collections::BTreeMap::new();
    f3.insert("description".into(), "child task".into());
    assert!(build_tool_call_summary("SubAgent", &f3).contains("child task"));

    let mut todo = std::collections::BTreeMap::new();
    todo.insert("base_revision".into(), "4".into());
    todo.insert("add".into(), r#"[{"content":"one"}]"#.into());
    todo.insert(
        "update".into(),
        r#"[{"id":"T0001","content":"revised"}]"#.into(),
    );
    assert_eq!(
        build_tool_call_summary("TodoWrite", &todo),
        "TodoWrite(2 changes @r4)"
    );
    assert_eq!(
        build_tool_call_summary("TodoRead", &Default::default()),
        "TodoRead(state)"
    );

    let ptc = std::collections::BTreeMap::from([
        ("description".into(), "Summarize workspace files".into()),
        (
            "code".into(),
            "inspect(await tools.Glob(pattern='*'))".into(),
        ),
    ]);
    assert_eq!(
        build_tool_call_summary("RunCode", &ptc),
        "RunCode(Summarize workspace files)"
    );
    let ptc_code_only = std::collections::BTreeMap::from([(
        "code".into(),
        "\ninspect(await tools.Glob(pattern='*'))\n".into(),
    )]);
    assert_eq!(
        build_tool_call_summary("RunCode", &ptc_code_only),
        "RunCode(inspect(await tools.Glob(pattern='*')))"
    );
}

#[test]
fn first_line_handles_newlines() {
    assert_eq!(first_line("one\ntwo\nthree"), "one");
    assert_eq!(first_line("single"), "single");
    assert_eq!(first_line(""), "");
}

#[tokio::test]
async fn commit_identity_counts_physical_lines_and_repairs_torn_tail_once() {
    let store = temp_store();
    std::fs::write(
        store.path(),
        "{\"role\":\"user\",\"content\":\"old\",\"_mink\":{\"turn_seq\":1,\"step_seq\":0}}\n\n{partial",
    )
    .unwrap();
    let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let output = observed.clone();
    store
        .observe_commits(std::sync::Arc::new(move |seq, _| {
            output.lock().unwrap().push(seq)
        }))
        .await
        .unwrap();
    store.add_user("new").await.unwrap();
    store.add_user("again").await.unwrap();
    assert_eq!(*observed.lock().unwrap(), [3, 4]);
    let rows = crate::runtime::session::SessionReader::new(store.path().parent().unwrap())
        .conversation()
        .unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 3, 4]
    );
}

#[tokio::test]
async fn whole_turn_pagination_keeps_guidance_and_tool_exchange_together() {
    let store = temp_store();
    store.ensure().await.unwrap();
    for turn in 0..3 {
        store.add_user(&format!("task {turn}")).await.unwrap();
        store
            .add_assistant("", "", &[tool_call_event("read")])
            .await
            .unwrap();
        store
            .add_tool_results(&[crate::tools::runner::ToolExecution::test_result(
                "read", "Read", "result",
            )])
            .await
            .unwrap();
        store
            .append_runtime_message_durable(
                json!({"role":"user","content":"guide","_mink":{"guidance":true}}),
            )
            .await
            .unwrap();
    }
    let reader = crate::runtime::session::SessionReader::new(store.path().parent().unwrap());
    let last = reader.conversation_turns(0, 1, true, None).unwrap();
    assert_eq!(last.len(), 4);
    assert_eq!(last[0]["content"], "task 2");
    let earlier = reader
        .conversation_turns(0, 1, false, Some(last[0]["seq"].as_u64().unwrap()))
        .unwrap();
    assert_eq!(earlier.len(), 4);
    assert_eq!(earlier[0]["content"], "task 1");
}

#[tokio::test]
async fn append_stamps_hierarchical_turn_step_metadata_on_disk() {
    let store = temp_store();
    store.ensure().await.unwrap();
    store.add_user("turn one").await.unwrap();
    store
        .add_assistant("calling tool", "", &[tool_call_event("call_1")])
        .await
        .unwrap();
    store
        .add_tool_results(&[crate::tools::runner::ToolExecution::test_result(
            "call_1", "Bash", "ok",
        )])
        .await
        .unwrap();
    store.add_assistant("final reply", "", &[]).await.unwrap();
    store.add_user("turn two").await.unwrap();

    // Reload from disk via a fresh store to verify persisted _mink metadata.
    let reloaded = ConversationStore::new(store.path().to_path_buf());
    let lines = reloaded.lines().await.unwrap();
    assert_eq!(lines.len(), 5);
    let coords: Vec<(u64, u64)> = lines
        .iter()
        .map(|m| {
            (
                m["_mink"]["turn_seq"].as_u64().unwrap(),
                m["_mink"]["step_seq"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(coords, vec![(1, 0), (1, 1), (1, 1), (1, 2), (2, 0)]);

    // Further appends on the reloaded store continue the sequence seamlessly.
    reloaded.add_assistant("reply two", "", &[]).await.unwrap();
    let lines = reloaded.lines().await.unwrap();
    assert_eq!(lines[5]["_mink"]["turn_seq"].as_u64(), Some(2));
    assert_eq!(lines[5]["_mink"]["step_seq"].as_u64(), Some(1));
}

#[tokio::test]
async fn recovery_counts_blank_lines_and_repairs_before_installing_observer() -> Result<()> {
    let store = temp_store();
    std::fs::write(
        store.path(),
        b"{\"role\":\"user\",\"content\":\"old\",\"_mink\":{\"turn_seq\":1,\"step_seq\":0}}\n\n   ",
    )?;
    store.prepare_recovery().await?;
    store.add_user("recovery").await?;
    let moved = store.path().with_extension("moved");
    std::fs::rename(store.path(), &moved)?;
    let result = store
        .observe_commits(std::sync::Arc::new(|seq, _| assert_eq!(seq, 4)))
        .await;
    std::fs::rename(&moved, store.path())?;
    result?;
    assert_eq!(store.committed_len().await?, 3);
    store.add_user("live").await?;
    assert_eq!(store.committed_len().await?, 4);
    Ok(())
}

#[tokio::test]
async fn strict_history_entry_points_agree_on_multibyte_tail() -> Result<()> {
    let store = temp_store();
    std::fs::write(store.path(),b"{\"role\":\"assistant\",\"content\":\"saved\"}\n{\"role\":\"user\",\"content\":\"\xf0\x9f")?;
    assert_eq!(
        store.last_assistant_message_with_text().await?.unwrap()["content"],
        "saved"
    );
    assert_eq!(store.lines_from(0).await?.len(), 1);
    assert_eq!(store.committed_len().await?, 1);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn post_write_sync_failure_latches_persistence_fault_and_clears_cache() -> Result<()> {
    let fault = crate::session::persistence::PersistenceFault::default();
    let store = temp_store().with_fault(fault.clone());
    store.ensure().await?;
    store.add_user("first").await?;
    // Populate cache before injecting failure.
    assert_eq!(store.lines().await?.len(), 1);

    let result = tokio::task::block_in_place(|| {
        let handle = tokio::runtime::Handle::current();
        for nth in 1..=16 {
            let (res, hit) = crate::session::faults::inject(nth, false, || {
                handle.block_on(store.add_assistant("reply", "", &[]))
            });
            if matches!(hit, Some("flush" | "sync_file")) {
                return Some((hit.unwrap(), res));
            }
            if hit.is_none() {
                break;
            }
        }
        None
    });
    let (op, res) = result.expect("sync fault should trigger during durable append");
    assert!(
        res.is_err(),
        "{op} fault after write must error and latch persistence fault"
    );
    assert!(
        fault.info().is_some(),
        "fault latch must be armed after {op}"
    );
    let next_err = store.add_user("second").await.unwrap_err();
    assert!(
        next_err.to_string().contains("persistence fault"),
        "subsequent appends must fail closed: {next_err}"
    );
    Ok(())
}
#[tokio::test(flavor = "multi_thread")]
async fn failed_newline_write_keeps_live_and_reopened_history_identical() -> Result<()> {
    let fault = crate::session::persistence::PersistenceFault::default();
    let store = temp_store().with_fault(fault.clone());
    store.ensure().await?;
    store.add_user("first").await?;
    assert_eq!(store.lines().await?.len(), 1);
    let (res, hit) = tokio::task::block_in_place(|| {
        let handle = tokio::runtime::Handle::current();
        crate::session::faults::inject(3, false, || {
            handle.block_on(store.add_assistant("interrupted", "", &[]))
        })
    });
    assert_eq!(hit, Some("write_tail"));
    assert!(res.is_err());
    assert!(fault.info().is_none(), "rollback succeeded");
    store.add_user("second").await?;
    let disk = ConversationStore::new(store.path().clone()).lines().await?;
    assert_eq!(disk.len(), 2);
    assert_eq!(store.lines().await?, disk);
    Ok(())
}
