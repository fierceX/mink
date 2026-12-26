#![cfg(target_os = "macos")]

use axum::Router;
use axum::http::HeaderMap;
use axum::routing::post;
use futures::StreamExt;
use mink::runtime::llm::{
    LlmBackend, LlmEvent, LlmPurpose, LlmRequest, OpenAiCompatibleBackend, OpenAiCompatibleOptions,
};
use mink::runtime::ui::{Display, PresentedToolResultDisplay, StatsSnapshot, ToolCallDisplay};
use mink::runtime::{
    LlmBridgeSpec, LlmBridgeUpstream, SandboxConfig, init_llm_bridge_from_env,
    reexec_in_sandbox_with_bridge,
};
use std::process::{Command, Stdio};
use std::sync::Arc;
use tokio::net::TcpListener;

struct NoopDisplay;
impl Display for NoopDisplay {
    fn render_text(&self, _: &str) {}
    fn render_thinking(&self, _: &str) {}
    fn render_tool_call(&self, _: &ToolCallDisplay) {}
    fn render_tool_result(&self, _: &PresentedToolResultDisplay<'_>) {}
    fn render_stop(&self, _: &str) {}
    fn render_error(&self, _: &str) {}
    fn render_info(&self, _: &str) {}
    fn render_signal(&self, _: &str, _: f64, _: &str) {}
    fn render_retry(&self) {}
    fn render_title_update(&self, _: &str, _: &StatsSnapshot) {}
    fn render_sub_agent_status(&self, _: &str, _: &str, _: u64, _: u64) {}
    fn render_sub_agent_output(&self, _: &str, _: &str, _: &str, _: &str, _: u64, _: u64) {}
    fn render_prompt(&self) {}
    fn render_clear_line(&self) {}
}

fn require_sandbox() -> bool {
    std::env::var("MINK_REQUIRE_SANDBOX").as_deref() == Ok("1")
}

/// Probe invoked by `macos_bridge_e2e_allows_llm_and_blocks_tcp`.
#[test]
fn macos_bridge_probe() {
    let Ok(base_url) = std::env::var("MINK_TEST_MOCK_BASE_URL") else {
        return;
    };
    let Ok(port) = std::env::var("MINK_TEST_MOCK_PORT") else {
        return;
    };

    if std::env::var_os("MINK_SANDBOXED").is_some() {
        init_llm_bridge_from_env();
        assert!(
            std::env::var_os("DEEPSEEK_API_KEY").is_none(),
            "real API key must be stripped from sandbox env"
        );
        if let Some(tok_file) = std::env::var_os("MINK_LLM_BRIDGE_TOKEN_FILE") {
            assert!(
                !std::path::Path::new(&tok_file).exists(),
                "token file must be unlinked during startup"
            );
        }
        let sock_path = std::env::var("MINK_LLM_BRIDGE_SOCK").expect("bridge sock env");
        let bridge_dir = std::path::Path::new(&sock_path).parent().unwrap();
        // Writing to bridge_dir must be denied by SBPL.
        let write_attempt = std::fs::write(bridge_dir.join("tamper"), b"x");
        assert!(
            write_attempt.is_err(),
            "writing inside bridge_dir must fail: {write_attempt:?}"
        );

        // Child tool TCP connection to host loopback must be denied by SBPL.
        let tcp_res = Command::new("/usr/bin/python3")
            .args([
                "-c",
                &format!(
                    "import socket; s=socket.create_connection(('127.0.0.1', {port}), timeout=1); s.close()"
                ),
            ])
            .status()
            .expect("spawn python3");
        assert!(
            !tcp_res.success(),
            "sandboxed child must not connect to loopback TCP port {port}"
        );

        // Agent LLM request via OpenAiCompatibleBackend must succeed over Bridge UDS.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let backend = OpenAiCompatibleBackend::new(OpenAiCompatibleOptions::default());
            let req = LlmRequest {
                purpose: LlmPurpose::Agent,
                model: "mock-model".into(),
                model_alias: None,
                api_url: format!("{base_url}/chat/completions"),
                api_key: String::new(),
                system_prompt: Arc::from(""),
                messages: Arc::new(vec![serde_json::json!({"role":"user","content":"ping"})]),
                tools: Arc::new(Vec::new()),
                max_tokens: 64,
                cancel: mink::runtime::CancellationToken::new(),
                verbose: false,
                display: Arc::new(NoopDisplay),
            };
            let mut stream = backend.stream(req).await.expect("bridge stream open");
            let mut got_text = String::new();
            while let Some(item) = stream.events.next().await {
                if let LlmEvent::Text(ev) = item.expect("sse event") {
                    got_text.push_str(&ev.content);
                }
            }
            assert!(
                got_text.contains("BRIDGE_OK"),
                "unexpected text: {got_text:?}"
            );
        });
        println!("MINK_MACOS_BRIDGE_E2E_OK");
        return;
    }

    let exe = std::env::current_exe().expect("current_exe");
    let cwd = std::env::current_dir().unwrap().display().to_string();
    let cfg = SandboxConfig {
        enabled: true,
        backend: "sandbox-exec".into(),
        write_dirs: vec![cwd],
        allow_network: false,
        ..Default::default()
    };
    let spec = LlmBridgeSpec {
        upstreams: vec![LlmBridgeUpstream {
            base_url,
            api_key: std::env::var("DEEPSEEK_API_KEY").ok(),
            http_timeout_secs: 30,
        }],
        strip_env_vars: Vec::new(),
        managed_provider_env_vars: Vec::new(),
    };
    let args: Vec<String> = std::env::args().collect();
    reexec_in_sandbox_with_bridge(&cfg, Some(spec), &exe, &args);
    unreachable!("reexec_in_sandbox_with_bridge must not return");
}

#[test]
fn macos_bridge_e2e_allows_llm_and_blocks_tcp() {
    // Skip cleanly if nested sandbox-exec is forbidden by the test runner environment.
    let probe = Command::new("sandbox-exec")
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if !probe.is_ok_and(|s| s.success()) {
        if require_sandbox() {
            panic!("sandbox-exec unavailable while MINK_REQUIRE_SANDBOX=1");
        }
        eprintln!("skipping macos_bridge_e2e_allows_llm_and_blocks_tcp: sandbox-exec blocked");
        return;
    }

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let (base_url, port) = (format!("http://{addr}/v1"), addr.port());
    let _server_handle = std::thread::spawn(move || {
        let rt2 = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt2.block_on(async move {
            let app = Router::new().route(
                "/v1/chat/completions",
                post(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("authorization").and_then(|v| v.to_str().ok()),
                        Some("Bearer host-only-secret")
                    );
                    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"BRIDGE_OK\"},\"finish_reason\":null}]}\n\n\
                               data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n\
                               data: [DONE]\n\n";
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "text/event-stream")],
                        sse,
                    )
                }),
            );
            let listener = TcpListener::from_std(std_listener).unwrap();
            let _ = axum::serve(listener, app).await;
        });
    });

    let exe = std::env::current_exe().expect("current_exe");
    let output = Command::new(&exe)
        .args(["--exact", "macos_bridge_probe", "--nocapture"])
        .env("MINK_TEST_MOCK_BASE_URL", &base_url)
        .env("MINK_TEST_MOCK_PORT", port.to_string())
        .env("DEEPSEEK_API_KEY", "host-only-secret")
        .output()
        .expect("run macos_bridge_probe");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "probe failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stdout.contains("MINK_MACOS_BRIDGE_E2E_OK"),
        "missing success marker\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}
