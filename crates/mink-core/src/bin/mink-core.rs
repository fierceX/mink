use anyhow::{Result, anyhow, bail};
use mink::config_file::layers::{
    ConfigOverrideMask, ResolvedRuntimeConfig, apply_config_sources, apply_env_defaults,
    apply_provider_defaults, apply_sandbox_config, apply_sdk_request_options, default_home,
    validate_runtime_config,
};
use mink::config_file::{MinkConfigFile, parse_config_file};
use mink::runtime::{
    AgentEventKind, AgentRuntime, RuntimeResult, SessionPolicy, TurnOutcome, exit_code_from_turn,
    final_from_outcome, reexec_in_sandbox, runtime_skills_from_sdk_request,
    skill_discovery_policy_from_sdk_request,
};
use mink::sdk_protocol::{
    PROTOCOL_VERSION, emit_failed_parse, emit_json_line, parse_agent_jsonl_request,
    validate_sdk_request,
};
use std::io::Write;
use std::path::PathBuf;

enum EarlyExit {
    Help,
    Version,
}

struct ParsedArgs {
    agent_jsonl: bool,
    mission_file: Option<PathBuf>,
    cli_config: Option<MinkConfigFile>,
}

fn main() -> ! {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match parse_args(&args) {
        Ok(Ok(parsed)) => parsed,
        Ok(Err(EarlyExit::Help)) => {
            print_usage();
            std::process::exit(0);
        }
        Ok(Err(EarlyExit::Version)) => {
            println!("mink {}", env!("CARGO_PKG_VERSION"));
            std::process::exit(0);
        }
        Err(error) => {
            eprintln!("Error: {error}");
            std::process::exit(1);
        }
    };

    if !parsed.agent_jsonl {
        eprintln!("Error: mink-core requires --agent-jsonl (run mink-core --help for usage)");
        std::process::exit(1);
    }

    let overrides = ConfigOverrideMask {
        output_format: true,
        ..ConfigOverrideMask::default()
    };
    let mut cfg = ResolvedRuntimeConfig {
        output_format: mink::runtime::OutputFormat::StreamJson,
        mission_file: parsed.mission_file,
        ..ResolvedRuntimeConfig::default()
    };
    if let Err(error) = apply_env_defaults(&mut cfg, &overrides, true) {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
    let layers: Vec<&MinkConfigFile> = parsed.cli_config.iter().collect();
    apply_config_sources(&mut cfg, &overrides, &layers);
    apply_sandbox_config(&mut cfg, &layers);

    // Self-sandboxing must run before spinning up Tokio worker threads and
    // before reading stdin so the sandboxed child inherits the pipe intact.
    if cfg.sandbox.is_active() {
        let current_exe = match std::env::current_exe() {
            Ok(exe) => exe,
            Err(error) => {
                eprintln!(
                    "Error: cannot determine current executable path for sandbox re-exec: {error}"
                );
                std::process::exit(1);
            }
        };
        let raw_args: Vec<String> = std::env::args().collect();
        reexec_in_sandbox(&cfg.sandbox, &current_exe, &raw_args);
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("Error: failed to start async runtime: {error}");
            std::process::exit(1);
        }
    };

    let code = match runtime.block_on(run_agent_jsonl(cfg, overrides)) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("Error: {error}");
            1
        }
    };
    std::process::exit(code);
}

fn print_usage() {
    println!(
        "Usage: mink-core [options] [prompt]\n\n\
         Minimal SDK runtime binary for the Agent JSONL protocol.\n\n\
         Options:\n  \
           --agent-jsonl         Read one SdkRequest JSON from stdin and emit JSONL events\n  \
           --config <toml>       Inline TOML configuration overrides\n  \
           --mission <path>      Custom MISSION.md system prompt file\n  \
           -V, --version         Print version and exit\n  \
           -h, --help            Print help and exit"
    );
}

fn parse_args(args: &[String]) -> Result<std::result::Result<ParsedArgs, EarlyExit>> {
    let mut parsed = ParsedArgs {
        agent_jsonl: false,
        mission_file: None,
        cli_config: None,
    };
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        let (flag, inline_val) = if arg.starts_with("--") {
            match arg.split_once('=') {
                Some((name, val)) => (name, Some(val)),
                None => (arg.as_str(), None),
            }
        } else {
            (arg.as_str(), None)
        };
        match flag {
            "-h" | "--help" if inline_val.is_none() => return Ok(Err(EarlyExit::Help)),
            "-V" | "--version" if inline_val.is_none() => return Ok(Err(EarlyExit::Version)),
            "--agent-jsonl" if inline_val.is_none() => {
                parsed.agent_jsonl = true;
                i += 1;
            }
            "--mission" => {
                let (val, step) = take_value(args, i, inline_val)?;
                parsed.mission_file = Some(val.into());
                i += step;
            }
            "--config" => {
                let (toml_str, step) = take_value(args, i, inline_val)?;
                parsed.cli_config = Some(parse_config_file(&toml_str)?);
                i += step;
            }
            _ => bail!("unknown option: {arg}"),
        }
    }
    Ok(Ok(parsed))
}

fn take_value(args: &[String], i: usize, inline: Option<&str>) -> Result<(String, usize)> {
    match inline {
        Some("") => bail!("missing value for {}", args[i]),
        Some(val) => Ok((val.to_string(), 1)),
        None => {
            if i + 1 >= args.len() {
                bail!("missing value for {}", args[i]);
            }
            let value = args[i + 1].clone();
            if value.starts_with('-') && value.len() > 1 {
                bail!("missing value for {}", args[i]);
            }
            Ok((value, 2))
        }
    }
}

async fn run_agent_jsonl(
    mut cfg: ResolvedRuntimeConfig,
    overrides: ConfigOverrideMask,
) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let home = default_home();

    let mut input = String::new();
    tokio::io::AsyncReadExt::read_to_string(&mut tokio::io::stdin(), &mut input).await?;

    let req = match parse_agent_jsonl_request(&input) {
        Ok(req) => req,
        Err(error) => {
            emit_failed_parse(&error);
            return Ok(1);
        }
    };
    if let Some(version) = req.version
        && version != PROTOCOL_VERSION
    {
        emit_failed_parse(&format!(
            "unsupported SDK protocol version: {version}, expected {PROTOCOL_VERSION}"
        ));
        return Ok(1);
    }
    if let Err(error) = validate_sdk_request(&req) {
        emit_failed_parse(&error);
        return Ok(1);
    }

    apply_sdk_request_options(&mut cfg, &overrides, &req);
    apply_provider_defaults(&mut cfg.provider)?;
    if let Err(error) = validate_runtime_config(&cfg) {
        emit_failed_parse(&format!("invalid SDK request: {error}"));
        return Ok(1);
    }

    let session = if !cfg.session_id.trim().is_empty() {
        SessionPolicy::UseOrCreate(cfg.session_id.trim().to_string())
    } else {
        SessionPolicy::New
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

    let runtime = AgentRuntime::start(options).await?;
    let turn_result = run_stream_turn(&runtime, req.prompt).await;
    let shutdown_result = runtime.shutdown().await;

    match (turn_result, shutdown_result) {
        (Ok(outcome), Ok(())) => {
            emit_json_line(&final_from_outcome(&outcome));
            Ok(exit_code_from_turn(outcome.status))
        }
        (Err(error), Ok(())) => Err(error.into()),
        (Ok(_), Err(error)) => Err(error.into()),
        (Err(primary), Err(cleanup)) => Err(anyhow!("{primary}; cleanup also failed: {cleanup}")),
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
                if matches!(status.as_str(), "ok" | "launched" | "running") {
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
