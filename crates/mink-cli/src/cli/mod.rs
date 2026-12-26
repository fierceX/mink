use crate::config::{
    CliEarlyExit, apply_config_file, apply_provider_defaults, parse_args, to_override_mask,
    to_resolved, validate_runtime_config,
};
use crate::runtime::ui::{PresentedToolResultDisplay, ToolCallDisplay, ToolResultDisplay};
use crate::runtime::{
    AgentOptions, AgentRuntime, AgentRuntimeHandle, RuntimeResult, TurnOutcome,
    exit_code_from_turn, final_from_outcome,
};
use crate::ui::engine::TerminalDisplay;
use crate::ui::replay::replay_last_turns;
use crate::ui::{Display, SubAgentStreamSink};
use anyhow::Result;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};

pub(crate) enum RuntimeCmd {
    Run {
        input: String,
        done: Option<oneshot::Sender<RuntimeResult<TurnOutcome>>>,
    },
    #[cfg(feature = "tui")]
    RenderTuiStream {
        stream: crate::runtime::AgentEventStream,
        signals: mpsc::UnboundedSender<crate::tui::TuiSignal>,
    },
    Compact,
    Goal(crate::local::GoalCommand),
    SetModel(String),
    Provider {
        args: String,
        done: Option<oneshot::Sender<()>>,
    },
    Interrupt,
    Exit,
}

mod broker;
mod providers;
use providers::RuntimeSession;
#[cfg(feature = "tui")]
pub use providers::RuntimeUpdate;
mod help;
mod repl;
mod sessions;
mod trace;

#[cfg(all(test, feature = "tui"))]
use broker::goal_boundary_signal;
#[cfg(test)]
pub(crate) use broker::start_runtime_broker;
use broker::{GoalTerminalSink, run_turn_rendered};
use help::{print_usage, version_line};
use repl::run_interactive;
use sessions::{list_sessions, list_skills, read_session_alias};

pub struct CliExit {
    pub code: i32,
}

/// Shared binary entrypoint for both `mink` and `mink-core`: installs the
/// terminal-restoring panic hook, bootstraps OS sandboxing before any threads
/// spawn, then starts the Tokio runtime and executes `main_entry`.
pub fn run_cli_binary() -> ! {
    crate::sandbox::init_llm_bridge_from_env();
    install_panic_hook();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let preparsed = match bootstrap_sandbox_with_preparse(&args) {
        Ok(preparsed) => preparsed,
        Err(e) => {
            eprintln!("Error: {e}");
            std::process::exit(1);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Error: failed to start async runtime: {e}");
            std::process::exit(1);
        }
    };
    let code = match runtime.block_on(main_entry_with_preparsed(args, preparsed)) {
        Ok(exit) => exit.code,
        Err(e) => {
            eprintln!("Error: {e}");
            1
        }
    };
    std::process::exit(code);
}

pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        #[cfg(feature = "tui")]
        {
            // Restore all active TUI terminal modes *before* printing the panic
            // payload. Release builds use `panic = "abort"`, so Drop guards
            // never run; in debug builds restoring first also prevents leaving
            // the alternate screen from wiping the panic output.
            crate::tui::restore_terminal_on_exit();
        }
        eprintln!("{info}");
    }));
}

struct PreparsedCli {
    cfg: crate::config::CliConfig,
    provider_defaults_applied: bool,
}

pub async fn main_entry(args: Vec<String>) -> Result<CliExit> {
    main_entry_with_preparsed(args, None).await
}

