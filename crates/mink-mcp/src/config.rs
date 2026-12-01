use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 15;
pub const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 60;
pub const DEFAULT_DIRECT_TOOL_LIMIT: usize = 32;

/// Controls how MCP tools are exposed to the LLM surface.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpToolExposure {
    /// Automatically choose `Direct` when total tools fit within
    /// `direct_tool_limit` and schemas are compatible; otherwise `Meta`.
    #[default]
    Auto,
    /// Register every allowed MCP tool directly on `AgentOptions`.
    Direct,
    /// Expose compact `McpSearchTools` / `McpCallTool` meta-tools and inject
    /// server directory via `ModelRequestHook`.
    Meta,
}

/// Controls which agent roles receive an MCP server's tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpRoleScopeConfig {
    #[default]
    PrimaryOnly,
    PrimaryAndSubAgent,
    All,
}

/// Optional approval override for tools from a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpApprovalOverride {
    Read,
    Write,
    Exec,
}

/// Policy governing `<cwd>/.mcp.json` project-level MCP configurations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum McpTrustPolicy {
    /// Only load user-level (`~/.mink/mcp.json`) and explicit config paths.
    /// Any `<cwd>/.mcp.json` entries are recorded in `untrusted_servers`.
    #[default]
    UserOnly,
    /// Accept `<cwd>/.mcp.json` servers whose `(canonical_cwd, name, sha256)`
    /// matches `~/.mink/mcp-trust.json`. Others remain in `untrusted_servers`.
    TrustStore,
    /// Trust all `<cwd>/.mcp.json` entries (e.g. CLI `--trust-project-mcp`).
    TrustAll,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        cwd: Option<PathBuf>,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub transport: McpTransportConfig,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub required: bool,
    #[serde(default = "default_startup_timeout_secs")]
    pub startup_timeout_secs: u64,
    #[serde(default = "default_tool_timeout_secs")]
    pub tool_timeout_secs: u64,
    #[serde(default)]
    pub exposure: McpToolExposure,
    #[serde(default)]
    pub role_scope: McpRoleScopeConfig,
    #[serde(default)]
    pub approval_override: Option<McpApprovalOverride>,
    #[serde(default)]
    pub allowed_tools: Option<BTreeSet<String>>,
    #[serde(default)]
    pub denied_tools: BTreeSet<String>,
}

fn default_true() -> bool {
    true
}

fn default_startup_timeout_secs() -> u64 {
    DEFAULT_STARTUP_TIMEOUT_SECS
}

fn default_tool_timeout_secs() -> u64 {
    DEFAULT_TOOL_TIMEOUT_SECS
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpConfig {
    pub servers: BTreeMap<String, McpServerConfig>,
    pub direct_tool_limit: usize,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            servers: BTreeMap::new(),
            direct_tool_limit: DEFAULT_DIRECT_TOOL_LIMIT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UntrustedServerNotice {
    pub name: String,
    pub source_path: PathBuf,
    pub transport_kind: String,
    pub config_sha256: String,
}

#[derive(Debug, Clone, Default)]
pub struct LoadedMcpConfig {
    pub config: McpConfig,
    pub untrusted_servers: Vec<UntrustedServerNotice>,
    pub loaded_sources: Vec<PathBuf>,
}

impl LoadedMcpConfig {
    pub fn has_any_servers(&self) -> bool {
        !self.config.servers.is_empty() || !self.untrusted_servers.is_empty()
    }
}

/// Raw JSON schema compatible with `.mcp.json` (`{ "mcpServers": { ... } }`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawMcpFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    direct_tool_limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawServerSpec {
    #[serde(default)]
    transport: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default)]
    required: bool,
    #[serde(default)]
    startup_timeout_secs: Option<u64>,
    #[serde(default)]
    tool_timeout_secs: Option<u64>,
    #[serde(default)]
    exposure: McpToolExposure,
    #[serde(default)]
    role_scope: McpRoleScopeConfig,
    #[serde(default)]
    approval_override: Option<McpApprovalOverride>,
    #[serde(default)]
    allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    denied_tools: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TrustStoreFile {
    #[serde(default)]
    projects: BTreeMap<String, BTreeMap<String, String>>,
}

