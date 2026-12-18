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
    std::fs::write(dir.join("session-format.json"), r#"{"version":2}"#).unwrap();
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
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn offline_commands_resolve_legacy_id_without_migrating() {
    let home = std::env::temp_dir().join(format!("mink-offline-{}", std::process::id()));
    let cwd = home.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let cwd = cwd.canonicalize().unwrap();
    let dir = mink::runtime::session::paths_for(&home, &cwd, "old").session_dir;
    std::fs::create_dir_all(&dir).unwrap();
    let metadata = serde_json::json!({"id":"old","created_at":"","updated_at":"","cwd":cwd});
    std::fs::write(dir.join("session.json"), metadata.to_string()).unwrap();
    let marker = dir.join("session-format.json");
    std::fs::write(&marker, r#"{"version":1}"#).unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_mink"))
            .current_dir(&cwd)
            .env("MINK_HOME", &home)
            .args(args)
            .output()
            .unwrap()
    };
    let check = run(&["session", "check", "old", "--json"]);
    assert_eq!(check.status.code(), Some(2), "{check:?}");
    let report: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(report["status"], "unsupported");
    let trace = run(&["trace", "export", "old", "-o", "trace.json"]);
    assert!(trace.status.success(), "{trace:?}");
    assert!(cwd.join("trace.json").is_file());
    assert_eq!(std::fs::read_to_string(marker).unwrap(), r#"{"version":1}"#);
    assert!(!dir.join("session.lock").exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn interactive_provider_changes_preserve_identity_and_credentials() {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;
    let root = std::env::temp_dir().join(format!("mink-provider-repl-{}", std::process::id()));
    let cwd = root.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let server = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = server.local_addr().unwrap();
    std::fs::write(
        root.join(".minkrc"),
        format!(
            r#"
[provider]
default="first"
[providers.first]
model="fast"
api_key_env="TEST_API_KEY"
base_url="http://{address}/one"
[providers.first.model_aliases]
fast="model-one"
[web.retrieval]
api_key_env="TEST_RETRIEVAL"
[providers.first.web]
client=true
[providers.second]
model="fast"
auth="none"
base_url="http://{address}/two"
[providers.second.model_aliases]
fast="model-two"
[providers.second.tools]
exclude_tools=["Bash"]
[recovery]
request_max_retries=0
request_timeout_secs=8
"#
        ),
    )
    .unwrap();
    let run = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_mink"));
        cmd.current_dir(&cwd)
            .env("MINK_HOME", &root)
            .env("TEST_API_KEY", "expected-test-key")
            .env("TEST_RETRIEVAL", "retrieval-secret")
            .env("DEEPSEEK_API_KEY", "must-not-leak")
            .env("MODEL", "ignored")
            .env("MINK_PROVIDER", "first")
            .args(["--no-mcp", "--session", "switch-test"]);
        cmd
    };
    let responder = std::thread::spawn(move || {
        let mut captures = Vec::new();
        server.set_nonblocking(true).unwrap();
        let start = std::time::Instant::now();
        while captures.len() < 4 && start.elapsed().as_secs() < 12 {
            let Ok((mut socket, _)) = server.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut input = BufReader::new(&socket);
            let mut headers = String::new();
            let mut bytes = 0;
            loop {
                let mut line = String::new();
                if input.read_line(&mut line).unwrap() == 0 || line.trim().is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                    bytes = n.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            let mut body = vec![0; bytes];
            input.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(
                !headers.contains("retrieval-secret")
                    && !body.to_string().contains("retrieval-secret")
            );
            let tools = body["tools"].as_array().unwrap();
            for name in ["WebSearch", "WebFetch", "Bash"] {
                assert_eq!(
                    tools.iter().any(|tool| tool["function"]["name"] == name),
                    captures.is_empty(),
                    "{name}"
                );
            }
            captures.push((headers.to_ascii_lowercase(), body["model"].clone()));
            let response = "data: {\"choices\":[{\"delta\":{\"content\":\"pong\"}}]}\n\ndata: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}]}\n\ndata: [DONE]\n\n";
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).unwrap();
        }
        captures
    });
    let mut child = run()
        .args(["--interactive"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"/flash\n/pro\nfirst turn\n/provider second\nsecond turn\nexit\n")
        .unwrap();
    let first = child.wait_with_output().unwrap();
    let resumed = run().arg("third turn").output().unwrap();
    let mut jsonl = run()
        .args(["--agent-jsonl", "--provider", "second", "--config"])
        .arg(std::fs::read_to_string(root.join(".minkrc")).unwrap())
        .env("DEEPSEEK_BASE_URL", format!("http://{address}/legacy"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    jsonl
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"version":3,"prompt":"fourth turn","session_id":"switch-test","options":{"web":{"client":true}}}"#)
        .unwrap();
    let sdk = jsonl.wait_with_output().unwrap();
    assert!(sdk.status.success(), "{sdk:?}");
    let final_line = String::from_utf8(sdk.stdout).unwrap();
    let result: serde_json::Value =
        serde_json::from_str(final_line.lines().last().unwrap()).unwrap();
    assert_eq!(result["version"], 3);
    let captures = responder.join().unwrap();
    assert_eq!(captures.len(), 4, "{first:?} {resumed:?}");
    assert!(
        first.status.success() && resumed.status.success(),
        "{first:?} {resumed:?}"
    );
    assert!(
        captures[0]
            .0
            .contains("authorization: bearer expected-test-key")
    );
    assert_eq!(captures[0].1, "model-one");
    for (headers, model) in &captures[1..] {
        assert!(
            headers.starts_with("post /two/chat/completions ")
                && !headers.contains("authorization:")
        );
        assert_eq!(model, "model-two");
    }
    // A following exit must not overtake an accepted switch in the broker.
    let mut final_switch = run()
        .arg("--interactive")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    final_switch
        .stdin
        .take()
        .unwrap()
        .write_all(b"/provider first\nexit\n")
        .unwrap();
    let last = final_switch.wait_with_output().unwrap();
    assert!(last.status.success(), "{last:?}");
    let listing = run().arg("--list-providers").output().unwrap();
    assert!(
        String::from_utf8_lossy(&listing.stdout).contains("* first"),
        "{last:?} {listing:?}"
    );
    std::fs::remove_dir_all(root).unwrap();
}