async fn main_entry_with_preparsed(
    args: Vec<String>,
    preparsed: Option<PreparsedCli>,
) -> Result<CliExit> {
    let cwd = std::env::current_dir()?;
    let home = crate::config::default_home();

    if sessions::is_check(&args) {
        return sessions::check(&args, &home, &cwd).await;
    }
    if trace::is_trace_command(&args) {
        return trace::run_trace_command(&args, &home, &cwd).await;
    }

    let (mut cfg, provider_defaults_applied, sandbox_checked) = match preparsed {
        Some(pre) => (pre.cfg, pre.provider_defaults_applied, true),
        None => {
            let mut cfg = match parse_args(args) {
                Ok(v) => v,
                Err(e) => match e.downcast_ref::<CliEarlyExit>() {
                    Some(CliEarlyExit::Help) => {
                        print_usage();
                        return Ok(CliExit { code: 0 });
                    }
                    Some(CliEarlyExit::Version) => {
                        println!("{}", version_line());
                        return Ok(CliExit { code: 0 });
                    }
                    None => return Err(e),
                },
            };

            if cfg.list_sessions {
                list_sessions(&home, &cwd).await?;
                return Ok(CliExit { code: 0 });
            }
            if cfg.list_skills {
                list_skills();
                return Ok(CliExit { code: 0 });
            }

            apply_config_file(&mut cfg)?;
            if let Some(message) =
                tui_stream_conflict(cfg.tui_mode.enabled(), cfg.agent_jsonl, cfg.output_format)
            {
                anyhow::bail!(message);
            }
            (cfg, false, false)
        }
    };

    if cfg.list_providers {
        let saved = assemble_runtime_options(&cfg, home, cwd)
            .with_project_scoped_sessions()
            .saved_provider()
            .await?;
        println!(
            "{}",
            providers::list(
                &cfg.catalog,
                cfg.provider_id
                    .as_deref()
                    .or(saved.as_deref())
                    .or(cfg.catalog.preferred())
            )
        );
        return Ok(CliExit { code: 0 });
    }
    if cfg.agent_jsonl {
        // Self-sandboxing must happen before reading SDK stdin so the
        // sandboxed child process inherits the original pipe with data intact.
        if !sandbox_checked {
            reexec_if_sandbox(&cfg)?;
        }
        let default_session = if cfg.continue_session {
            crate::runtime::SessionPolicy::ContinueLatest
        } else {
            crate::runtime::SessionPolicy::New
        };
        let overrides = to_override_mask(&cfg.cli_overrides);
        let resolved = to_resolved(&cfg);
        let code = crate::sdk_protocol::run_agent_jsonl_with_providers(
            resolved,
            overrides,
            home,
            cwd,
            default_session,
            cfg.cli_config.as_ref(),
            cfg.provider_id.as_deref(),
        )
        .await;
        return Ok(CliExit { code });
    }

    if !provider_defaults_applied {
        apply_provider_defaults(&mut cfg)?;
    }
    if !sandbox_checked {
        reexec_if_sandbox(&cfg)?;
    }

    validate_runtime_config(&cfg)?;
    let prompt_for_title = (!cfg.prompt.trim().is_empty()).then(|| cfg.prompt.clone());

    // Determine interactive mode early, before ctx creation.
    // StreamJson 输出（--print）没有人类可读输出，
    // 不得落入 REPL（否则 REPL 渲染全部被抑制、只剩 stderr 提示符）。
    let is_stream_json = cfg.output_format == crate::config::OutputFormat::StreamJson;
    let is_interactive = cfg.interactive
        || (cfg.prompt.is_empty() && std::io::stdin().is_terminal() && !is_stream_json);
    cfg.interactive = is_interactive;

    // TUI channels (if tui_mode). Created before display so signal_tx is available.
    #[cfg(feature = "tui")]
    let tui_tx = if cfg.tui_mode.enabled() {
        let (signal_tx, signal_rx) = mpsc::unbounded_channel::<crate::tui::TuiSignal>();
        Some((signal_tx, signal_rx))
    } else {
        None
    };
    #[cfg(not(feature = "tui"))]
    {
        if cfg.tui_mode.enabled() {
            anyhow::bail!("this mink binary was built without the `tui` feature");
        }
    }

    #[cfg(feature = "tui")]
    let display: Arc<dyn Display> = if let Some((ref tx, ..)) = tui_tx {
        Arc::new(crate::tui::TuiDisplay::new(tx.clone())) as Arc<dyn Display>
    } else {
        Arc::new(TerminalDisplay::new(is_interactive, is_stream_json))
    };
    #[cfg(not(feature = "tui"))]
    let display: Arc<dyn Display> = Arc::new(TerminalDisplay::new(is_interactive, is_stream_json));

    // TUI mode: store mpsc sender for sub-agent streaming
    #[cfg(feature = "tui")]
    let sub_stream_tx: Option<Arc<dyn SubAgentStreamSink>> = tui_tx.as_ref().map(|(tx, ..)| {
        Arc::new(crate::tui::TuiSubAgentStreamSink::new(tx.clone())) as Arc<dyn SubAgentStreamSink>
    });
    #[cfg(not(feature = "tui"))]
    let sub_stream_tx: Option<Arc<dyn SubAgentStreamSink>> = None;

    let mut runtime_options =
        assemble_runtime_options(&cfg, home.clone(), cwd.clone()).with_project_scoped_sessions();
    let saved = runtime_options.saved_provider().await?;
    let mut selected = cfg.catalog.select_with_overrides(
        cfg.provider_id.as_deref(),
        saved.as_deref(),
        cfg.cli_overrides
            .api_key
            .then_some(cfg.provider.api_key.as_str()),
        cfg.cli_overrides
            .base_url
            .then_some(cfg.provider.base_url.as_str()),
    )?;
    if selected.named && cfg.cli_overrides.model {
        selected.config.model = Some(cfg.provider.model.clone())
    }
    runtime_options =
        runtime_options.with_provider_profile(&selected, cfg.provider_id.is_some())?;
    if let Some(prompt) = prompt_for_title {
        runtime_options = runtime_options.with_first_prompt(prompt);
    }
    if let Some(sub_stream_tx) = sub_stream_tx.clone() {
        runtime_options = runtime_options.with_sub_stream_tx(sub_stream_tx);
    }
    #[cfg(not(feature = "mcp"))]
    if cfg.mcp_config.is_some() || cfg.trust_project_mcp {
        anyhow::bail!("MCP support is disabled in this build (enable the 'mcp' feature)");
    }
    #[cfg(feature = "mcp")]
    let (mcp_plugin, startup_mcp_warnings): (Option<Arc<mink_mcp::McpPlugin>>, Vec<String>) =
        if !cfg.no_mcp {
            let mut extra_warnings = Vec::new();
            let trust_policy = if cfg.trust_project_mcp {
                if let Err(err) = mink_mcp::record_project_file_trust(&home, &cwd) {
                    extra_warnings.push(format!("Failed to persist project MCP trust: {err:#}"));
                }
                mink_mcp::McpTrustPolicy::TrustAll
            } else {
                mink_mcp::McpTrustPolicy::TrustStore
            };
            let loaded = mink_mcp::load_layered_async(
                home.clone(),
                Some(cwd.clone()),
                cfg.mcp_config.clone(),
                trust_policy,
            )
            .await?;
            if !loaded.config.servers.is_empty() && !is_stream_json {
                let count = loaded.config.servers.len();
                let msg = format!("Connecting to {count} MCP server(s)...");
                if cfg.tui_mode.enabled() {
                    eprintln!("{msg}");
                } else {
                    display.render_info(&msg);
                }
            }
            if loaded.has_any_servers() {
                let plugin = mink_mcp::McpPlugin::connect_loaded_owned(loaded)
                    .await?
                    .with_enabled_tools_hint(cfg.tools.enabled_tools.clone())
                    .with_ptc_exclusive_hint(
                        runtime_options.ptc().mode == crate::runtime::ptc::PtcMode::Exclusive,
                    );
                runtime_options.apply_plugin(
                    &mink_mcp::McpPlugin::from_hub(plugin.hub().clone())
                        .with_enabled_tools_hint(cfg.tools.enabled_tools.clone())
                        .with_ptc_exclusive_hint(
                            runtime_options.ptc().mode == crate::runtime::ptc::PtcMode::Exclusive,
                        ),
                )?;
                (Some(Arc::new(plugin)), extra_warnings)
            } else {
                extra_warnings.extend(loaded.warnings);
                (None, extra_warnings)
            }
        } else {
            (None, Vec::new())
        };
    #[cfg(feature = "mcp")]
    let mcp_status: Option<repl::McpStatusCallback> = mcp_plugin.as_ref().map(|plugin| {
        let plugin = Arc::clone(plugin);
        Arc::new(move || plugin.format_status_report()) as repl::McpStatusCallback
    });
    #[cfg(not(feature = "mcp"))]
    let mcp_status: Option<repl::McpStatusCallback> = None;

    let goal_plugin = {
        let mut plugin = mink_goal::GoalPlugin::new();
        if let Ok(command) = std::env::var("MINK_GOAL_CHECK") {
            plugin =
                plugin.with_verifier(Arc::new(mink_goal::CommandGoalVerifier::new(command, 60)?));
        }
        plugin = plugin.with_event_sink(Arc::new(GoalTerminalSink {
            turns: true,
            display: display.clone(),
            #[cfg(feature = "tui")]
            signals: tui_tx.as_ref().map(|(tx, ..)| tx.clone()),
        }));
        plugin.install_into(&mut runtime_options);
        runtime_options = runtime_options.with_event_sink(Arc::new(GoalTerminalSink {
            turns: false,
            display: display.clone(),
            #[cfg(feature = "tui")]
            signals: tui_tx.as_ref().map(|(tx, ..)| tx.clone()),
        }));
        Some(plugin)
    };
    #[cfg(feature = "tui")]
    let tui_session_id = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
    #[cfg(feature = "tui")]
    if let Some((ref tx, ..)) = tui_tx {
        runtime_options = runtime_options.with_session_event_sink(Arc::new(
            crate::tui::TuiSessionEventSink::new(Arc::clone(&tui_session_id), tx.clone()),
        ));
    }
    let runtime = match AgentRuntime::start(runtime_options).await {
        Ok(rt) => rt,
        Err(error) => {
            #[cfg(feature = "mcp")]
            if let Some(mcp) = &mcp_plugin {
                mcp.shutdown(Duration::from_secs(2)).await;
            }
            return Err(error.into());
        }
    };
    #[cfg(feature = "mcp")]
    if !is_stream_json {
        for warning in &startup_mcp_warnings {
            display.render_info(&format!("MCP warning: {warning}"));
        }
        if let Some(mcp) = &mcp_plugin {
            for warning in mcp.hub().warnings() {
                display.render_info(&format!("MCP warning: {warning}"));
            }
            let untrusted = mcp.hub().untrusted_servers();
            if !untrusted.is_empty() {
                let names = untrusted
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                display.render_info(&format!(
                    "Skipped untrusted project .mcp.json servers: {names} (pass --trust-project-mcp to enable)."
                ));
            }
            let diag = mcp.diagnostics();
            let excluded: Vec<&str> = diag
                .filtered_tools
                .iter()
                .filter(|t| t.reason == mink_mcp::McpToolFilterReason::EnabledToolsWhitelist)
                .map(|t| t.name.as_str())
                .collect();
            if !excluded.is_empty() {
                display.render_info(&format!(
                    "MCP tools excluded by enabled_tools whitelist: {} (run /mcp for details).",
                    excluded.join(", ")
                ));
            }
        }
    }
    let runtime_handle = runtime.handle();
    let goals = if let Some(plugin) = goal_plugin {
        match mink_goal::GoalEngine::attach(runtime_handle.clone(), plugin) {
            Ok(goals) => Some(goals),
            Err(error) => {
                let finish = finish_turn(Err(error.into()), runtime.shutdown()).await;
                #[cfg(feature = "mcp")]
                if let Some(mcp) = &mcp_plugin {
                    mcp.shutdown(Duration::from_secs(2)).await;
                }
                finish?;
                unreachable!("finish_turn always propagates Err")
            }
        }
    } else {
        None
    };
    let session = runtime.session_info().clone();
    #[cfg(feature = "tui")]
    let _ = tui_session_id.set(session.session_id.clone());

    if let Err(error) = runtime_handle.commit_provider_selection().await {
        runtime.shutdown().await?;
        return Err(error);
    }
    for warning in runtime_handle.warnings() {
        display.render_info(&format!("Warning: {warning:?}"));
    }
    let owner = Arc::new(tokio::sync::Mutex::new(RuntimeSession {
        cfg: cfg.clone(),
        selected,
        runtime: Some(runtime),
        goals: goals.clone(),
        home: home.clone(),
        cwd: cwd.clone(),
        display: display.clone(),
        sub_stream_tx,
        id: session.session_id.clone(),
        #[cfg(feature = "mcp")]
        mcp: mcp_plugin.clone(),
        #[cfg(feature = "tui")]
        signals: tui_tx.as_ref().map(|(tx, _)| tx.clone()),
        #[cfg(feature = "tui")]
        tui_session_id,
    }));
    let mut process_exit_code = 0i32;
    let turn_result: anyhow::Result<()> = async {
        if cfg.tui_mode.enabled() {
            #[cfg(feature = "tui")]
            {
                let cmd_tx = broker::session_broker(
                    runtime_handle.clone(),
                    goals.clone(),
                    display.clone(),
                    Some(owner.clone()),
                );
                if let Some((signal_tx, signal_rx)) = tui_tx {
                    let model_label = providers::label(
                        &runtime_handle,
                        &crate::config::resolve_model_label(
                            &runtime_handle.current_model(),
                            &runtime_handle.model_choices().into_iter().collect(),
                        ),
                    );
                    launch_tui_with(crate::tui::run_tui(
                        crate::tui::TuiLaunchConfig {
                            mode: cfg.tui_mode,
                            theme: cfg.tui_theme,
                            context_strategy: cfg.context.strategy.as_str(),
                            initial_model: &model_label,
                            sandbox: &cfg.sandbox,
                        },
                        signal_rx,
                        cmd_tx.clone(),
                        &session,
                        crate::tui::TuiRuntime {
                            handle: runtime_handle.clone(),
                            goals: goals.clone(),
                            signals: signal_tx,
                            mcp_status: mcp_status.clone(),
                        },
                    ))
                    .await?;
                }
            }
            #[cfg(not(feature = "tui"))]
            anyhow::bail!("this mink binary was built without the `tui` feature");
        } else if cfg.prompt == "/goal" || cfg.prompt.starts_with("/goal ") {
            let goals = goals
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("goal engine is unavailable in this mode"))?;
            // Parse before touching the driver: a status or control command must
            // neither start goal execution nor block waiting for it.
            let command = crate::local::parse_goal_command(&cfg.prompt)?;
            let drives = crate::local::goal_command_drives_execution(&command);
            if drives {
                // Arm only: the create/resume command itself starts the run,
                // so this path never schedules a second one.
                goals.start_driver()?;
            }
            display.render_info(&crate::local::execute_goal_command(goals, command).await?);
            if drives {
                let outcome = goals.wait().await?;
                process_exit_code = if outcome.status == mink_goal::GoalStatus::Completed {
                    0
                } else {
                    1
                };
            }
        } else if is_interactive {
            let cmd_tx = broker::session_broker(
                runtime_handle.clone(),
                goals.clone(),
                display.clone(),
                Some(owner.clone()),
            );
            // UI and input wiring are ready: enable scheduling and pick up a
            // goal the previous session left active.
            if let Some(goals) = &goals {
                goals.start_driver_and_run()?;
            }
            display.render_info("mink interactive mode (type 'exit' or Ctrl+D to quit)");
            if !session.is_new {
                let events_path = session.events_path.clone();
                let _ = tokio::task::spawn_blocking(move || replay_last_turns(&events_path)).await;
            }
            run_interactive(cmd_tx, &home, mcp_status).await?;
        } else if !cfg.prompt.is_empty() {
            let outcome =
                run_turn_rendered(&runtime_handle, cfg.prompt.clone(), display.as_ref()).await?;
            emit_stream_json_final_if_needed(&cfg, &outcome);
            process_exit_code = exit_code_from_turn(outcome.status);
        } else {
            let mut input = String::new();
            tokio::io::AsyncReadExt::read_to_string(&mut tokio::io::stdin(), &mut input).await?;
            let outcome = run_turn_rendered(&runtime_handle, input, display.as_ref()).await?;
            emit_stream_json_final_if_needed(&cfg, &outcome);
            process_exit_code = exit_code_from_turn(outcome.status);
        }

        // Auto-generate session title from first user input if missing
        if let Some(runtime) = &owner.lock().await.runtime {
            let _ = runtime.handle().ensure_session_title().await;
        }
        Ok(())
    }
    .await;

    let runtime = owner.lock().await.runtime.take();
    let finish_result = finish_turn(turn_result, async move {
        if let Some(runtime) = runtime {
            runtime.shutdown().await
        } else {
            Ok(())
        }
    })
    .await;
    #[cfg(feature = "mcp")]
    if let Some(mcp) = &mcp_plugin {
        mcp.shutdown(Duration::from_secs(2)).await;
    }
    finish_result?;

    if !session.session_id.is_empty()
        && cfg.output_format != crate::config::OutputFormat::StreamJson
    {
        let alias_label = read_session_alias(&session).await;
        let label = alias_label.as_deref().unwrap_or(&session.session_ref);
        eprintln!(
            "\x1b[90mResume with: --session {}  or  --continue\x1b[0m",
            label
        );
    }

    Ok(CliExit {
        code: process_exit_code,
    })
}