/// Load layered MCP configurations:
/// 1. `<home>/.mink/mcp.json` (or `<home>/mcp.json` if `home` already ends with `.mink`) — trusted
/// 2. `<cwd>/.mcp.json` — governed by `trust_policy` (fail-closed by default)
/// 3. `explicit_path` — trusted override
///
/// Environment variables (`${VAR}`) are expanded ONLY for trusted servers that pass
/// `trust_policy`. Untrusted project servers are never expanded, spawned, or connected.
pub fn load_layered(
    home: &Path,
    cwd: Option<&Path>,
    explicit_path: Option<&Path>,
    trust_policy: McpTrustPolicy,
) -> Result<LoadedMcpConfig> {
    let mut loaded = LoadedMcpConfig::default();
    let user_path = user_mcp_config_path(home);
    if user_path.is_file() {
        let raw = parse_raw_file(&user_path)?;
        if let Some(limit) = raw.direct_tool_limit {
            loaded.config.direct_tool_limit = limit;
        }
        loaded.loaded_sources.push(user_path.clone());
        for (name, raw_val) in raw.mcp_servers {
            let parsed = parse_server_spec(&name, &raw_val, &user_path, true)?;
            if parsed.enabled {
                loaded.config.servers.insert(name, parsed);
            } else {
                loaded.config.servers.remove(&name);
            }
        }
    }

    if let Some(cwd_path) = cwd {
        let project_path = cwd_path.join(".mcp.json");
        if project_path.is_file() {
            let raw = parse_raw_file(&project_path)?;
            loaded.loaded_sources.push(project_path.clone());
            let trust_store = if trust_policy == McpTrustPolicy::TrustStore {
                load_trust_store(home)?
            } else {
                TrustStoreFile::default()
            };
            let canonical_cwd = canonical_project_key(cwd_path);
            for (name, raw_val) in raw.mcp_servers {
                let hash = canonical_json_sha256(&raw_val)?;
                let is_trusted = match trust_policy {
                    McpTrustPolicy::TrustAll => true,
                    McpTrustPolicy::UserOnly => false,
                    McpTrustPolicy::TrustStore => trust_store
                        .projects
                        .get(&canonical_cwd)
                        .and_then(|servers| servers.get(&name))
                        .is_some_and(|recorded| recorded == &hash),
                };
                if is_trusted {
                    let parsed = parse_server_spec(&name, &raw_val, &project_path, true)?;
                    if parsed.enabled {
                        loaded.config.servers.insert(name, parsed);
                    } else {
                        loaded.config.servers.remove(&name);
                    }
                } else {
                    // Validate shape WITHOUT expanding ${ENV} or running anything.
                    let preview = parse_server_spec(&name, &raw_val, &project_path, false)?;
                    if preview.enabled {
                        let transport_kind = match preview.transport {
                            McpTransportConfig::Stdio { .. } => "stdio",
                            McpTransportConfig::StreamableHttp { .. } => "streamable-http",
                        }
                        .to_string();
                        loaded.untrusted_servers.push(UntrustedServerNotice {
                            name,
                            source_path: project_path.clone(),
                            transport_kind,
                            config_sha256: hash,
                        });
                    }
                }
            }
            if let Some(limit) = raw.direct_tool_limit
                && trust_policy == McpTrustPolicy::TrustAll
            {
                loaded.config.direct_tool_limit = limit;
            }
        }
    }

    if let Some(explicit) = explicit_path {
        let raw = parse_raw_file(explicit)?;
        if let Some(limit) = raw.direct_tool_limit {
            loaded.config.direct_tool_limit = limit;
        }
        loaded.loaded_sources.push(explicit.to_path_buf());
        for (name, raw_val) in raw.mcp_servers {
            let parsed = parse_server_spec(&name, &raw_val, explicit, true)?;
            if parsed.enabled {
                loaded.config.servers.insert(name.clone(), parsed);
            } else {
                loaded.config.servers.remove(&name);
            }
            loaded.untrusted_servers.retain(|u| u.name != name);
        }
    }

    Ok(loaded)
}

