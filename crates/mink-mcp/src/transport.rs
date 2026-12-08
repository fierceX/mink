use crate::config::McpTransportConfig;
use anyhow::{Result, bail};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const MAX_STDERR_LINES: usize = 64;
#[cfg(feature = "stdio")]
const MAX_STDERR_LINE_BYTES: usize = 4096;

pub type StderrTail = Arc<Mutex<VecDeque<String>>>;

pub fn new_stderr_tail() -> StderrTail {
    Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES)))
}

#[cfg(feature = "stdio")]
pub fn spawn_stdio_transport(
    server_name: &str,
    transport: &McpTransportConfig,
    stderr_tail: StderrTail,
    secrets: Arc<Vec<String>>,
) -> Result<rmcp::transport::TokioChildProcess> {
    use crate::config::redact_secrets;
    use anyhow::Context;
    use rmcp::transport::TokioChildProcess;
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;
    use tokio::process::Command;

    let McpTransportConfig::Stdio {
        command,
        args,
        env,
        cwd,
    } = transport
    else {
        bail!("expected stdio transport config for '{server_name}'");
    };

    let mut cmd = Command::new(command);
    cmd.args(args);
    cmd.env_clear();
    apply_safe_baseline_env(&mut cmd);
    cmd.envs(env);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.kill_on_drop(true);

    let (proc, stderr) = TokioChildProcess::builder(cmd)
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn stdio MCP server '{server_name}' ({command})"))?;

    if let Some(mut stderr) = stderr {
        tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            let mut line_buf: Vec<u8> = Vec::with_capacity(512);
            let mut truncated = false;

            let push_line = |buf: &mut Vec<u8>, was_truncated: &mut bool| {
                if buf.is_empty() && !*was_truncated {
                    return;
                }
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
                let raw = String::from_utf8_lossy(buf);
                let mut clean = redact_secrets(&raw, &secrets);
                if *was_truncated {
                    clean.push_str(" ...[truncated]");
                }
                let mut tail = stderr_tail.lock().unwrap_or_else(|e| e.into_inner());
                if tail.len() >= MAX_STDERR_LINES {
                    tail.pop_front();
                }
                tail.push_back(clean);
                buf.clear();
                *was_truncated = false;
            };

            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) => {
                        push_line(&mut line_buf, &mut truncated);
                        break;
                    }
                    Ok(n) => {
                        for &byte in &chunk[..n] {
                            if byte == b'\n' {
                                push_line(&mut line_buf, &mut truncated);
                            } else if line_buf.len() < MAX_STDERR_LINE_BYTES {
                                line_buf.push(byte);
                            } else {
                                truncated = true;
                            }
                        }
                    }
                    Err(_) => {
                        push_line(&mut line_buf, &mut truncated);
                        break;
                    }
                }
            }
        });
    }

    Ok(proc)
}

#[cfg(not(feature = "stdio"))]
pub fn spawn_stdio_transport(
    server_name: &str,
    _transport: &McpTransportConfig,
    _stderr_tail: StderrTail,
    _secrets: Arc<Vec<String>>,
) -> Result<()> {
    bail!(
        "MCP server '{server_name}' uses stdio transport, which is disabled in this build (enable the 'stdio' feature)"
    )
}