fn assemble_runtime_options(
    cfg: &crate::config::CliConfig,
    home: PathBuf,
    cwd: PathBuf,
) -> AgentOptions {
    let session = if !cfg.session_id.trim().is_empty() {
        crate::runtime::SessionPolicy::UseOrCreate(cfg.session_id.trim().to_string())
    } else if cfg.continue_session {
        crate::runtime::SessionPolicy::ContinueLatest
    } else {
        crate::runtime::SessionPolicy::New
    };
    let first_prompt = (!cfg.prompt.trim().is_empty()).then(|| cfg.prompt.clone());
    crate::config::to_resolved(cfg).into_agent_options(
        home,
        cwd,
        session,
        cfg.interactive,
        first_prompt,
    )
}

/// Run the TUI launcher and surface failures with a stable context prefix.
///
/// Private seam for tests; deliberately not a long-term public launcher
/// trait. `shutdown` still runs in the caller after this returns.
#[cfg(feature = "tui")]
async fn launch_tui_with(
    run: impl std::future::Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    run.await
        .map_err(|error| anyhow::anyhow!("TUI error: {error}"))
}

/// Await the runtime shutdown even when `turn_result` failed, then combine
/// both outcomes (shutdown must run before the process decides the exit code).
async fn finish_turn(
    turn_result: anyhow::Result<()>,
    shutdown: impl std::future::Future<Output = crate::runtime::RuntimeResult<()>>,
) -> anyhow::Result<()> {
    let shutdown_result = shutdown.await;
    combine_turn_and_shutdown(turn_result, shutdown_result)
}

