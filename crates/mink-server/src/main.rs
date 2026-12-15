//! mink-server: web workspace server for remote interactive mink sessions.
//!
//! Single binary: REST + SSE API plus the embedded web UI. Sessions live in
//! the default mink home (`~/.mink/projects/...`) and share `events.jsonl`
//! with the TUI, enabling seamless hand-off between terminal and browser.

use anyhow::Result;
use mink_server::api;
use mink_server::session::config::{ServerConfig, validate_runtime_config};
use mink_server::session::registry::Registry;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::TcpListener;
use tower_http::services::{ServeDir, ServeFile};

#[tokio::main]
async fn main() -> Result<()> {
    let (config_path, host_override) = match parse_args(std::env::args_os().skip(1))? {
        ServerArgs::Version => {
            println!("{}", version_line());
            return Ok(());
        }
        ServerArgs::Help => {
            print_usage();
            return Ok(());
        }
        ServerArgs::Serve { config, host } => (config, host),
    };
    let (mut cfg, user_layer, fallback_model) =
        ServerConfig::load_with_user_layer_and_fallback(config_path.as_deref())?;
    if let Some(host) = host_override {
        cfg.host = host;
    }
    validate_runtime_config(&cfg)?;

    let cwd = std::env::current_dir()?;
    let registry = Arc::new(
        Registry::new(cfg.mink_home.clone(), fallback_model, cfg.max_running)
            .with_agent_layer(user_layer)
            .with_user_providers(),
    );
    #[cfg(feature = "mcp-http")]
    if let Err(error) = registry.init_mcp_from_user_layer().await {
        eprintln!("[mink-server] MCP init warning: {error:#}");
    }
    let reaper_registry = registry.clone();
    let idle_close = std::time::Duration::from_secs(cfg.idle_close_secs);
    let reaper = tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
        loop {
            interval.tick().await;
            for (id, project) in reaper_registry.idle_session_ids(idle_close) {
                if let Err(error) = reaper_registry.close(&id, Some(&project)).await {
                    eprintln!("[mink-server] idle close {id} failed: {error:#}");
                }
            }
            // A forced turn timeout finalizes the runtime as `Closed` but the
            // entry stays in the active table until someone removes it; without
            // this sweep it would be listed as active forever and never reaped.
            for (id, project) in reaper_registry.closed_session_ids() {
                if let Err(error) = reaper_registry.close(&id, Some(&project)).await {
                    eprintln!("[mink-server] closed-session reap {id} failed: {error:#}");
                }
            }
        }
    });
    let (shutdown_tx, _shutdown_rx) = tokio::sync::watch::channel(false);
    let state = Arc::new(api::ApiState {
        registry: registry.clone(),
        cwd: cwd.clone(),
        shutdown: shutdown_tx.clone(),
    });
    let allowed_hosts_env = std::env::var("MINK_SERVER_ALLOWED_HOSTS").ok();
    let guard = Arc::new(api::middleware::HostGuardConfig::from_bind_host(
        &cfg.host,
        allowed_hosts_env.as_deref(),
    ));
    if !guard.loopback_only {
        eprintln!(
            "[mink-server] WARNING: listening on non-loopback address {}; run behind TLS and authentication or restrict network access",
            cfg.host
        );
    }

    // Web UI：默认服务嵌入二进制的前端产物（build.rs 自动构建 apps/web 并嵌入）。
    // MINK_SERVER_DEV_WEB 指向目录时改为从磁盘 ServeDir（前端热迭代场景）。
    let dev_web = std::env::var("MINK_SERVER_DEV_WEB").ok();
    let web_dir = match dev_web.as_deref() {
        Some(value) if !value.is_empty() && value != "1" => PathBuf::from(value),
        _ => Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../apps/web")
            .join("dist"),
    };
    let use_embedded = dev_web.is_none() && !mink_server::web_assets::FILES.is_empty();
    let addr = bind_address(&cfg.host, cfg.port);
    let listener = TcpListener::bind(&addr).await?;
    let routes = api::api_routes(state.clone());
    #[cfg(feature = "peer")]
    let (routes, peer_shutdown) = if guard.loopback_only && guard.allowed_hosts.is_empty() {
        mink_server::peer::mount_managed(
            routes,
            state,
            cfg.mink_home.clone(),
            listener.local_addr()?.port(),
        )
        .await
    } else {
        (routes, mink_server::peer::PeerShutdown::none())
    };
    let app = if use_embedded {
        use axum::handler::HandlerWithoutStateExt;
        routes.fallback_service(mink_server::web_assets::embedded_serve.into_service())
    } else {
        let index = web_dir.join("index.html");
        routes.fallback_service(ServeDir::new(&web_dir).not_found_service(ServeFile::new(index)))
    };
    // JSON answers, history pages and the embedded bundle compress on the wire;
    // the tower-http default predicate deliberately leaves SSE out, because a
    // compressor buffering an event stream would add latency to every frame.
    let app = api::middleware::apply_security_layer(app, guard)
        .layer(tower_http::compression::CompressionLayer::new());

    println!(
        "mink-server listening on http://{addr} (home: {})",
        cfg.mink_home.display()
    );
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    if let Some(ref mut stream) = sigterm {
                        stream.recv().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        // Tell open SSE streams to close before waiting for in-flight requests
        // to drain. Without this, axum waits for every SSE connection to end,
        // but those streams only end after shutdown_all() drops the broadcast
        // senders — which is unreachable until server.await returns.
        let _ = shutdown_tx.send(true);
    });
    let serve_result = server.await;
    reaper.abort();
    #[cfg(feature = "peer")]
    peer_shutdown.close().await;
    let shutdown_result = registry.shutdown_all().await;
    serve_result?;
    shutdown_result
}