#[cfg(feature = "stdio")]
fn apply_safe_baseline_env(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    const BASELINE_KEYS: &[&str] = &[
        "PATH", "HOME", "USER", "LOGNAME", "LANG", "LC_ALL", "LC_CTYPE", "TMPDIR", "SHELL",
    ];
    #[cfg(windows)]
    const BASELINE_KEYS: &[&str] = &[
        "PATH",
        "USERPROFILE",
        "SYSTEMROOT",
        "COMSPEC",
        "PATHEXT",
        "TEMP",
        "TMP",
        "APPDATA",
        "LOCALAPPDATA",
    ];

    for key in BASELINE_KEYS {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
}

#[cfg(feature = "streamable-http")]
pub fn build_http_transport_config(
    server_name: &str,
    transport: &McpTransportConfig,
) -> Result<rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig> {
    use anyhow::Context;
    use reqwest::header::{HeaderName, HeaderValue};
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use std::collections::HashMap;

    let McpTransportConfig::StreamableHttp {
        url,
        headers,
        allow_stateless,
    } = transport
    else {
        bail!("expected streamable-http transport config for '{server_name}'");
    };

    let lower_url = url.to_ascii_lowercase();
    if !lower_url.starts_with("http://") && !lower_url.starts_with("https://") {
        bail!("MCP HTTP server '{server_name}' URL must use http:// or https://");
    }

    let mut header_map = HashMap::with_capacity(headers.len());
    let mut seen_header_names: HashMap<String, String> = HashMap::with_capacity(headers.len());
    let mut auth_header: Option<String> = None;

    for (name, value) in headers {
        let lower = name.to_ascii_lowercase();
        if let Some(prev) = seen_header_names.insert(lower.clone(), name.clone()) {
            bail!(
                "duplicate HTTP header '{name}' collides case-insensitively with '{prev}' on MCP server '{server_name}'"
            );
        }
        if lower == "authorization" {
            let trimmed = value.trim();
            if trimmed.len() > "bearer ".len()
                && trimmed[.."bearer ".len()].eq_ignore_ascii_case("bearer ")
            {
                let token = trimmed["bearer ".len()..].trim();
                if !token.is_empty() {
                    let formatted = format!("Bearer {token}");
                    HeaderValue::from_str(&formatted).with_context(|| {
                        format!(
                            "invalid Authorization Bearer header value on MCP server '{server_name}'"
                        )
                    })?;
                    auth_header = Some(token.to_string());
                    continue;
                }
            }
        }

        let header_name = HeaderName::from_bytes(name.as_bytes()).with_context(|| {
            format!("invalid HTTP header name '{name}' for MCP server '{server_name}'")
        })?;
        let mut header_value = HeaderValue::from_str(value).with_context(|| {
            format!("invalid HTTP header value for '{name}' on MCP server '{server_name}'")
        })?;
        let is_sensitive = lower == "authorization"
            || lower == "cookie"
            || lower.contains("key")
            || lower.contains("token")
            || lower.contains("secret")
            || lower.contains("auth")
            || value.starts_with("Bearer ")
            || value.starts_with("Basic ");
        if is_sensitive {
            header_value.set_sensitive(true);
        }
        header_map.insert(header_name, header_value);
    }

    let mut config =
        StreamableHttpClientTransportConfig::with_uri(url.clone()).custom_headers(header_map);
    config.allow_stateless = *allow_stateless;
    config.auth_header = auth_header;
    Ok(config)
}

#[cfg(feature = "streamable-http")]
pub fn build_http_transport(
    server_name: &str,
    transport: &McpTransportConfig,
) -> Result<rmcp::transport::StreamableHttpClientTransport<reqwest::Client>> {
    use anyhow::Context;
    use rmcp::transport::StreamableHttpClientTransport;
    use std::time::Duration;

    let config = build_http_transport_config(server_name, transport)?;
    // Never auto-follow redirects: custom auth headers and internal metadata IPs
    // must not be reachable via 30x redirects from an untrusted/compromised MCP server.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .build()
        .with_context(|| format!("failed to build HTTP client for MCP server '{server_name}'"))?;
    Ok(StreamableHttpClientTransport::with_client(client, config))
}

#[cfg(not(feature = "streamable-http"))]
pub fn build_http_transport(server_name: &str, _transport: &McpTransportConfig) -> Result<()> {
    bail!(
        "MCP server '{server_name}' uses streamable-http transport, which is disabled in this build (enable the 'streamable-http' feature)"
    )
}

#[cfg(all(test, feature = "streamable-http"))]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn http_transport_config_rejects_control_chars_and_case_insensitive_collisions() {
        let mut bad_bearer = BTreeMap::new();
        bad_bearer.insert(
            "Authorization".to_string(),
            "Bearer tok\r\nX-Injected: bad".to_string(),
        );
        assert!(
            build_http_transport_config(
                "srv",
                &McpTransportConfig::StreamableHttp {
                    url: "https://example.com/mcp".to_string(),
                    headers: bad_bearer,
                    allow_stateless: true,
                },
            )
            .is_err()
        );

        let mut dup_headers = BTreeMap::new();
        dup_headers.insert("Authorization".to_string(), "Bearer tok1".to_string());
        dup_headers.insert("authorization".to_string(), "Bearer tok2".to_string());
        assert!(
            build_http_transport_config(
                "srv",
                &McpTransportConfig::StreamableHttp {
                    url: "https://example.com/mcp".to_string(),
                    headers: dup_headers,
                    allow_stateless: true,
                },
            )
            .is_err()
        );
    }
}