/// Combine the turn result with the shutdown result.
///
/// `shutdown` always runs (including when the turn/TUI failed); a failing
/// cleanup must not mask the primary error, and a primary error must not hide
/// that cleanup also failed.
fn combine_turn_and_shutdown(
    turn_result: anyhow::Result<()>,
    shutdown_result: crate::runtime::RuntimeResult<()>,
) -> anyhow::Result<()> {
    match (turn_result, shutdown_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(error)) => Err(error.into()),
        (Err(primary), Err(cleanup)) => Err(anyhow::anyhow!(
            "{primary:#}; cleanup also failed: {cleanup}"
        )),
    }
}

/// Run sandbox self-re-exec synchronously before spinning up the Tokio runtime
/// so we do not spawn worker threads solely to `execve()` the sandboxed child.
pub fn bootstrap_sandbox_if_needed(args: &[String]) -> Result<()> {
    bootstrap_sandbox_with_preparse(args).map(|_| ())
}

fn bootstrap_sandbox_with_preparse(args: &[String]) -> Result<Option<PreparsedCli>> {
    if sessions::is_check(args) || trace::is_trace_command(args) {
        return Ok(None);
    }
    let mut cfg = match parse_args(args.to_vec()) {
        Ok(v) => v,
        Err(e) if e.downcast_ref::<CliEarlyExit>().is_some() => return Ok(None),
        Err(_) => return Ok(None), // let `main_entry` surface arg errors uniformly
    };
    if cfg.list_sessions || cfg.list_skills {
        return Ok(None);
    }
    apply_config_file(&mut cfg)?;
    if tui_stream_conflict(cfg.tui_mode.enabled(), cfg.agent_jsonl, cfg.output_format).is_some() {
        return Ok(None);
    }
    let mut provider_defaults_applied = false;
    if !cfg.agent_jsonl {
        if apply_provider_defaults(&mut cfg).is_err() {
            return Ok(Some(PreparsedCli {
                cfg,
                provider_defaults_applied: false,
            }));
        }
        provider_defaults_applied = true;
    }
    reexec_if_sandbox(&cfg)?;
    Ok(Some(PreparsedCli {
        cfg,
        provider_defaults_applied,
    }))
}

