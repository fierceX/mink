#![cfg(target_os = "freebsd")]

use axum::Router;
use axum::http::HeaderMap;
use axum::routing::post;
use futures::StreamExt;
use mink::runtime::llm::{
    LlmBackend, LlmEvent, LlmPurpose, LlmRequest, OpenAiCompatibleBackend, OpenAiCompatibleOptions,
};
use mink::runtime::ui::{Display, PresentedToolResultDisplay, StatsSnapshot, ToolCallDisplay};
use mink::runtime::{
    LlmBridgeSpec, LlmBridgeUpstream, SandboxConfig, init_llm_bridge_from_env, reexec_in_sandbox,
    reexec_in_sandbox_with_bridge,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

static JAIL_TEST_LOCK: Mutex<()> = Mutex::new(());

fn lock_jail_tests() -> std::sync::MutexGuard<'static, ()> {
    JAIL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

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

fn probe_jail_exec() -> Result<String, String> {
    if let Ok(path) = std::env::var("MINK_JAIL_EXEC")
        && Path::new(&path).is_file()
    {
        return Ok(path);
    }
    let default = "/usr/local/bin/mink-jail-exec";
    if Path::new(default).is_file() {
        return Ok(default.to_string());
    }
    Err("mink-jail-exec not installed at /usr/local/bin/mink-jail-exec".into())
}

fn skip_or_panic(reason: &str) {
    if require_sandbox() {
        panic!("FreeBSD jail sandbox required (MINK_REQUIRE_SANDBOX=1) but unavailable: {reason}");
    }
    eprintln!("skipping FreeBSD jail test: {reason}");
}

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = PathBuf::from(format!("/tmp/mink-fb-test-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Probe invoked by `freebsd_jail_bridge_e2e_allows_llm_and_blocks_tcp`.
#[test]
fn freebsd_bridge_probe() {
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
            "real API key must be stripped from jail env"
        );
        if let Some(tok_file) = std::env::var_os("MINK_LLM_BRIDGE_TOKEN_FILE") {
            assert!(
                !Path::new(&tok_file).exists(),
                "token file must be unlinked during startup"
            );
        }

        // TCP to host loopback must fail inside ip4=disable jail.
        let tcp_res = Command::new("/usr/local/bin/python3")
            .args([
                "-c",
                &format!(
                    "import socket; s=socket.create_connection(('127.0.0.1', {port}), timeout=0.5); s.close()"
                ),
            ])
            .status()
            .expect("spawn python3");
        assert!(
            !tcp_res.success(),
            "jailed python3 must not connect to loopback TCP port {port}"
        );

        // External TCP must also fail.
        let ext_tcp = std::net::TcpStream::connect_timeout(
            &"1.1.1.1:443".parse().unwrap(),
            Duration::from_millis(500),
        );
        assert!(
            ext_tcp.is_err(),
            "jailed process must not reach external TCP"
        );

        // Multi-turn streaming LLM calls via OpenAiCompatibleBackend through Bridge UDS.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let backend = OpenAiCompatibleBackend::new(OpenAiCompatibleOptions::default());
            for turn in 1..=2 {
                let req = LlmRequest {
                    purpose: LlmPurpose::Agent,
                    model: "mock-model".into(),
                    model_alias: None,
                    api_url: format!("{base_url}/chat/completions"),
                    api_key: String::new(),
                    system_prompt: Arc::from(""),
                    messages: Arc::new(vec![
                        serde_json::json!({"role":"user","content": format!("turn-{turn}")}),
                    ]),
                    tools: Arc::new(Vec::new()),
                    max_tokens: 64,
                    cancel: mink::runtime::CancellationToken::new(),
                    verbose: false,
                    display: Arc::new(NoopDisplay),
                };
                let mut stream = backend.stream(req).await.expect("bridge stream open");
                let mut got = String::new();
                while let Some(item) = stream.events.next().await {
                    if let LlmEvent::Text(ev) = item.expect("sse event") {
                        got.push_str(&ev.content);
                    }
                }
                assert_eq!(got, format!("FREEBSD_TURN_{turn}"), "turn={turn}");
            }
        });
        println!("MINK_FREEBSD_BRIDGE_E2E_OK");
        return;
    }

    let exe = std::env::current_exe().expect("current_exe");
    let cwd = std::env::current_dir().unwrap().display().to_string();
    let cfg = SandboxConfig {
        enabled: true,
        backend: "jail".into(),
        read_dirs: vec![cwd.clone()],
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
fn freebsd_jail_directory_isolation() {
    let _guard = lock_jail_tests();
    let bin = match probe_jail_exec() {
        Ok(b) => b,
        Err(reason) => {
            skip_or_panic(&reason);
            return;
        }
    };
    let base = make_temp_dir("fs");
    let ro_dir = base.join("ro");
    let rw_dir = base.join("rw");
    let mink_home = base.join("mink_home");
    let hidden_dir = base.join("hidden");
    let ro_file = base.join("safe.conf");
    std::fs::create_dir_all(&ro_dir).unwrap();
    std::fs::create_dir_all(&rw_dir).unwrap();
    std::fs::create_dir_all(&mink_home).unwrap();
    std::fs::create_dir_all(&hidden_dir).unwrap();
    std::fs::write(ro_dir.join("hello.txt"), "RO_CONTENT").unwrap();
    std::fs::write(hidden_dir.join("secret.txt"), "HIDDEN").unwrap();
    std::fs::write(&ro_file, "SAFE_FILE").unwrap();

    let script = format!(
        "set -e; \
         test \"$(cat {ro}/hello.txt)\" = 'RO_CONTENT'; \
         test \"$(cat {rf})\" = 'SAFE_FILE'; \
         echo ok > {rw}/written.txt; \
         echo ok > {mh}/session.txt; \
         if echo nope > {ro}/bad.txt 2>/dev/null; then exit 10; fi; \
         if [ -e {hid}/secret.txt ]; then exit 11; fi; \
         if [ -e /home ] || [ -e /usr/home ]; then exit 12; fi; \
         echo FS_ISOLATION_OK",
        ro = ro_dir.display(),
        rf = ro_file.display(),
        rw = rw_dir.display(),
        mh = mink_home.display(),
        hid = hidden_dir.display(),
    );

    let ro_hello = ro_dir.join("hello.txt");
    let output = Command::new("doas")
        .args([
            "-n",
            &bin,
            "--ro-bind",
            &ro_dir.display().to_string(),
            "--ro-bind",
            &ro_hello.display().to_string(),
            "--ro-bind",
            "/etc/hosts",
            "--ro-bind",
            &ro_file.display().to_string(),
            "--bind",
            &rw_dir.display().to_string(),
            "--bind",
            &mink_home.display().to_string(),
            "--chdir",
            &rw_dir.display().to_string(),
            "--",
            "/bin/sh",
            "-c",
            &script,
        ])
        .output()
        .expect("run mink-jail-exec");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("FS_ISOLATION_OK"),
        "failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert!(rw_dir.join("written.txt").exists());
    assert!(mink_home.join("session.txt").exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn freebsd_jail_bridge_e2e_allows_llm_and_blocks_tcp() {
    let _guard = lock_jail_tests();
    if let Err(reason) = probe_jail_exec() {
        skip_or_panic(&reason);
        return;
    }

    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr = std_listener.local_addr().unwrap();
    let (base_url, port) = (format!("http://{addr}/v1"), addr.port());
    let counter = Arc::new(AtomicUsize::new(0));
    let counter_srv = counter.clone();

    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let app = Router::new().route(
                "/v1/chat/completions",
                post(move |headers: HeaderMap| {
                    let counter_srv = counter_srv.clone();
                    async move {
                        assert_eq!(
                            headers.get("authorization").and_then(|v| v.to_str().ok()),
                            Some("Bearer host-only-secret")
                        );
                        let n = counter_srv.fetch_add(1, Ordering::SeqCst) + 1;
                        let sse = format!(
                            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"FREEBSD_TURN_{n}\"}},\"finish_reason\":null}}]}}\n\n\
                             data: {{\"choices\":[{{\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\n\
                             data: [DONE]\n\n"
                        );
                        (
                            axum::http::StatusCode::OK,
                            [("content-type", "text/event-stream")],
                            sse,
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
            let _ = axum::serve(listener, app).await;
        });
    });

    let exe = std::env::current_exe().expect("current_exe");
    let output = Command::new(&exe)
        .args(["--exact", "freebsd_bridge_probe", "--nocapture"])
        .env("MINK_TEST_MOCK_BASE_URL", &base_url)
        .env("MINK_TEST_MOCK_PORT", port.to_string())
        .env("DEEPSEEK_API_KEY", "host-only-secret")
        .output()
        .expect("run freebsd_bridge_probe");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("MINK_FREEBSD_BRIDGE_E2E_OK"),
        "failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        output.status
    );
    assert_eq!(counter.load(Ordering::SeqCst), 2, "expected 2 LLM turns");
}

/// Probe invoked by `freebsd_jail_sigkill_reaps_grandchild_and_unmounts`.
#[test]
fn freebsd_sigkill_probe() {
    let Ok(token) = std::env::var("MINK_TEST_SIGKILL_TOKEN") else {
        return;
    };
    if std::env::var_os("MINK_SANDBOXED").is_some() {
        let mut child = Command::new("/bin/sh")
            .args([
                "-c",
                &format!("trap '' TERM; echo READY; sleep 31337 # {token}"),
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn grandchild");
        let _ = child.wait();
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let cwd = std::env::current_dir().unwrap().display().to_string();
    let cfg = SandboxConfig {
        enabled: true,
        backend: "jail".into(),
        read_dirs: vec![cwd.clone()],
        write_dirs: vec![cwd],
        allow_network: false,
        ..Default::default()
    };
    let args: Vec<String> = std::env::args().collect();
    reexec_in_sandbox(&cfg, &exe, &args);
    unreachable!("reexec_in_sandbox must not return");
}

#[test]
fn freebsd_jail_sigkill_reaps_grandchild_and_unmounts() {
    let _guard = lock_jail_tests();
    if let Err(reason) = probe_jail_exec() {
        skip_or_panic(&reason);
        return;
    }
    let exe = std::env::current_exe().expect("current_exe");
    let token = format!("mink-fb-sigkill-{}", std::process::id());
    // Wrap in a non-root parent shell (`; true` prevents exec optimization) so
    // `outer` stays owned by our UID while its child `exec()`s setuid `doas -n mink-jail-exec`.
    let mut outer = Command::new("/bin/sh")
        .args([
            "-c",
            "\"$1\" --exact freebsd_sigkill_probe --nocapture; true",
            "sh",
            &exe.display().to_string(),
        ])
        .env("MINK_TEST_SIGKILL_TOKEN", &token)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn outer probe");

    let start = Instant::now();
    let mut seen_grandchild = false;
    while start.elapsed() < Duration::from_secs(5) {
        let check = Command::new("pgrep")
            .args(["-f", "sleep 31337"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if check {
            seen_grandchild = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(seen_grandchild, "grandchild sleep 31337 never started");

    // SIGKILL the non-root outer host process (simulating host crash).
    outer.kill().expect("SIGKILL non-root outer parent");
    let _ = outer.wait();

    let kill_time = Instant::now();
    let mut gone = false;
    while kill_time.elapsed() < Duration::from_secs(2) {
        let alive = Command::new("pgrep")
            .args(["-f", "sleep 31337"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !alive {
            gone = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(gone, "SIGTERM-ignoring grandchild survived outer SIGKILL");

    // Wait briefly for `mink-jail-exec` to finish reverse-order unmount & rmdir
    // after `jail_remove` has already reaped the grandchild.
    let cleanup_deadline = Instant::now() + Duration::from_secs(2);
    let mut leftover_mounts = String::new();
    let mut leftover_dirs = String::new();
    while Instant::now() < cleanup_deadline {
        let mounts = Command::new("mount").output().expect("mount");
        leftover_mounts = String::from_utf8_lossy(&mounts.stdout)
            .lines()
            .filter(|l| l.contains("mink-jail"))
            .collect::<Vec<_>>()
            .join("\n");
        let jdirs = Command::new("doas")
            .args(["-n", "ls", "-A", "/var/run/mink-jail"])
            .output()
            .expect("ls /var/run/mink-jail");
        leftover_dirs = String::from_utf8_lossy(&jdirs.stdout).trim().to_string();
        if leftover_mounts.is_empty() && leftover_dirs.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        leftover_mounts.is_empty(),
        "leftover mink-jail mounts:\n{leftover_mounts}"
    );
    assert!(
        leftover_dirs.is_empty(),
        "leftover /var/run/mink-jail entries:\n{leftover_dirs}"
    );
}

#[test]
fn freebsd_jail_rctl_limits_when_racct_enabled() {
    let bin = match probe_jail_exec() {
        Ok(b) => b,
        Err(reason) => {
            skip_or_panic(&reason);
            return;
        }
    };
    let sysctl = Command::new("sysctl")
        .args(["-n", "kern.racct.enable"])
        .output()
        .expect("sysctl kern.racct.enable");
    let val = String::from_utf8_lossy(&sysctl.stdout).trim().to_string();
    if val != "1" {
        eprintln!(
            "skipping rctl enforcement check: kern.racct.enable={val} (set kern.racct.enable=1 in /boot/loader.conf to enable)"
        );
        return;
    }

    let base = make_temp_dir("rctl");
    let output = Command::new("doas")
        .args([
            "-n",
            &bin,
            "--bind",
            &base.display().to_string(),
            "--chdir",
            &base.display().to_string(),
            "--max-pids",
            "2",
            "--max-memory-mb",
            "64",
            "--",
            "/bin/sh",
            "-c",
            "sleep 1 & sleep 1 & sleep 1 & sleep 1 & wait",
        ])
        .output()
        .expect("run rctl test");
    let _ = std::fs::remove_dir_all(&base);
    // With maxproc=2, spawning multiple background sleeps should fail with EAGAIN.
    assert!(
        !output.status.success(),
        "expected rctl maxproc limit to trigger\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // The memoryuse rule must be accepted by rctl_add_rule(2) without a syntax warning.
    // FreeBSD 15.2 still has an open bug where memoryuse:deny does not enforce anonymous
    // allocations, so do not assert allocation failure here.
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("rctl_add_rule"),
        "rctl memoryuse rule was rejected\nstderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn freebsd_jail_symlink_exe_and_graceful_sigint() {
    let _guard = lock_jail_tests();
    let bin = match probe_jail_exec() {
        Ok(b) => b,
        Err(reason) => {
            skip_or_panic(&reason);
            return;
        }
    };

    // 1. Executing a symlinked binary path must canonicalize and succeed (no ENOENT).
    let base = make_temp_dir("sym-int");
    let sh_link = base.join("sh-link");
    std::os::unix::fs::symlink("/bin/sh", &sh_link).expect("symlink sh");
    let sym_out = Command::new("doas")
        .args([
            "-n",
            &bin,
            "--bind",
            &base.display().to_string(),
            "--chdir",
            &base.display().to_string(),
            "--",
            &sh_link.display().to_string(),
            "-c",
            "echo SYMLINK_EXE_OK",
        ])
        .output()
        .expect("run symlinked exe");
    let sym_stdout = String::from_utf8_lossy(&sym_out.stdout);
    let sym_stderr = String::from_utf8_lossy(&sym_out.stderr);
    assert!(
        sym_out.status.success() && sym_stdout.contains("SYMLINK_EXE_OK"),
        "symlink exe failed ({:?})\nstdout:\n{sym_stdout}\nstderr:\n{sym_stderr}",
        sym_out.status
    );

    // 2. Non-TTY SIGINT must be forwarded gracefully instead of calling jail_remove().
    // Probe whether we can signal a root-owned `doas` supervisor BEFORE spawning
    // it; otherwise `child.kill()` fails with EPERM and `child.wait()` hangs.
    let is_root = unsafe { libc::geteuid() } == 0;
    let can_doas_kill = !is_root
        && Command::new("doas")
            .args(["-n", "/bin/kill", "-0", &std::process::id().to_string()])
            .output()
            .is_ok_and(|o| o.status.success());
    if !is_root && !can_doas_kill {
        eprintln!("skipping SIGINT assertion: doas /bin/kill not permitted in this environment");
        let _ = std::fs::remove_dir_all(&base);
        return;
    }

    let mut child = Command::new("doas")
        .args([
            "-n",
            &bin,
            "--bind",
            &base.display().to_string(),
            "--chdir",
            &base.display().to_string(),
            "--",
            "/bin/sh",
            "-c",
            "trap 'echo CAUGHT_SIGINT; exit 42' INT; echo READY; i=0; while [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn sigint jail");

    let mut stdout = child.stdout.take().expect("piped stdout");
    let mut ready_buf = Vec::new();
    let mut byte = [0u8; 1];
    use std::io::Read;
    while stdout.read_exact(&mut byte).is_ok() {
        ready_buf.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
    }
    assert_eq!(String::from_utf8_lossy(&ready_buf).trim(), "READY");

    if is_root {
        let rc = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
        assert_eq!(
            rc,
            0,
            "failed to send SIGINT to supervisor: {}",
            std::io::Error::last_os_error()
        );
    } else {
        let sig_out = Command::new("doas")
            .args(["-n", "/bin/kill", "-INT", &child.id().to_string()])
            .output()
            .expect("invoke doas /bin/kill -INT");
        assert!(
            sig_out.status.success(),
            "doas /bin/kill -INT failed ({:?})\nstderr:\n{}",
            sig_out.status,
            String::from_utf8_lossy(&sig_out.stderr)
        );
    }

    let mut rest = String::new();
    let _ = stdout.read_to_string(&mut rest);
    let status = child.wait().expect("wait sigint child");
    assert_eq!(
        status.code(),
        Some(42),
        "expected graceful trap exit 42, got {status:?}, rest={rest:?}"
    );
    assert!(
        rest.contains("CAUGHT_SIGINT"),
        "expected CAUGHT_SIGINT, got {rest:?}"
    );

    let _ = std::fs::remove_dir_all(&base);
}
