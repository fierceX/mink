#![cfg(feature = "sdk-bin")]

use std::process::{Command, Stdio};

#[test]
fn mink_core_help_uses_mink_core_binary_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_mink-core"))
        .arg("--help")
        .output()
        .expect("run mink-core --help");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Usage: mink-core [options] [prompt]"));
    assert!(stdout.contains("--agent-jsonl"));
}

#[test]
fn mink_core_version_reports_mink_core_package_version() {
    let long = Command::new(env!("CARGO_BIN_EXE_mink-core"))
        .arg("--version")
        .output()
        .expect("run mink-core --version");
    assert!(long.status.success());
    let long_stdout = String::from_utf8_lossy(&long.stdout);
    let words: Vec<&str> = long_stdout.split_whitespace().collect();
    assert_eq!(words, ["mink", env!("CARGO_PKG_VERSION")]);

    let short = Command::new(env!("CARGO_BIN_EXE_mink-core"))
        .arg("-V")
        .output()
        .expect("run mink-core -V");
    assert!(short.status.success());
    assert_eq!(long_stdout, String::from_utf8_lossy(&short.stdout));
}

#[test]
fn mink_core_agent_jsonl_parse_failure_keeps_final_schema() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mink-core"))
        .arg("--agent-jsonl")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("DEEPSEEK_BASE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn mink-core --agent-jsonl");

    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(br#"{"version":3}"#)
            .expect("write sdk request");
    }

    let output = child.wait_with_output().expect("wait mink-core");
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let final_line: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("parse final json");

    assert_eq!(final_line["type"], "final");
    assert_eq!(final_line["version"], 3);
    assert_eq!(final_line["status"], "failed");
    assert_eq!(final_line["session_id"], "");
    assert_eq!(final_line["session_ref"], "");
    assert_eq!(final_line["home"], "");
    assert_eq!(final_line["cwd"], "");
    assert_eq!(final_line["events_path"], "");
    assert_eq!(final_line["conversation_path"], "");
    assert_eq!(final_line["artifacts_dir"], "");
    assert_eq!(final_line["summary_path"], "");
    assert_eq!(final_line["tool_call_count"], 0);
    assert_eq!(final_line["tool_error_count"], 0);
    assert!(
        final_line["error"]
            .as_str()
            .unwrap()
            .contains("missing required field prompt")
    );
}

#[test]
fn mink_core_agent_jsonl_valid_request_without_api_key_emits_failed_final() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mink-core"))
        .arg("--agent-jsonl")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("DEEPSEEK_BASE_URL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mink-core --agent-jsonl");

    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(br#"{"version":3,"prompt":"hello"}"#)
            .expect("write sdk request");
    }

    let output = child.wait_with_output().expect("wait mink-core");
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let final_line: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("parse final json");
    assert_eq!(final_line["type"], "final");
    assert_eq!(final_line["version"], 3);
    assert_eq!(final_line["status"], "failed");
    assert!(
        final_line["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no API key"),
        "final error should report missing API key: {final_line}"
    );
}

#[test]
fn mink_core_agent_jsonl_runtime_start_failure_emits_failed_final() {
    let bad_home = std::env::temp_dir().join(format!("mink-bad-home-{}", std::process::id()));
    std::fs::write(&bad_home, b"not-a-directory").expect("write blocker file");

    let mut child = Command::new(env!("CARGO_BIN_EXE_mink-core"))
        .arg("--agent-jsonl")
        .env("DEEPSEEK_API_KEY", "fixture-key")
        .env("MINK_HOME", &bad_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mink-core --agent-jsonl");

    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(br#"{"version":3,"prompt":"hello"}"#)
            .expect("write sdk request");
    }

    let output = child.wait_with_output().expect("wait mink-core");
    let _ = std::fs::remove_file(&bad_home);
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let final_line: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("parse final json");
    assert_eq!(final_line["type"], "final");
    assert_eq!(final_line["version"], 3);
    assert_eq!(final_line["status"], "failed");
    assert!(
        !final_line["error"].as_str().unwrap_or_default().is_empty(),
        "runtime startup failure must populate final error: {final_line}"
    );
}