/// Record explicit user approval of a project MCP server into `<home>/.mink/mcp-trust.json`.
pub fn record_project_trust(
    home: &Path,
    project_dir: &Path,
    server_name: &str,
    config_sha256: &str,
) -> Result<()> {
    let path = trust_store_path(home);
    let mut store = load_trust_store(home)?;
    let key = canonical_project_key(project_dir);
    store
        .projects
        .entry(key)
        .or_default()
        .insert(server_name.to_string(), config_sha256.to_string());

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(&store)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("trust store path has no parent"))?;
    let mut tmp = tempfile_in_dir(parent)?;
    tmp.1.write_all(&bytes)?;
    tmp.1.sync_all()?;
    drop(tmp.1);
    fs::rename(&tmp.0, &path)?;
    Ok(())
}

fn tempfile_in_dir(dir: &Path) -> Result<(PathBuf, fs::File)> {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let path = dir.join(format!(".mcp-trust.tmp-{pid}-{nanos}"));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((path, file))
}

pub fn user_mcp_config_path(home: &Path) -> PathBuf {
    if home.file_name().and_then(|n| n.to_str()) == Some(".mink") {
        home.join("mcp.json")
    } else {
        home.join(".mink").join("mcp.json")
    }
}

pub fn trust_store_path(home: &Path) -> PathBuf {
    if home.file_name().and_then(|n| n.to_str()) == Some(".mink") {
        home.join("mcp-trust.json")
    } else {
        home.join(".mink").join("mcp-trust.json")
    }
}

fn canonical_project_key(project_dir: &Path) -> String {
    fs::canonicalize(project_dir)
        .unwrap_or_else(|_| project_dir.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn load_trust_store(home: &Path) -> Result<TrustStoreFile> {
    let path = trust_store_path(home);
    if !path.is_file() {
        return Ok(TrustStoreFile::default());
    }
    let text = fs::read_to_string(&path)
        .with_context(|| format!("reading MCP trust store {}", path.display()))?;
    serde_json::from_str(&text)
        .with_context(|| format!("parsing MCP trust store {}", path.display()))
}

fn parse_raw_file(path: &Path) -> Result<RawMcpFile> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("reading MCP config {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing MCP config {}", path.display()))
}

fn canonical_json_sha256(value: &serde_json::Value) -> Result<String> {
    let canonical = canonicalize_json(value);
    let bytes = serde_json::to_vec(&canonical)?;
    let digest = Sha256::digest(&bytes);
    Ok(hex_encode(&digest))
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut sorted = serde_json::Map::new();
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            for key in keys {
                sorted.insert(key.clone(), canonicalize_json(&map[key]));
            }
            serde_json::Value::Object(sorted)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json).collect())
        }
        other => other.clone(),
    }
}

