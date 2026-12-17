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
