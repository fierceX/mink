//! Shared `--agent-jsonl` entrypoint used by both `mink-core` (`sdk-bin`)
//! and `mink` (`mink-cli`).

use std::io::Write;
use std::path::PathBuf;

use crate::config_file::layers::{
    ConfigOverrideMask, ResolvedRuntimeConfig, apply_provider_defaults, apply_sdk_request_options,
    validate_runtime_config,
};
use crate::events::subagent_status::{LAUNCHED, OK, RUNNING};
use crate::runtime::{
    AgentEventKind, AgentRuntime, RuntimeResult, SessionPolicy, TurnOutcome, exit_code_from_turn,
    final_from_outcome, runtime_skills_from_sdk_request, skill_discovery_policy_from_sdk_request,
};
use crate::sdk_protocol::{
    PROTOCOL_VERSION, emit_failed_parse, emit_json_line, parse_agent_jsonl_request,
    validate_sdk_request,
};

/// Execute a single `--agent-jsonl` turn reading one `SdkRequest` from stdin
/// and emitting terminal `final` JSONL events for both success and startup/run
/// failures.
pub async fn run_agent_jsonl(
    mut cfg: ResolvedRuntimeConfig,
    overrides: ConfigOverrideMask,
    home: PathBuf,
    cwd: PathBuf,
    default_session: SessionPolicy,
) -> i32 {
    let mut input = String::new();
    if let Err(error) =
        tokio::io::AsyncReadExt::read_to_string(&mut tokio::io::stdin(), &mut input).await
    {
        emit_failed_parse(&format!("failed to read SDK request: {error}"));
        return 1;
    }

    let req = match parse_agent_jsonl_request(&input) {
        Ok(req) => req,
        Err(error) => {
            emit_failed_parse(&error);
            return 1;
        }
    };
    if let Some(version) = req.version
        && version != PROTOCOL_VERSION
    {
        emit_failed_parse(&format!(
            "unsupported SDK protocol version: {version}, expected {PROTOCOL_VERSION}"
        ));
        return 1;
    }
    if let Err(error) = validate_sdk_request(&req) {
        emit_failed_parse(&error);
        return 1;
    }

    apply_sdk_request_options(&mut cfg, &overrides, &req);
    if let Err(error) = apply_provider_defaults(&mut cfg.provider) {
        emit_failed_parse(&error.to_string());
        return 1;
    }
    if let Err(error) = validate_runtime_config(&cfg) {
        emit_failed_parse(&format!("invalid SDK request: {error}"));
        return 1;
    }

    let session = if !cfg.session_id.trim().is_empty() {
        SessionPolicy::UseOrCreate(cfg.session_id.trim().to_string())
    } else {
        default_session
    };
    let mut options = cfg
        .into_agent_options(home, cwd, session, false, Some(req.prompt.clone()))
        .with_project_scoped_sessions();
    if let Some(layout) = req.options.session.session_layout {
        options = options.with_session_layout(layout);
    }
    for skill in runtime_skills_from_sdk_request(&req) {
        options = options.with_runtime_skill(skill);
    }
    if let Some(policy) = skill_discovery_policy_from_sdk_request(&req) {
        options = options.with_skill_discovery_policy(policy);
    }

    let runtime = match AgentRuntime::start(options).await {
        Ok(runtime) => runtime,
        Err(error) => {
            emit_failed_parse(&error.to_string());
            return 1;
        }
    };
    let turn_result = run_stream_turn(&runtime, req.prompt).await;
    let shutdown_result = runtime.shutdown().await;

    match (turn_result, shutdown_result) {
        (Ok(outcome), Ok(())) => {
            emit_json_line(&final_from_outcome(&outcome));
            exit_code_from_turn(outcome.status)
        }
        (Err(error), Ok(())) | (Ok(_), Err(error)) => {
            emit_failed_parse(&error.to_string());
            1
        }
        (Err(primary), Err(cleanup)) => {
            emit_failed_parse(&format!("{primary}; cleanup also failed: {cleanup}"));
            1
        }
    }
}

async fn run_stream_turn(runtime: &AgentRuntime, prompt: String) -> RuntimeResult<TurnOutcome> {
    let mut stream = runtime.handle().stream_turn(prompt)?;
    while let Some(event) = stream.recv().await {
        match event.kind {
            AgentEventKind::Error { message } => {
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr, "\x1b[31mError: {}\x1b[0m", strip_control(&message));
            }
            AgentEventKind::Retry => {
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr, "RETRY");
            }
            AgentEventKind::Info { message } => {
                let mut stderr = std::io::stderr().lock();
                let _ = writeln!(stderr, "\x1b[36m{}\x1b[0m", strip_control(&message));
            }
            AgentEventKind::SubAgentStatus {
                session_id,
                status,
                in_tokens,
                out_tokens,
                ..
            } => {
                let mut stderr = std::io::stderr().lock();
                if matches!(status.as_str(), OK | LAUNCHED | RUNNING) {
                    let _ = writeln!(
                        stderr,
                        "\x1b[35m[sub-agent {session_id}] {status} (in={in_tokens}, out={out_tokens})\x1b[0m"
                    );
                } else {
                    let _ = writeln!(stderr, "\x1b[31m[sub-agent {session_id}] failed\x1b[0m");
                }
            }
            _ => {}
        }
    }
    stream.outcome().await
}

fn strip_control(input: &str) -> String {
    input
        .chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        .collect()
}
