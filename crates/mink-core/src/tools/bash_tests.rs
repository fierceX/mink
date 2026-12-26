use super::*;
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> std::path::PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "{name}-{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ))
}

#[test]
fn empty_command_error() {
    assert!(execute("", None, 600).is_err());
    assert!(execute("   ", None, 600).is_err());
}

#[test]
fn blocked_command_error() {
    assert!(execute("sudo rm /tmp/foo", None, 600).is_err());
}

#[test]
fn misuse_detector_routes_file_reading_to_read() {
    assert_eq!(
        bash_misuse_capability("cat src/main.rs"),
        Some(crate::tools::semantic_capabilities::ToolSemanticCapability::PathRead)
    );
}

#[test]
fn misuse_detector_routes_search_to_grep() {
    assert_eq!(
        bash_misuse_capability("rg TODO src"),
        Some(crate::tools::semantic_capabilities::ToolSemanticCapability::ContentSearch)
    );
}

#[test]
fn misuse_detector_routes_discovery_to_glob() {
    assert_eq!(
        bash_misuse_capability("find . -name '*.rs'"),
        Some(crate::tools::semantic_capabilities::ToolSemanticCapability::PathDiscovery)
    );
    assert_eq!(
        bash_misuse_capability("rg --files"),
        Some(crate::tools::semantic_capabilities::ToolSemanticCapability::PathDiscovery)
    );
}

#[test]
fn misuse_detector_allows_build_commands() {
    assert!(bash_misuse_capability("cargo test").is_none());
    assert!(bash_misuse_capability("git status --short").is_none());
    assert!(is_focused_verification_command("cargo test"));
    assert!(is_focused_verification_command("git status --short"));
    assert!(!is_focused_verification_command("cargo test; rm file"));
    assert!(!is_focused_verification_command("cargo test > out"));
}

fn routing_state(
    names: &[&str],
) -> (
    crate::tools::surface::ModelToolSurface,
    crate::tools::semantic_capabilities::ResolvedToolCapabilities,
) {
    let mut config =
        crate::context::ToolConfig::from_config(&crate::config::ResolvedConfig::default());
    config.enabled_tools = Some(names.iter().map(|name| (*name).to_string()).collect());
    let resolution = crate::tools::surface::ToolResolutionContext::from_runtime(
        crate::tools::surface::AgentRole::Primary,
        &config,
        false,
    );
    let surface = crate::tools::surface::ModelToolSurface::resolve(
        crate::tools::catalog::ToolCatalog::builtin().unwrap(),
        &config,
        &resolution,
    )
    .unwrap();
    let capabilities = crate::tools::semantic_capabilities::ToolCapabilityRegistry::builtin()
        .resolve(&surface, &resolution)
        .unwrap();
    (surface, capabilities)
}

#[test]
fn misuse_guidance_follows_resolved_provider_matrix() {
    let (bash, bash_caps) = routing_state(&["Bash"]);
    assert!(bash_misuse_guidance("cat file", &bash, &bash_caps).is_none());
    assert!(bash_misuse_guidance("rg term", &bash, &bash_caps).is_none());
    assert!(bash_misuse_guidance("find .", &bash, &bash_caps).is_none());

    let (read, read_caps) = routing_state(&["Bash", "Read"]);
    let guidance = bash_misuse_guidance("cat file", &read, &read_caps).unwrap();
    assert_eq!(
        guidance.referenced_tools,
        ["Read".to_string()].into_iter().collect()
    );
    assert!(bash_misuse_guidance("rg term", &read, &read_caps).is_none());

    let (grep, grep_caps) = routing_state(&["Bash", "Grep"]);
    assert!(bash_misuse_guidance("rg term", &grep, &grep_caps).is_some());
    assert!(bash_misuse_guidance("cat file", &grep, &grep_caps).is_none());

    let (glob, glob_caps) = routing_state(&["Bash", "Glob"]);
    assert!(bash_misuse_guidance("find .", &glob, &glob_caps).is_some());
    assert!(bash_misuse_guidance("cat file", &glob, &glob_caps).is_none());
}

#[test]
fn simple_echo_works() {
    let (result, _) = execute("echo hello", None, 600).unwrap();
    assert!(result.contains("hello"));
}

