use super::*;
use crate::tools::runner::ToolExec;

#[test]
fn numbered_hashline_format_uses_bracket_header() {
    assert_eq!(
        format_hashline_read("src/a.rs", "A1B2", 4, "a\nb"),
        "[src/a.rs#A1B2]\n4:a\n5:b"
    );
}

#[test]
fn mismatch_context_marks_anchors_separates_runs_and_truncates_utf8_safely() {
    let mut lines = (1..=100)
        .map(|line| format!("line-{line}"))
        .collect::<Vec<_>>();
    lines[49] = "界".repeat(300);
    let content = lines.join("\n") + "\n";
    let anchors = (10..=100).step_by(10).collect::<BTreeSet<_>>();
    let rendered = format_mismatch_anchor_context(&content, &anchors);

    assert!(rendered.contains("* 10:line-10"));
    assert!(rendered.contains("\n  …\n"));
    assert!(rendered.contains("[line truncated]"));
    assert!(rendered.contains("Anchor context truncated to safety limits"));
    assert!(std::str::from_utf8(rendered.as_bytes()).is_ok());
    let displayed = rendered
        .lines()
        .filter(|line| line.starts_with("* ") || line.starts_with("  ") && line.contains(':'))
        .count();
    assert!(displayed <= MISMATCH_CONTEXT_MAX_LINES);
}

