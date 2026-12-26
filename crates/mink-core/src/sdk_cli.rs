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
    cfg: ResolvedRuntimeConfig,
    overrides: ConfigOverrideMask,
    home: PathBuf,
    cwd: PathBuf,
    default_session: SessionPolicy,
) -> i32 {
    run_agent_jsonl_with_providers(cfg, overrides, home, cwd, default_session, None, None).await
}

/// Version 3 still accepts only model options over stdin. Endpoint definitions
/// come exclusively from an explicit host document, never from the project.
pub async fn run_agent_jsonl_with_providers(
    mut cfg: ResolvedRuntimeConfig,
    overrides: ConfigOverrideMask,
    home: PathBuf,
    cwd: PathBuf,
    default_session: SessionPolicy,
    document: Option<&mink_config::ConfigDocument>,
    explicit: Option<&str>,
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
    let catalog = match mink_config::ProviderCatalog::from_layers(
        None,
        None,
        document,
        crate::sandbox::llm_bridge::env_var_with_bridge,
    ) {
        Ok(catalog) => catalog,
        Err(error) => {
            emit_failed_parse(&error.to_string());
            return 1;
        }
    };
    if !catalog.is_named() && explicit.is_some_and(|id| !catalog.contains(id)) {
        emit_failed_parse("provider not found in explicit configuration");
        return 1;
    }
    if !catalog.is_named()
        && let Err(error) = apply_provider_defaults(&mut cfg.provider)
    {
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
    let provider = cfg.provider.clone();
    let mut options = cfg
        .into_agent_options(home, cwd, session, false, Some(req.prompt.clone()))
        .with_project_scoped_sessions();
    if let Some(layout) = req.options.session.session_layout {
        options = options.with_session_layout(layout);
    }
    options = options.with_web_limits(&req.options.web);
    {
        let configured = async {
            if !catalog.is_named() {
                return options.with_provider_profile(&catalog.resolve("default")?, false);
            }
            let saved = options.saved_provider().await?;
            let mut selected = catalog.select_with_overrides(
                explicit,
                saved.as_deref(),
                overrides.api_key.then_some(provider.api_key.as_str()),
                overrides.base_url.then_some(provider.base_url.as_str()),
            )?;
            if overrides.model || req.options.provider.model.is_some() {
                selected.config.model = Some(provider.model);
            }
            if let Some(timeout) = req.options.provider.http_timeout_secs {
                selected.config.http_timeout_secs = Some(timeout);
            }
            // Explicit v3 overrides have already been applied to options.
            // A provider default can only fill an unspecified field.
            let c = &req.options.context;
            let g = &req.options.generation;
            macro_rules! preserve {
                ($section:ident, $input:ident, $($key:ident),+) => {
                    $(if $input.$key.is_some() { selected.$section.$key = None; })+
                };
            }
            preserve!(
                context,
                c,
                max_context,
                context_compact_pct,
                context_reserve_tokens,
                context_compact_tail_tokens,
                context_compact_max_output_tokens,
                context_compact_input_reduction,
                strategy
            );
            preserve!(
                generation,
                g,
                max_tokens,
                llm_first_event_timeout,
                llm_idle_timeout,
                llm_wait_heartbeat
            );
            options.with_provider_profile(&selected, explicit.is_some())
        }
        .await;
        options = match configured {
            Ok(options) => options,
            Err(error) => {
                emit_failed_parse(&error.to_string());
                return 1;
            }
        };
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
    if let Err(error) = runtime.handle().commit_provider_selection().await {
        let _ = runtime.shutdown().await;
        emit_failed_parse(&error.to_string());
        return 1;
    }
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