#[tokio::test]
async fn execute_works_inside_tokio_runtime() {
    let (result, code) = execute_with_interrupt("echo async-ok", None, 600, None).unwrap();
    assert_eq!(code, Some(0));
    assert!(result.contains("async-ok"));
}

#[test]
fn execute_in_dir_uses_requested_cwd() {
    let dir = temp_dir("mink-bash-cwd");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("marker.txt"), "ok").unwrap();

    let (result, code, _) = execute_with_interrupt_in_dir(
        &super::DEFAULT_SHELL_BACKEND,
        "test -f marker.txt && echo found",
        None,
        600,
        600,
        None,
        Some(&dir),
    )
    .unwrap();

    assert_eq!(code, Some(0));
    assert!(result.contains("found"));
    fs::remove_dir_all(&dir).ok();
}

#[test]
fn timeout_kills_long_command() {
    let (result, _) = execute("sleep 10; echo done", Some(1), 600).unwrap();
    assert!(result.contains("timed out"));
    assert!(!result.contains("done"));
}

#[test]
fn timeout_reports_exit_124() {
    let (result, code) = execute("sleep 5", Some(1), 600).unwrap();
    assert!(result.contains("timed out"));
    assert_eq!(
        code, None,
        "timeout is a structured cause, not an exit code"
    );
}

#[test]
fn background_daemon_does_not_hang() {
    let start = std::time::Instant::now();
    let result = execute("sleep 2 &", None, 600);
    assert!(result.is_ok());
    assert!(start.elapsed() < std::time::Duration::from_secs(3));
}

#[test]
fn interrupt_kills_long_command() {
    let interrupt = AtomicBool::new(true);
    let (result, code) =
        execute_with_interrupt("sleep 10; echo done", Some(30), 600, Some(&interrupt)).unwrap();
    assert_eq!(
        code, None,
        "interrupt is a structured cause, not an exit code"
    );
    assert!(result.contains("interrupted"));
    assert!(!result.contains("done"));
}

#[test]
fn default_timeout_is_stable_without_execution_history() {
    let (result, _) = execute("sleep 1; echo done", None, 5).unwrap();
    assert!(result.contains("done"));
}

#[test]
fn explicit_timeout_over_ceiling_fails_closed() {
    for bad in [601u64, 86_400, usize::MAX as u64] {
        let err = execute("true", Some(bad), 600).unwrap_err();
        assert!(
            err.to_string().contains("must not exceed 600"),
            "timeout {bad} should be rejected: {err}"
        );
    }
    // Explicit values within the ceiling (including short 1-5s timeouts used
    // for quick commands) are honored verbatim; 0 falls back to the default.
    assert!(execute("true", Some(1), 0).is_ok());
    assert!(execute("true", Some(5), 0).is_ok());
    assert!(execute("true", Some(600), 0).is_ok());
    assert!(execute("true", Some(0), 60).is_ok());
}

#[test]
fn bash_timeout_honors_configured_ceiling() {
    assert!(
        execute_with_interrupt_in_dir(
            &super::DEFAULT_SHELL_BACKEND,
            "true",
            Some(1_200),
            30,
            1_800,
            None,
            None
        )
        .is_ok()
    );
    let err = execute_with_interrupt_in_dir(
        &super::DEFAULT_SHELL_BACKEND,
        "true",
        Some(1_801),
        30,
        1_800,
        None,
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("must not exceed 1800"), "{err}");
    // A ceiling below the 5s default floor is rejected instead of panicking.
    let err = execute_with_interrupt_in_dir(
        &super::DEFAULT_SHELL_BACKEND,
        "true",
        None,
        30,
        4,
        None,
        None,
    )
    .unwrap_err();
    assert!(err.to_string().contains("at least 5"), "{err}");
}

#[test]
fn timeout_and_interrupt_never_emit_a_pseudo_exit_code() {
    let (result, code) = execute("sleep 5", Some(1), 600).unwrap();
    assert!(result.contains("timed out"));
    assert_eq!(code, None);
    assert!(
        !result.contains("Exit code:") && !result.contains("Exit code 124"),
        "timeout must not masquerade as a process exit: {result}"
    );

    let interrupt = AtomicBool::new(true);
    let (result, code) =
        execute_with_interrupt("sleep 10", Some(30), 600, Some(&interrupt)).unwrap();
    assert!(result.contains("interrupted"));
    assert_eq!(code, None);
    assert!(
        !result.contains("Exit code:") && !result.contains("Exit code 130"),
        "interrupt must not masquerade as a process exit: {result}"
    );
}

