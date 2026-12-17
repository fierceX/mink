use mink::runtime::{AgentOptions, AgentRuntime, IntegrityStatus::*, SessionPolicy, SessionReader};
use std::fs;

#[tokio::test]
async fn checks_persisted_references_without_writable_startup() {
    let root = std::env::temp_dir().join(format!(
        "mink-integrity-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let options = AgentOptions::new(root.join("home"), &root)
        .with_session(SessionPolicy::UseOrCreate("check".into()));
    fs::create_dir_all(&root).unwrap();
    let a = AgentRuntime::start(options).await.unwrap();
    let dir = a.session_info().session_dir();
    a.shutdown().await.unwrap();
    let reader = SessionReader::new(&dir);
    let check = || reader.integrity_check().unwrap();
    assert_eq!(check().status, Ok);
    let call = r#"{"_mink":{"turn_seq":0,"step_seq":0},"role":"assistant","content":[{"type":"tool_use","id":"A","name":"Read","input":{}}]}"#;
    let result = r#"{"_mink":{"turn_seq":0,"step_seq":0},"role":"user","content":[{"type":"tool_result","tool_use_id":"A","content":"ok"}]}"#;
    let history = dir.join("conversation.jsonl");
    fs::write(
        &history,
        "{\"role\":\"user\",\"content\":\"missing address\"}\n",
    )
    .unwrap();
    assert_eq!(check().status, Corrupt);
    let second_call = call.replace("\"step_seq\":0", "\"step_seq\":1");
    let second_result = result.replace("\"step_seq\":0", "\"step_seq\":1");
    let data = format!("{call}\n\n{result}\n{second_call}\n");
    fs::write(&history, &data).unwrap();
    let report = check();
    assert_eq!(report.status, NeedsReview);
    assert_eq!(report.messages, 3);
    assert_eq!(report.physical_lines, 4);
    assert_eq!(fs::read_to_string(&history).unwrap(), data);
    fs::write(&history, format!("{data}{second_result}\n")).unwrap();
    assert_eq!(check().status, Ok);
    fs::write(
        dir.join("context-state.json"),
        r#"{"active_start":1,"summary":"s"}"#,
    )
    .unwrap();
    assert_eq!(check().status, Corrupt);
    fs::write(
        dir.join("context-state.json"),
        r#"{"active_start":0,"summary":"","omitted_ranges":[{"start":1,"end":3}]}"#,
    )
    .unwrap();
    assert_eq!(check().status, Corrupt);
    fs::remove_file(dir.join("context-state.json")).unwrap();
    for (file, contents) in [
        ("inputs.json", "{}"),
        ("todos.json", r#"{"version":1}"#),
        ("plan-transaction.json", r#"{"version":1}"#),
        (
            "artifacts/index.jsonl",
            "{\"id\":\"a\",\"tool\":\"x\",\"path\":\"a.txt\",\"bytes\":1,\"created_at\":\"\",\"description\":\"\"}\n",
        ),
        ("turns.jsonl", "{}\n"),
        ("usage.jsonl", "{}\n"),
        ("events.jsonl", "{bad}\n"),
    ] {
        let path = dir.join(file);
        let old = fs::read(&path).ok();
        fs::write(&path, contents).unwrap();
        let report = check();
        assert_ne!(report.status, Ok, "{file}");
        assert!(report.findings.iter().any(|f| f.file == file));
        if let Some(old) = old {
            fs::write(&path, old).unwrap()
        } else {
            fs::remove_file(&path).unwrap()
        }
    }
    fs::write(dir.join("session-format.json"), r#"{"version":99}"#).unwrap();
    assert_eq!(check().status, Unsupported);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn migrated_v1_session_with_edge_cases_passes_integrity_and_runtime_start() {
    let root = std::env::temp_dir().join(format!(
        "mink-migrate-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let home = root.join("home");
    let session_dir = home.join("v1-session");
    let child_dir = session_dir.join("subagents/sub_1");
    fs::create_dir_all(&child_dir).unwrap();

    fs::write(
        session_dir.join("session.json"),
        r#"{"id":"v1-session","created_at":"2026-10-01T00:00:00Z","updated_at":"2026-10-01T00:00:00Z","cwd":"/tmp"}"#,
    )
    .unwrap();
    fs::write(session_dir.join("session-format.json"), r#"{"version":1}"#).unwrap();
    let line1 = "{\"role\":\"user\",\"content\":\"hello\u{2028}world\"}";
    let line2 =
        "{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\u{2029}done\"}]}";
    let line3 = "{\"role\":\"user\",\"content\":\"follow\",\"internal\":true,\"_mink\":{\"input_id\":\"in_1\",\"guidance\":false}}";
    let line4 = "{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"reply\"}]}";
    fs::write(
        session_dir.join("conversation.jsonl"),
        format!("{line1}\n{line2}\n{line3}\n{line4}\n"),
    )
    .unwrap();
    fs::write(
        session_dir.join("turns.jsonl"),
        "{\"version\":1,\"billing_turn_id\":\"turn-1\",\"started_at\":\"2026-10-01T00:00:00Z\",\"completed_at\":\"2026-10-01T00:00:01Z\",\"elapsed_ms\":1000,\"status\":\"ok\",\"user\":\"hello\u{2028}world\",\"assistant\":\"ok\u{2029}done\",\"tool_call_count\":0,\"tool_error_count\":0,\"start_seq\":0,\"end_seq\":2}\n\
         {\"version\":1,\"billing_turn_id\":\"turn-2\",\"started_at\":\"2026-10-01T00:00:02Z\",\"completed_at\":\"2026-10-01T00:00:03Z\",\"elapsed_ms\":1000,\"status\":\"ok\",\"user\":\"follow\",\"assistant\":\"reply\",\"tool_call_count\":0,\"tool_error_count\":0,\"start_seq\":2,\"end_seq\":4}\n",
    )
    .unwrap();
    fs::write(
        session_dir.join("context-state.json"),
        r#"{"active_start":2,"summary":"first turn"}"#,
    )
    .unwrap();

    fs::write(
        child_dir.join("session.json"),
        r#"{"id":"sub_1","parent":"v1-session","created_at":"2026-10-01T00:00:00Z","updated_at":"2026-10-01T00:00:00Z","cwd":"/tmp"}"#,
    )
    .unwrap();
    fs::write(child_dir.join("session-format.json"), r#"{"version":1}"#).unwrap();
    fs::write(
        child_dir.join("conversation.jsonl"),
        "{\"role\":\"user\",\"content\":\"sub\"}\n",
    )
    .unwrap();

    let script = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .unwrap()
        .join("scripts/migrate_sessions_v1_to_v2.py");
    let output = std::process::Command::new("python3")
        .arg(&script)
        .arg(&session_dir)
        .arg("--apply")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "migration failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let report = SessionReader::new(&session_dir).integrity_check().unwrap();
    assert_eq!(report.status, Ok, "{:?}", report.findings);

    let rt = AgentRuntime::start(
        AgentOptions::new(&home, &root)
            .with_direct_sessions()
            .with_session(SessionPolicy::Resume("v1-session".into())),
    )
    .await
    .unwrap();
    rt.shutdown().await.unwrap();
    fs::remove_dir_all(root).unwrap();
}