#[derive(Debug, PartialEq, Eq)]
enum ServerArgs {
    Help,
    Version,
    Serve {
        config: Option<PathBuf>,
        host: Option<String>,
    },
}

/// Parse the process arguments.
///
/// The configuration path stays the single positional argument (the CLI/server
/// contract). `--host` is the only added startup option: the listening *port*
/// keeps its existing `MINK_SERVER_PORT`/TOML sources, so `--port` is rejected
/// as an unknown option.
fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<ServerArgs> {
    let args: Vec<OsString> = args.into_iter().collect();
    let mut config: Option<PathBuf> = None;
    let mut host: Option<String> = None;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        let Some(text) = arg.to_str() else {
            anyhow::bail!("argument is not valid UTF-8; see --help");
        };
        match text {
            "-h" | "--help" => {
                if args.len() > 1 {
                    anyhow::bail!("--help does not take other arguments");
                }
                return Ok(ServerArgs::Help);
            }
            "-V" | "--version" => {
                if args.len() > 1 {
                    anyhow::bail!("--version does not take other arguments");
                }
                return Ok(ServerArgs::Version);
            }
            "--host" => {
                let value = args
                    .get(index + 1)
                    .and_then(|value| value.to_str())
                    .ok_or_else(|| anyhow::anyhow!("--host requires an IP address"))?;
                set_host(&mut host, value)?;
                index += 2;
                continue;
            }
            _ if text.starts_with("--host=") => {
                set_host(&mut host, &text["--host=".len()..])?;
            }
            _ if text.starts_with('-') => anyhow::bail!("unknown option: {text}"),
            _ => {
                if config.is_some() {
                    anyhow::bail!("expected at most one configuration path; see --help");
                }
                config = Some(PathBuf::from(arg));
            }
        }
        index += 1;
    }
    Ok(ServerArgs::Serve { config, host })
}

fn set_host(host: &mut Option<String>, value: &str) -> Result<()> {
    if host.is_some() {
        anyhow::bail!("--host may only be given once");
    }
    let address = value.trim();
    if address.parse::<std::net::IpAddr>().is_err() {
        anyhow::bail!("invalid --host value {value:?}: expected an IPv4 or IPv6 address");
    }
    *host = Some(address.to_string());
    Ok(())
}

/// IPv6 literals need brackets before a port can be appended.
fn bind_address(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn version_line() -> String {
    let git_hash = env!("MINK_GIT_HASH");
    if git_hash.is_empty() {
        format!("mink-server {}", env!("CARGO_PKG_VERSION"))
    } else {
        format!("mink-server {} ({git_hash})", env!("CARGO_PKG_VERSION"))
    }
}

fn print_usage() {
    let program = std::env::args()
        .next()
        .and_then(|arg| {
            std::path::Path::new(&arg)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "mink-server".to_string());
    println!("{}", version_line());
    println!();
    println!("Usage: {program} [CONFIG_PATH] [--host IP]");
    println!();
    println!("Options:");
    println!(
        "  --host IP           Listen address (overrides MINK_SERVER_HOST and config; default 127.0.0.1)"
    );
    println!("  -V, --version       Show version");
    println!("  -h, --help          Show this help");
    println!();
    println!("Config: mink-server.toml path (optional); falls back to ~/.minkrc and environment.");
    println!("Environment: MINK_HOME, MINK_SERVER_HOST, MINK_SERVER_PORT, MINK_SERVER_MAX_RUNNING");
    println!("The listening port has no CLI option; use MINK_SERVER_PORT or the config file.");
}