#[test]
fn termination_reason_is_structured_for_timeout_and_interrupt() {
    use crate::tools::process::ProcessTermination;

    let (_, code, termination) = execute_with_termination("sleep 5", Some(1), 600, None).unwrap();
    assert_eq!(code, None);
    assert!(
        matches!(termination, ProcessTermination::TimedOut),
        "{termination:?}"
    );

    let interrupt = AtomicBool::new(true);
    let (_, code, termination) =
        execute_with_termination("sleep 10", Some(30), 600, Some(&interrupt)).unwrap();
    assert_eq!(code, None);
    assert!(
        matches!(termination, ProcessTermination::Interrupted),
        "{termination:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn scoped_stop_flag_interrupts_bash_on_cancel_without_setting_interrupt() -> anyhow::Result<()>
{
    let shared = crate::regression::test_context_for_agent("bash-cancel-stop").await?;
    let mut tool_ctx = crate::context::ToolContext::from_shared(&shared);
    let cancel = crate::cancel::CancellationToken::new();
    tool_ctx.cancel = cancel.clone();
    let stop_flag = crate::tools::process::ScopedStopFlag::from_ctx(&tool_ctx);
    let flag_ref = stop_flag.as_atomic();
    assert!(!flag_ref.load(std::sync::atomic::Ordering::SeqCst));
    cancel.cancel();
    // Watcher sets the bridged flag asynchronously on Tokio without triggering `ctx.interrupt`.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while !flag_ref.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("cancel must set ScopedStopFlag");
    assert!(!shared.interrupt.is_set());
    let tool = BashTool;
    let out = crate::tools::runner::ToolExec::execute(
        &tool,
        &serde_json::json!({"command": "sleep 10", "timeout": 30}),
        &tool_ctx,
    )?;
    assert!(!out.success);
    assert!(out.content.contains("interrupted"), "{}", out.content);
    Ok(())
}

#[test]
fn child_shell_strips_api_key_and_mink_secret_env_vars() {
    let mut cmd = std::process::Command::new("sh");
    // Ensure explicit removals remove inherited parent env keys even when set in process env.
    cmd.env("OPENAI_API_KEY", "leak-openai");
    cmd.env("DEEPSEEK_API_KEY", "leak-ds");
    crate::tools::process::strip_secret_env_vars(&mut cmd);
    let envs: std::collections::BTreeMap<_, _> = cmd.get_envs().collect();
    assert_eq!(
        envs.get(std::ffi::OsStr::new("OPENAI_API_KEY")),
        Some(&None)
    );
    assert_eq!(
        envs.get(std::ffi::OsStr::new("DEEPSEEK_API_KEY")),
        Some(&None)
    );
}

#[test]
fn stdin_is_null_so_reading_stdin_returns_eof_without_hanging() {
    let (result, code) = execute("cat; echo eof_ok", Some(5), 600).unwrap();
    assert_eq!(code, Some(0));
    assert!(result.contains("eof_ok"), "{result}");
}

#[cfg(target_os = "freebsd")]
#[test]
fn freebsd_bash_candidates_fall_back_to_usr_local_bin() {
    assert_eq!(BASH_PROGRAMS, &["bash", "/usr/local/bin/bash"]);
}

#[cfg(target_os = "freebsd")]
#[test]
fn freebsd_spawn_bash_falls_back_when_first_candidate_missing() {
    if !std::path::Path::new("/usr/local/bin/bash").is_file() {
        return;
    }
    let output = spawn_bash_with(
        &["mink-definitely-missing-bash", "/usr/local/bin/bash"],
        "true",
        None,
    )
    .unwrap()
    .wait_with_output()
    .unwrap();
    assert!(output.status.success());
}

#[cfg(target_os = "freebsd")]
#[test]
fn freebsd_spawn_bash_missing_reports_install_hint() {
    let error = spawn_bash_with(&["mink-definitely-missing-bash"], "true", None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("pkg install bash"), "{error}");
}