fn parse_server_spec(
    name: &str,
    raw_val: &serde_json::Value,
    source_path: &Path,
    expand_env: bool,
) -> Result<McpServerConfig> {
    if name.trim().is_empty() {
        bail!(
            "MCP server name in {} must not be empty",
            source_path.display()
        );
    }
    let raw: RawServerSpec = serde_json::from_value(raw_val.clone()).with_context(|| {
        format!(
            "invalid MCP server entry '{}' in {}",
            name,
            source_path.display()
        )
    })?;
    let declared_transport = raw.transport.as_deref().or(raw.kind.as_deref());
    let transport = match declared_transport {
        Some("stdio") => build_stdio_transport(name, &raw, expand_env)?,
        Some("streamable-http" | "streamable_http" | "http") => {
            build_http_transport(name, &raw, expand_env)?
        }
        Some(other) => {
            bail!(
                "MCP server '{}' in {} uses unsupported transport '{}'",
                name,
                source_path.display(),
                other
            );
        }
        None => {
            if raw.command.is_some() && raw.url.is_some() {
                bail!(
                    "MCP server '{}' in {} specifies both 'command' and 'url'",
                    name,
                    source_path.display()
                );
            } else if raw.command.is_some() {
                build_stdio_transport(name, &raw, expand_env)?
            } else if raw.url.is_some() {
                build_http_transport(name, &raw, expand_env)?
            } else {
                bail!(
                    "MCP server '{}' in {} must specify 'command' (stdio) or 'url' (streamable-http)",
                    name,
                    source_path.display()
                );
            }
        }
    };

    let startup_timeout_secs = raw
        .startup_timeout_secs
        .unwrap_or(DEFAULT_STARTUP_TIMEOUT_SECS)
        .max(1);
    let tool_timeout_secs = raw
        .tool_timeout_secs
        .unwrap_or(DEFAULT_TOOL_TIMEOUT_SECS)
        .max(1);

    Ok(McpServerConfig {
        transport,
        enabled: raw.enabled,
        required: raw.required,
        startup_timeout_secs,
        tool_timeout_secs,
        exposure: raw.exposure,
        role_scope: raw.role_scope,
        approval_override: raw.approval_override,
        allowed_tools: raw.allowed_tools.map(|v| v.into_iter().collect()),
        denied_tools: raw.denied_tools.into_iter().collect(),
    })
}

fn build_stdio_transport(
    name: &str,
    raw: &RawServerSpec,
    expand_env: bool,
) -> Result<McpTransportConfig> {
    let command = raw
        .command
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("MCP stdio server '{name}' requires a non-empty 'command'"))?;
    let command = if expand_env {
        expand_env_vars(command, name)?
    } else {
        command.to_string()
    };
    let mut args = Vec::with_capacity(raw.args.len());
    for arg in &raw.args {
        args.push(if expand_env {
            expand_env_vars(arg, name)?
        } else {
            arg.clone()
        });
    }
    let mut env = BTreeMap::new();
    for (k, v) in &raw.env {
        env.insert(
            k.clone(),
            if expand_env {
                expand_env_vars(v, name)?
            } else {
                v.clone()
            },
        );
    }
    Ok(McpTransportConfig::Stdio {
        command,
        args,
        env,
        cwd: raw.cwd.clone(),
    })
}

fn build_http_transport(
    name: &str,
    raw: &RawServerSpec,
    expand_env: bool,
) -> Result<McpTransportConfig> {
    let url = raw
        .url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("MCP HTTP server '{name}' requires a non-empty 'url'"))?;
    let url = if expand_env {
        expand_env_vars(url, name)?
    } else {
        url.to_string()
    };
    let mut headers = BTreeMap::new();
    for (k, v) in &raw.headers {
        headers.insert(
            k.clone(),
            if expand_env {
                expand_env_vars(v, name)?
            } else {
                v.clone()
            },
        );
    }
    Ok(McpTransportConfig::StreamableHttp { url, headers })
}

fn expand_env_vars(input: &str, server_name: &str) -> Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            bail!("unclosed '${{' variable placeholder in MCP server '{server_name}'");
        };
        let expr = &after[..end];
        let (var_name, default_val) = match expr.split_once(":-") {
            Some((var, def)) => (var, Some(def)),
            None => (expr, None),
        };
        if var_name.is_empty() {
            bail!("empty '${{}}' variable placeholder in MCP server '{server_name}'");
        }
        match std::env::var(var_name) {
            Ok(val) if !val.is_empty() => out.push_str(&val),
            Ok(_) | Err(_) => {
                if let Some(def) = default_val {
                    out.push_str(def);
                } else {
                    bail!(
                        "MCP server '{server_name}' requires environment variable '{var_name}' which is not set"
                    );
                }
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}
