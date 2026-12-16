#![forbid(unsafe_code)]

use anyhow::{Result, bail};
use mink_relay::{RelayServer, RelayServerConfig};
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> Result<()> {
    let mut cfg = RelayServerConfig::default();
    if let Ok(bind) = std::env::var("MINK_RELAY_BIND")
        && !bind.trim().is_empty()
    {
        cfg.bind = bind.trim().parse()?;
    }
    if let Ok(peers) = std::env::var("MINK_RELAY_ALLOW_PEERS") {
        for p in peers.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            cfg.allow_peers.push(p.to_ascii_lowercase());
        }
    }
    for key in ["MINK_RELAY_TOKEN", "MINK_RELAY_TOKEN_SECONDARY"] {
        if let Ok(tok) = std::env::var(key)
            && !tok.is_empty()
        {
            cfg.tokens.push(tok);
        }
    }
    if let Ok(cert) = std::env::var("MINK_RELAY_TLS_CERT")
        && !cert.is_empty()
    {
        cfg.tls_cert_pem = Some(PathBuf::from(cert));
    }
    if let Ok(key) = std::env::var("MINK_RELAY_TLS_KEY")
        && !key.is_empty()
    {
        cfg.tls_key_pem = Some(PathBuf::from(key));
    }
    if std::env::var("MINK_RELAY_UNSAFE_OPEN_DEV").as_deref() == Ok("1") {
        cfg.unsafe_open_dev = true;
    }

    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i]
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF8 argument"))?;
        match arg {
            "-h" | "--help" => {
                print_help();
                return Ok(());
            }
            "-V" | "--version" => {
                println!("mink-relay {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--bind" => {
                let val = args
                    .get(i + 1)
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| anyhow::anyhow!("--bind requires ADDR:PORT"))?;
                cfg.bind = val.parse::<SocketAddr>()?;
                i += 2;
                continue;
            }
            "--allow-peer" => {
                let val = args
                    .get(i + 1)
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| anyhow::anyhow!("--allow-peer requires 64-hex peer id"))?;
                cfg.allow_peers.push(val.trim().to_ascii_lowercase());
                i += 2;
                continue;
            }
            "--token" | "--token-secondary" => {
                let val = args
                    .get(i + 1)
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| anyhow::anyhow!("{arg} requires token value"))?;
                if !val.is_empty() {
                    cfg.tokens.push(val.to_owned());
                }
                i += 2;
                continue;
            }
            "--tls-cert" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("--tls-cert requires path"))?;
                cfg.tls_cert_pem = Some(PathBuf::from(val));
                i += 2;
                continue;
            }
            "--tls-key" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| anyhow::anyhow!("--tls-key requires path"))?;
                cfg.tls_key_pem = Some(PathBuf::from(val));
                i += 2;
                continue;
            }
            "--unsafe-open-dev" => {
                cfg.unsafe_open_dev = true;
            }
            other => bail!("unknown option: {other}"),
        }
        i += 1;
    }

    let server = RelayServer::bind(cfg).await?;
    println!("mink-relay listening on {}", server.local_addr());

    #[cfg(unix)]
    {
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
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

    server.shutdown().await;
    Ok(())
}

fn print_help() {
    println!("mink-relay {}", env!("CARGO_PKG_VERSION"));
    println!();
    println!("Usage: mink-relay [OPTIONS]");
    println!();
    println!("Options:");
    println!("  --bind ADDR:PORT       Listen address (default 127.0.0.1:8443)");
    println!("  --allow-peer PEER_ID   Allowlist 64-hex Ed25519 peer fingerprint (repeatable)");
    println!("  --token TOKEN          Required Bearer access token");
    println!("  --token-secondary TOK  Secondary Bearer token for zero-downtime rotation");
    println!("  --tls-cert PATH        Optional TLS certificate PEM (or run behind Nginx/Caddy)");
    println!("  --tls-key PATH         Optional TLS private key PEM");
    println!("  --unsafe-open-dev      Allow starting without allow-peer or token (dev only)");
    println!("  -V, --version          Show version");
    println!("  -h, --help             Show this help");
}