#[test]
fn replace_suffix_recovery_rejects_ambiguity() {
    let root = std::env::temp_dir().join(format!("mink-replace-suffix-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("a")).unwrap();
    std::fs::create_dir_all(root.join("b")).unwrap();
    std::fs::write(root.join("a/x.rs"), "a").unwrap();
    std::fs::write(root.join("b/x.rs"), "b").unwrap();
    assert!(
        resolve_replace_target(&root, "x.rs")
            .unwrap_err()
            .to_string()
            .contains("ambiguous")
    );
    let missing_abs = root.join("missing/a/x.rs");
    assert!(
        resolve_replace_target(&root, &missing_abs.to_string_lossy())
            .unwrap_err()
            .to_string()
            .contains("file not found"),
        "missing absolute path must not fall back to suffix matching"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn edit_rejects_oversized_file_before_reading() -> anyhow::Result<()> {
    let shared =
        crate::regression::test_context_for_agent_with_config("edit-oversized-precheck", |cfg| {
            cfg.file_write_max_bytes = 8;
        })
        .await
        .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    let tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    let file_path = shared.paths.cwd.join("huge.txt");
    // Write invalid UTF-8 larger than file_write_max_bytes: a metadata precheck
    // rejects by size instead of decoding the entire file into a String first.
    std::fs::write(&file_path, [0xffu8; 32])?;
    let edit_context = tool_ctx.file_edit_context();
    let replace_err = super::execute_replace_edit(
        &serde_json::json!({
            "path": "huge.txt",
            "edits": [{"old_text": "a", "new_text": "b"}],
        }),
        &edit_context,
    )
    .expect_err("oversized file must fail before UTF-8 decode");
    assert!(replace_err.to_string().contains("file too large for Edit"));

    let hashline_err = super::execute_hashline_edit(
        &serde_json::json!({"input": "[huge.txt#0000]\nPUT 1..1:\n+b"}),
        &edit_context,
    )
    .expect_err("hashline edit must reject oversized file before UTF-8 decode");
    assert!(hashline_err.to_string().contains("file too large for Edit"));
    Ok(())
}

#[test]
fn memo_end_line_open_ended_reads_cover_eof() {
    // 开放式选择器：end_line=None 表示覆盖 start..EOF，
    // 重复的 `path:N` 请求可以命中 memo。
    assert_eq!(memo_end_line(Some(5), None, 10), None);
    // 有界选择器：记实际末行。
    assert_eq!(memo_end_line(Some(5), Some(3), 3), Some(7));
    assert_eq!(memo_end_line(Some(5), Some(30), 10), Some(14));
}

#[tokio::test]
async fn memo_hit_requires_a_live_snapshot() {
    let shared = crate::regression::test_context_for_agent("memo-live-snapshot")
        .await
        .unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    std::fs::write(ctx.cwd.join("memo.txt"), "hello memo\n").unwrap();

    let first = ReadTool
        .execute(&serde_json::json!({"path":"memo.txt"}), &ctx)
        .unwrap();
    assert!(first.content.contains("hello memo"));

    // Fill the snapshot LRU (30 paths) so memo.txt loses its tag while the
    // memo entry itself is still live.
    {
        let mut store = ctx
            .snapshots
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for index in 0..31 {
            let path = ctx.cwd.join(format!("filler-{index}.txt"));
            store.record(&path, "x\n", 1..=1);
        }
    }

    let second = ReadTool
        .execute(&serde_json::json!({"path":"memo.txt"}), &ctx)
        .unwrap();
    assert!(
        second.content.contains("hello memo"),
        "a memo hit without a snapshot must read the content again: {}",
        second.content
    );
}

#[tokio::test]
async fn replace_mode_write_records_rollback_baseline() {
    let shared =
        crate::regression::test_context_for_agent_with_config("replace-write-baseline", |cfg| {
            cfg.edit_mode = crate::config::EditMode::Replace
        })
        .await
        .unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let path = ctx.cwd.join("a.txt");
    let result = WriteTool
        .execute(
            &serde_json::json!({ "path": "a.txt", "content": "new content\n" }),
            &ctx,
        )
        .unwrap();
    assert!(result.content.contains("wrote"));
    let snapshots = ctx.snapshots.lock().unwrap_or_else(|e| e.into_inner());
    let baseline = snapshots
        .latest_read_snapshot(&path)
        .expect("Replace-mode Write must update the rollback baseline");
    assert_eq!(baseline.text, "new content\n");
}

#[cfg(unix)]
#[test]
fn atomic_write_reports_target_metadata_error() {
    use std::os::unix::fs::symlink;

    let dir = std::env::temp_dir().join(format!("mink-atomic-meta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("loop.txt");
    // Self-referential symlink: metadata() fails with ELOOP, which is NOT
    // "target absent" and must not be swallowed.
    symlink("loop.txt", &path).unwrap();

    let error = atomic_write(&path, "content").expect_err("metadata error must be reported");
    assert!(error.to_string().contains("metadata"), "{error}");
    assert!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the target must be untouched"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn atomic_write_preserves_existing_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("mink-atomic-perm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("a.rs");
    std::fs::write(&path, "old").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    atomic_write(&path, "new").unwrap();

    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "existing permissions must survive the write");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_uses_atomic_staging_and_reports_written_bytes() {
    let dir = std::env::temp_dir().join(format!("mink-write-atomic-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("nested/a.txt");
    let content = "hello\nworld\n";

    let message = write(path.to_str().unwrap(), content, usize::MAX).unwrap();

    assert_eq!(
        message,
        format!("OK: wrote {} bytes to {}", content.len(), path.display())
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
    // No staging leftovers next to the target.
    let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("mink-write"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "staging files must be cleaned: {leftovers:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[tokio::test]
async fn hashline_partial_commit_bumps_mutation_for_committed_files() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::Ordering;

    let shared =
        crate::regression::test_context_for_agent_with_config("hashline-partial-mutation", |_| {})
            .await
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    let tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    let cwd = shared.paths.cwd.clone();

    let readonly = cwd.join("readonly");
    std::fs::create_dir_all(&readonly)?;
    std::fs::write(cwd.join("a.txt"), "old\n")?;
    std::fs::write(readonly.join("b.txt"), "old\n")?;
    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o555))?;

    let (tag_a, tag_b) = {
        let mut store = tool_ctx.snapshots.lock().unwrap();
        (
            store.record(&cwd.join("a.txt"), "old\n", [1]).tag,
            store.record(&readonly.join("b.txt"), "old\n", [1]).tag,
        )
    };
    let before = tool_ctx.memo_mutation.load(Ordering::SeqCst);
    let input =
        format!("[a.txt#{tag_a}]\nPUT 1.=1:\n+new\n[readonly/b.txt#{tag_b}]\nPUT 1.=1:\n+newer");

    let edit_context = tool_ctx.file_edit_context();
    let error = super::execute_hashline_edit(&serde_json::json!({"input": input}), &edit_context)
        .expect_err("the read-only second file must fail the batch");
    let message = format!("{error:#}");
    assert!(message.contains("committed [a.txt]"), "{message}");
    let after = tool_ctx.memo_mutation.load(Ordering::SeqCst);
    assert!(
        after > before,
        "a committed file must invalidate memos even when a later section fails"
    );
    assert_eq!(std::fs::read_to_string(cwd.join("a.txt"))?, "new\n");
    assert_eq!(std::fs::read_to_string(readonly.join("b.txt"))?, "old\n");

    std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[tokio::test]
async fn replace_edit_rolls_back_all_edits_when_later_entry_fails() -> anyhow::Result<()> {
    let shared =
        crate::regression::test_context_for_agent_with_config("replace-edit-atomic", |_| {})
            .await
            .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    let tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    let file_path = shared.paths.cwd.join("sample.txt");
    std::fs::write(&file_path, "alpha\nbeta\n")?;

    let edit_context = tool_ctx.file_edit_context();
    let input = serde_json::json!({
        "path": "sample.txt",
        "edits": [
            { "old_text": "alpha", "new_text": "ALPHA" },
            { "old_text": "missing", "new_text": "NOPE" }
        ]
    });
    let err = super::execute_replace_edit(&input, &edit_context)
        .expect_err("second failing edit must fail the entire Replace Edit call");
    assert!(err.to_string().contains("Could not find"), "{err:#}");
    assert_eq!(
        std::fs::read_to_string(&file_path)?,
        "alpha\nbeta\n",
        "failed multi-edit must not leave partial writes on disk"
    );
    Ok(())
}

#[tokio::test]
async fn hashline_anchor_edit_enforces_seen_lines() -> anyhow::Result<()> {
    let shared = crate::regression::test_context_for_agent_with_config(
        "hashline-anchor-seen-lines",
        |cfg| {
            cfg.edit_enforce_seen_lines = true;
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    let tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    let file_path = shared.paths.cwd.join("code.txt");
    let content = "line1\nline2\nline3\nline4\n";
    std::fs::write(&file_path, content)?;

    let tag = {
        let mut store = tool_ctx.snapshots.lock().unwrap();
        // Only line 1 was read; line 3..4 was never seen.
        store.record(&file_path, content, [1]).tag
    };
    let edit_context = tool_ctx.file_edit_context();
    let input = format!("[code.txt#{tag}]\nPUT 'line3'..'line4':\n+replaced");
    let err = super::execute_hashline_edit(&serde_json::json!({"input": input}), &edit_context)
        .expect_err("editing unseen anchor lines must be rejected");
    assert!(
        err.to_string().contains("not shown by Read/Grep"),
        "expected seen_lines rejection, got: {err:#}"
    );
    assert_eq!(std::fs::read_to_string(&file_path)?, content);
    Ok(())
}

#[tokio::test]
async fn hashline_stale_recovery_checks_seen_lines_in_snapshot_coordinates_and_detects_idempotent()
-> anyhow::Result<()> {
    let shared = crate::regression::test_context_for_agent_with_config(
        "hashline-stale-seen-coords",
        |cfg| {
            cfg.edit_enforce_seen_lines = true;
        },
    )
    .await
    .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    let tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    let file_path = shared.paths.cwd.join("shifted.txt");
    let v1 = "top1\ntop2\ntarget_a\ntarget_b\n";
    let tag = {
        let mut store = tool_ctx.snapshots.lock().unwrap();
        // Model saw lines 3..=4 in v1 (`target_a`, `target_b`).
        store.record(&file_path, v1, [3, 4]).tag
    };
    let edit_context = tool_ctx.file_edit_context();

    // Case 1: Positive offset (+2 lines inserted above). Remapped anchors are 5..=6,
    // which correspond to snapshot lines 3..=4 (both seen!). Must succeed.
    std::fs::write(&file_path, "ins1\nins2\ntop1\ntop2\ntarget_a\ntarget_b\n")?;
    let input = format!("[shifted.txt#{tag}]\nPUT 3.=4:\n+target_a_new\n+target_b");
    let out = super::execute_hashline_edit(&serde_json::json!({"input": input}), &edit_context)?;
    assert!(out.content.contains("Edit(shifted.txt)"), "{}", out.content);

    // Case 2: Negative offset (-2 lines deleted above). Snapshot only saw lines 1..=2
    // (`keep1`, `keep2`), while lines 3..=4 (`unseen_a`, `unseen_b`) were never seen.
    // After deleting 2 lines above, `unseen_a..unseen_b` shift to 1..=2, which MUST still
    // be rejected by seen-line enforcement!
    let file_neg = shared.paths.cwd.join("neg.txt");
    let neg_v1 = "drop1\ndrop2\nunseen_a\nunseen_b\n";
    let neg_tag = {
        let mut store = tool_ctx.snapshots.lock().unwrap();
        store.record(&file_neg, neg_v1, [1, 2]).tag
    };
    std::fs::write(&file_neg, "unseen_a\nunseen_b\n")?;
    let neg_input = format!("[neg.txt#{neg_tag}]\nPUT 3.=4:\n+hacked");
    let err = super::execute_hashline_edit(&serde_json::json!({"input": neg_input}), &edit_context)
        .expect_err("negative stale offset must not bypass seen_lines");
    assert!(
        err.to_string().contains("not shown by Read/Grep"),
        "{err:#}"
    );

    // Case 3: Idempotent `already_applied` check on recovered stale snapshot.
    let file_idem = shared.paths.cwd.join("idem.txt");
    let idem_v1 = "h1\nh2\nbody\n";
    let idem_tag = {
        let mut store = tool_ctx.snapshots.lock().unwrap();
        store.record(&file_idem, idem_v1, [3]).tag
    };
    std::fs::write(&file_idem, "extra\nh1\nh2\nbody\n")?;
    let idem_input = format!("[idem.txt#{idem_tag}]\nPUT 3.=3:\n+body");
    let idem_out =
        super::execute_hashline_edit(&serde_json::json!({"input": idem_input}), &edit_context)?;
    assert!(idem_out.no_mutation, "expected idempotent no_mutation");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn non_regular_files_and_fifos_do_not_oom_or_hang() -> anyhow::Result<()> {
    let shared = crate::regression::test_context_for_agent_with_config("non-regular-files", |_| {})
        .await
        .map_err(|error| anyhow::anyhow!("{error:#}"))?;
    let tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    let fifo = shared.paths.cwd.join("pipe.fifo");
    let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed");

    let read_tool = super::ReadTool;
    let err_zero = read_tool
        .execute(&serde_json::json!({"path": "/dev/zero"}), &tool_ctx)
        .expect_err("/dev/zero must be rejected");
    assert!(
        err_zero.to_string().contains("not a regular file"),
        "{err_zero:#}"
    );

    let err_fifo = read_tool
        .execute(&serde_json::json!({"path": "pipe.fifo"}), &tool_ctx)
        .expect_err("FIFO must be rejected without blocking");
    assert!(
        err_fifo.to_string().contains("not a regular file"),
        "{err_fifo:#}"
    );
    Ok(())
}
