use anyhow::{Result, bail};
use mink::config_file::layers::{
    ConfigOverrideMask, ResolvedRuntimeConfig, apply_config_sources, apply_env_defaults,
    apply_sandbox_config, default_home,
};
use mink::config_file::{MinkConfigFile, parse_config_file};
use mink::runtime::{
    LlmBridgeSpec, LlmBridgeUpstream, SessionPolicy, init_llm_bridge_from_env,
    reexec_in_sandbox_with_bridge,
};
use mink::sdk_protocol::{emit_failed_parse, run_agent_jsonl_with_providers};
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
    init_llm_bridge_from_env();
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
        let bridge = if !cfg.sandbox.allow_network {
            build_llm_bridge_spec(&cfg, parsed.cli_config.as_ref())
        } else {
            None
        };
        reexec_in_sandbox_with_bridge(&cfg.sandbox, bridge, &current_exe, &raw_args);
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

    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            emit_failed_parse(&format!("failed to determine current directory: {error}"));
            std::process::exit(1);
        }
    };
    let code = runtime.block_on(run_agent_jsonl_with_providers(
        cfg,
        overrides,
        default_home(),
        cwd,
        SessionPolicy::New,
        parsed.cli_config.as_ref(),
        None,
    ));
    std::process::exit(code);
}

fn build_llm_bridge_spec(
    cfg: &ResolvedRuntimeConfig,
    doc: Option<&MinkConfigFile>,
) -> Option<LlmBridgeSpec> {
    let mut upstreams = Vec::new();
    let mut managed_provider_env_vars = Vec::new();
    let mut strip_env_vars = Vec::new();

    if let Ok(catalog) =
        mink_config::ProviderCatalog::from_layers(None, None, doc, |k| std::env::var(k).ok())
    {
        let key_envs = catalog.provider_key_env_names();
        managed_provider_env_vars.extend(key_envs.iter().cloned());
        strip_env_vars.extend(key_envs);
        if catalog.is_named() {
            for p in catalog.available_providers() {
                if let Some(base_url) = p
                    .config
                    .base_url
                    .as_deref()
                    .filter(|u| !u.trim().is_empty())
                {
                    upstreams.push(LlmBridgeUpstream {
                        base_url: base_url.to_string(),
                        api_key: p
                            .credential()
                            .filter(|k| !k.trim().is_empty())
                            .map(str::to_owned),
                        http_timeout_secs: p
                            .config
                            .http_timeout_secs
                            .unwrap_or(cfg.provider.http_timeout_secs),
                    });
                }
            }
        }
    }

    if upstreams.is_empty() || !cfg.provider.base_url.trim().is_empty() {
        let base_url = if cfg.provider.base_url.trim().is_empty() {
            "https://api.deepseek.com/v1".to_string()
        } else {
            cfg.provider.base_url.clone()
        };
        let api_key =
            (!cfg.provider.api_key.trim().is_empty()).then(|| cfg.provider.api_key.clone());
        let has_route = upstreams
            .iter()
            .any(|u| u.base_url.trim_end_matches('/') == base_url.trim_end_matches('/'));
        if !has_route && (api_key.is_some() || !cfg.provider.base_url.trim().is_empty()) {
            upstreams.push(LlmBridgeUpstream {
                base_url,
                api_key,
                http_timeout_secs: cfg.provider.http_timeout_secs,
            });
        }
    }

    if let Some(env_name) = doc
        .and_then(|d| d.web.retrieval.as_ref())
        .and_then(|r| r.api_key_env.as_deref())
    {
        strip_env_vars.push(env_name.to_owned());
    }

    (!upstreams.is_empty()).then_some(LlmBridgeSpec {
        upstreams,
        strip_env_vars,
        managed_provider_env_vars,
    })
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