fn reexec_if_sandbox(cfg: &crate::config::CliConfig) -> Result<()> {
    if cfg.sandbox.is_active() {
        let current_exe = std::env::current_exe().map_err(|error| {
            anyhow::anyhow!("cannot determine current executable path for sandbox re-exec: {error}")
        })?;
        let args: Vec<String> = std::env::args().collect();
        let bridge = if !cfg.sandbox.allow_network {
            build_llm_bridge_spec(cfg)
        } else {
            None
        };
        crate::sandbox::reexec_in_sandbox_with_bridge(&cfg.sandbox, bridge, &current_exe, &args);
    }
    Ok(())
}

fn build_llm_bridge_spec(cfg: &crate::config::CliConfig) -> Option<crate::sandbox::LlmBridgeSpec> {
    let mut upstreams = Vec::new();
    let mut managed_provider_env_vars = Vec::new();
    let mut strip_env_vars = Vec::new();

    let catalog = if cfg.agent_jsonl {
        mink_config::ProviderCatalog::from_layers(None, None, cfg.cli_config.as_ref(), |k| {
            std::env::var(k).ok()
        })
        .ok()
    } else {
        Some(cfg.catalog.clone())
    };

    if let Some(catalog) = catalog.as_ref() {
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
                    upstreams.push(crate::sandbox::LlmBridgeUpstream {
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

    // Include explicit/default endpoint from `cfg.provider` (unnamed mode or CLI override).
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
            upstreams.push(crate::sandbox::LlmBridgeUpstream {
                base_url,
                api_key,
                http_timeout_secs: cfg.provider.http_timeout_secs,
            });
        }
    }

    // Strip any retrieval-only credential env var (never mark as bridge-managed).
    let home = crate::config::default_home();
    if let Ok(Some(user_cfg)) = mink_config::read_config(&home.join(".minkrc"))
        && let Some(env_name) = user_cfg
            .web
            .retrieval
            .as_ref()
            .and_then(|r| r.api_key_env.as_deref())
    {
        strip_env_vars.push(env_name.to_owned());
    }
    if let Some(env_name) = cfg
        .cli_config
        .as_ref()
        .and_then(|d| d.web.retrieval.as_ref())
        .and_then(|r| r.api_key_env.as_deref())
    {
        strip_env_vars.push(env_name.to_owned());
    }

    (!upstreams.is_empty()).then_some(crate::sandbox::LlmBridgeSpec {
        upstreams,
        strip_env_vars,
        managed_provider_env_vars,
    })
}

fn emit_stream_json_final_if_needed(cfg: &crate::config::CliConfig, outcome: &TurnOutcome) {
    if cfg.output_format != crate::config::OutputFormat::StreamJson {
        return;
    }
    crate::sdk_protocol::emit_json_line(&final_from_outcome(outcome));
}

/// `--tui` owns the terminal; stream-json output (`--print`, `--agent-jsonl`)
/// writes machine-readable lines to stdout. Combining them breaks both.
fn tui_stream_conflict(
    tui: bool,
    agent_jsonl: bool,
    output_format: crate::config::OutputFormat,
) -> Option<&'static str> {
    if !tui {
        return None;
    }
    if agent_jsonl {
        return Some("--tui cannot be combined with --agent-jsonl");
    }
    if output_format == crate::config::OutputFormat::StreamJson {
        return Some("--tui cannot be combined with --print/stream-json output");
    }
    None
}

#[cfg(test)]
#[path = "../cli_tests.rs"]
mod tests;
