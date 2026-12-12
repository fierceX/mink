use std::process::Command;

#[test]
fn mink_help_uses_mink_binary_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_mink"))
        .arg("--help")
        .output()
        .expect("run mink --help");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Usage: mink [options] [prompt]"));
    assert!(stdout.contains("--agent-jsonl"));
    #[cfg(feature = "tui")]
    assert!(stdout.contains("--tui"));
}

#[test]
fn mink_version_reports_cargo_package_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_mink"))
        .arg("--version")
        .output()
        .expect("run mink --version");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(env!("CARGO_PKG_VERSION")),
        "mink --version must report the crate version, got: {stdout}"
    );
}

#[test]
fn mink_short_version_flag_matches_long_flag() {
    let long = Command::new(env!("CARGO_BIN_EXE_mink"))
        .arg("--version")
        .output()
        .expect("run mink --version");
    let short = Command::new(env!("CARGO_BIN_EXE_mink"))
        .arg("-V")
        .output()
        .expect("run mink -V");
    assert!(short.status.success());
    assert_eq!(
        String::from_utf8_lossy(&long.stdout),
        String::from_utf8_lossy(&short.stdout)
    );
}

#[test]
fn session_check_is_offline_and_read_only() {
    let dir = std::env::temp_dir().join(format!(
        "mink-check-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(
        dir.join("session.json"),
        r#"{"id":"old","created_at":"","updated_at":"","cwd":"."}"#,
    )
    .unwrap();
    for (data, status, code) in [
        ("", "ok", 0),
        ("{", "recoverable", 2),
        ("bad\n", "corrupt", 2),
    ] {
        let path = dir.join("conversation.jsonl");
        std::fs::write(&path, data).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_mink"))
            .args(["session", "check"])
            .arg(&dir)
            .arg("--json")
            .env_remove("DEEPSEEK_API_KEY")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["status"], status);
        assert_eq!(std::fs::read_to_string(path).unwrap(), data);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    }
    std::fs::remove_dir_all(dir).unwrap();
}
