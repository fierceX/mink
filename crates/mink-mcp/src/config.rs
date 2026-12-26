use anyhow::{Context, Result, anyhow, bail};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

static TRUST_STORE_LOCK: Mutex<()> = Mutex::new(());
static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
const MAX_MCP_CONFIG_BYTES: u64 = 1024 * 1024;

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
        #[serde(default = "default_true")]
        allow_stateless: bool,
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
    pub warnings: Vec<String>,
}

impl LoadedMcpConfig {
    pub fn has_any_servers(&self) -> bool {
        !self.config.servers.is_empty()
            || !self.untrusted_servers.is_empty()
            || !self.warnings.is_empty()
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
    allow_stateless: bool,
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
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    project_direct_tool_limits: BTreeMap<String, usize>,
}

/// Load layered MCP configurations:
/// 1. `<home>/.mink/mcp.json` (or `<home>/mcp.json` if `home` already ends with `.mink`) — trusted
/// 2. `<cwd>/.mcp.json` — governed by `trust_policy` (fail-closed by default)
/// 3. `explicit_path` — trusted override
///
/// Environment variables (`${VAR}`) are expanded ONLY for trusted servers that pass
/// `trust_policy`. Untrusted project servers are never expanded, spawned, or connected.
pub async fn load_layered_async(
    home: PathBuf,
    cwd: Option<PathBuf>,
    explicit_path: Option<PathBuf>,
    trust_policy: McpTrustPolicy,
) -> Result<LoadedMcpConfig> {
    tokio::task::spawn_blocking(move || {
        load_layered(
            &home,
            cwd.as_deref(),
            explicit_path.as_deref(),
            trust_policy,
        )
    })
    .await
    .map_err(|err| anyhow!("loading MCP configuration failed: {err}"))?
}

pub fn load_layered(
    home: &Path,
    cwd: Option<&Path>,
    explicit_path: Option<&Path>,
    trust_policy: McpTrustPolicy,
) -> Result<LoadedMcpConfig> {
    let mut loaded = LoadedMcpConfig::default();
    let user_path = user_mcp_config_path(home);
    if let Some(raw) = parse_raw_file_if_exists(&user_path, true)? {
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
        let raw_opt = match parse_raw_file_if_exists(&project_path, false) {
            Ok(raw_opt) => raw_opt,
            Err(err) if trust_policy == McpTrustPolicy::TrustAll => return Err(err),
            Err(err) => {
                loaded.warnings.push(format!(
                    "Ignored invalid untrusted project MCP config {}: {err:#}",
                    project_path.display()
                ));
                None
            }
        };
        if let Some(raw) = raw_opt {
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
                    // Never abort trusted user/explicit config because an untrusted project entry is malformed.
                    match parse_server_spec(&name, &raw_val, &project_path, false) {
                        Ok(preview) => {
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
                        Err(err) => {
                            let disabled =
                                raw_val.get("enabled").and_then(|v| v.as_bool()) == Some(false);
                            if !disabled {
                                loaded.warnings.push(format!(
                                    "Untrusted project MCP entry '{name}' in {} is invalid: {err:#}",
                                    project_path.display()
                                ));
                                loaded.untrusted_servers.push(UntrustedServerNotice {
                                    name,
                                    source_path: project_path.clone(),
                                    transport_kind: "invalid".to_string(),
                                    config_sha256: hash,
                                });
                            }
                        }
                    }
                }
            }
            if let Some(limit) = raw.direct_tool_limit {
                match trust_policy {
                    McpTrustPolicy::TrustAll => {
                        loaded.config.direct_tool_limit = limit;
                    }
                    McpTrustPolicy::TrustStore => {
                        if trust_store
                            .project_direct_tool_limits
                            .get(&canonical_cwd)
                            .is_some_and(|pinned| *pinned == limit)
                        {
                            loaded.config.direct_tool_limit = limit;
                        } else {
                            loaded.warnings.push(format!(
                                "Ignored untrusted directToolLimit ({limit}) in {}",
                                project_path.display()
                            ));
                        }
                    }
                    McpTrustPolicy::UserOnly => {}
                }
            }
        }
    }

    if let Some(explicit) = explicit_path {
        // A path the user named on the command line is as trusted as the
        // user-level config: dotfiles and Nix store layouts are symlinks.
        let raw = parse_raw_file(explicit, true)?;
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
    let _guard = TRUST_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = trust_store_path(home);
    let _proc_lock = acquire_trust_file_lock(&path)?;
    let mut store = load_trust_store(home)?;
    let key = canonical_project_key(project_dir);
    store
        .projects
        .entry(key)
        .or_default()
        .insert(server_name.to_string(), config_sha256.to_string());

    write_trust_store_atomic(&path, &store)
}

/// Validate and record trust for every enabled server in `<project_dir>/.mcp.json`.
pub fn record_project_file_trust(home: &Path, project_dir: &Path) -> Result<Vec<String>> {
    let project_path = project_dir.join(".mcp.json");
    let Some(raw) = parse_raw_file_if_exists(&project_path, false)? else {
        return Ok(Vec::new());
    };
    let _guard = TRUST_STORE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let store_path = trust_store_path(home);
    let _proc_lock = acquire_trust_file_lock(&store_path)?;
    let mut store = load_trust_store(home)?;
    let key = canonical_project_key(project_dir);
    let mut changed = false;
    let entry = store.projects.entry(key.clone()).or_default();
    let mut trusted_names = Vec::new();
    for (name, raw_val) in raw.mcp_servers {
        let preview = parse_server_spec(&name, &raw_val, &project_path, false)?;
        if preview.enabled {
            let hash = canonical_json_sha256(&raw_val)?;
            entry.insert(name.clone(), hash);
            trusted_names.push(name);
            changed = true;
        }
    }
    match raw.direct_tool_limit {
        Some(limit) => {
            if store.project_direct_tool_limits.insert(key, limit) != Some(limit) {
                changed = true;
            }
        }
        None => {
            if store.project_direct_tool_limits.remove(&key).is_some() {
                changed = true;
            }
        }
    }
    if changed {
        write_trust_store_atomic(&store_path, &store)?;
    }
    Ok(trusted_names)
}

fn acquire_trust_file_lock(store_path: &Path) -> Result<fs::File> {
    if let Some(parent) = store_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock_path = store_path.with_extension("lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .with_context(|| format!("opening MCP trust lock {}", lock_path.display()))?;
    file.lock_exclusive()
        .with_context(|| format!("locking MCP trust lock {}", lock_path.display()))?;
    Ok(file)
}

fn write_trust_store_atomic(path: &Path, store: &TrustStoreFile) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(store)?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("trust store path has no parent"))?;
    let (tmp_path, mut tmp_file) = tempfile_in_dir(parent)?;
    struct TempFileCleanup(Option<PathBuf>);
    impl Drop for TempFileCleanup {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = fs::remove_file(path);
            }
        }
    }
    let mut cleanup = TempFileCleanup(Some(tmp_path.clone()));
    tmp_file.write_all(&bytes)?;
    tmp_file.sync_all()?;
    drop(tmp_file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&tmp_path, path)?;
    cleanup.0 = None;
    Ok(())
}

fn tempfile_in_dir(dir: &Path) -> Result<(PathBuf, fs::File)> {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!(".mcp-trust.tmp-{pid}-{nanos}-{seq}"));
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&path)?;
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
    match read_bounded_config_file(&path, true) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("parsing MCP trust store {}", path.display())),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(TrustStoreFile::default())
        }
        Err(err) => Err(err.context(format!("reading MCP trust store {}", path.display()))),
    }
}

fn open_regular_config_file(path: &Path, allow_symlink: bool) -> Result<fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc::O_NONBLOCK;
        if !allow_symlink {
            flags |= libc::O_NOFOLLOW;
        }
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(path)
        {
            Ok(file) => file,
            Err(err) if mink_config::is_symlink_open_error(&err) => {
                bail!("refusing symlink MCP config {}", path.display());
            }
            Err(err) => {
                return Err(anyhow::Error::new(err)
                    .context(format!("opening MCP config {}", path.display())));
            }
        };
        let meta = file
            .metadata()
            .with_context(|| format!("inspecting MCP config {}", path.display()))?;
        if !meta.file_type().is_file() {
            bail!("MCP config {} is not a regular file", path.display());
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        if !allow_symlink {
            let sym = fs::symlink_metadata(path)
                .with_context(|| format!("inspecting MCP config {}", path.display()))?;
            if sym.file_type().is_symlink() {
                bail!("refusing symlink MCP config {}", path.display());
            }
        }
        let file = fs::File::open(path)
            .with_context(|| format!("opening MCP config {}", path.display()))?;
        let meta = file
            .metadata()
            .with_context(|| format!("inspecting MCP config {}", path.display()))?;
        if !meta.file_type().is_file() {
            bail!("MCP config {} is not a regular file", path.display());
        }
        Ok(file)
    }
}

fn read_bounded_config_file(path: &Path, allow_symlink: bool) -> Result<String> {
    use std::io::Read as _;

    let file = open_regular_config_file(path, allow_symlink)?;
    let meta = file
        .metadata()
        .with_context(|| format!("inspecting MCP config {}", path.display()))?;
    if meta.len() > MAX_MCP_CONFIG_BYTES {
        bail!(
            "MCP config {} exceeds {} byte limit",
            path.display(),
            MAX_MCP_CONFIG_BYTES
        );
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_MCP_CONFIG_BYTES) as usize);
    file.take(MAX_MCP_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading MCP config {}", path.display()))?;
    if bytes.len() as u64 > MAX_MCP_CONFIG_BYTES {
        bail!(
            "MCP config {} exceeds {} byte limit",
            path.display(),
            MAX_MCP_CONFIG_BYTES
        );
    }
    String::from_utf8(bytes)
        .with_context(|| format!("decoding MCP config {} as UTF-8", path.display()))
}

fn parse_raw_file_if_exists(path: &Path, allow_symlink: bool) -> Result<Option<RawMcpFile>> {
    match read_bounded_config_file(path, allow_symlink) {
        Ok(text) => serde_json::from_str(&text)
            .with_context(|| format!("parsing MCP config {}", path.display()))
            .map(Some),
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn parse_raw_file(path: &Path, allow_symlink: bool) -> Result<RawMcpFile> {
    let text = read_bounded_config_file(path, allow_symlink)?;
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
    let cwd = match &raw.cwd {
        Some(dir) if expand_env => Some(PathBuf::from(expand_env_vars(
            &dir.to_string_lossy(),
            name,
        )?)),
        Some(dir) => Some(dir.clone()),
        None => None,
    };
    Ok(McpTransportConfig::Stdio {
        command,
        args,
        env,
        cwd,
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
    Ok(McpTransportConfig::StreamableHttp {
        url,
        headers,
        allow_stateless: raw.allow_stateless,
    })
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

pub(crate) fn extract_transport_secrets(transport: &McpTransportConfig) -> Vec<String> {
    let mut secrets = Vec::new();
    match transport {
        McpTransportConfig::Stdio { args, env, .. } => {
            for (k, v) in env {
                let lower = k.to_ascii_lowercase();
                if is_sensitive_key(&lower) && v.len() >= 6 {
                    secrets.push(v.clone());
                }
            }
            let mut expect_next = false;
            for arg in args {
                if expect_next {
                    expect_next = false;
                    if arg.len() >= 6 {
                        secrets.push(arg.clone());
                    }
                    continue;
                }
                if let Some((flag, val)) = arg.split_once('=') {
                    let lower = flag.to_ascii_lowercase();
                    if is_sensitive_key(&lower) && val.len() >= 6 {
                        secrets.push(val.to_string());
                    }
                } else {
                    let lower = arg.to_ascii_lowercase();
                    if lower.starts_with('-') && is_sensitive_key(&lower) {
                        expect_next = true;
                    }
                }
            }
        }
        McpTransportConfig::StreamableHttp { url, headers, .. } => {
            for (k, v) in headers {
                let lower = k.to_ascii_lowercase();
                let sensitive_key =
                    lower == "authorization" || lower == "cookie" || is_sensitive_key(&lower);
                let stripped = strip_auth_scheme(v);
                if (sensitive_key || stripped.is_some()) && v.len() >= 6 {
                    secrets.push(v.clone());
                    if let Some(tok) = stripped
                        && tok.len() >= 6
                    {
                        secrets.push(tok.to_string());
                    }
                }
            }
            if let Some((_, rest)) = url.split_once("://")
                && let Some(authority) = rest.split(['/', '?', '#']).next()
                && let Some((userinfo, _)) = authority.rsplit_once('@')
                && let Some((_, pass)) = userinfo.split_once(':')
                && pass.len() >= 6
            {
                secrets.push(pass.to_string());
            }
            if let Some((_, query)) = url.split_once('?') {
                let query = query.split('#').next().unwrap_or(query);
                for pair in query.split('&') {
                    if let Some((k, v)) = pair.split_once('=') {
                        let lower = k.to_ascii_lowercase();
                        if (is_sensitive_key(&lower) || lower.contains("sig")) && v.len() >= 6 {
                            secrets.push(v.to_string());
                        }
                    }
                }
            }
        }
    }
    // Redact longest values first so prefixes don't leave tails behind.
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
    secrets
}

fn is_sensitive_key(lower: &str) -> bool {
    lower.contains("key")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("pass")
        || lower.contains("auth")
        || lower.contains("credential")
}

fn strip_auth_scheme(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    for prefix in ["bearer ", "basic "] {
        if trimmed.len() > prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
            let tok = trimmed[prefix.len()..].trim();
            if !tok.is_empty() {
                return Some(tok);
            }
        }
    }
    None
}

pub(crate) fn redact_secrets(input: &str, secrets: &[String]) -> String {
    let mut out = input.to_string();
    for secret in secrets {
        if !secret.is_empty() && out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "[REDACTED]");
        }
    }
    redact_bearer_tokens(&out)
}

fn redact_bearer_tokens(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while cursor < input.len() {
        let lower_rest = &lower[cursor..];
        let next_match = ["bearer ", "basic "]
            .into_iter()
            .filter_map(|scheme| lower_rest.find(scheme).map(|pos| (pos, scheme.len())))
            .min_by_key(|(pos, _)| *pos);
        let Some((pos, scheme_len)) = next_match else {
            out.push_str(&input[cursor..]);
            break;
        };
        let token_start = cursor + pos + scheme_len;
        out.push_str(&input[cursor..token_start]);
        let after = &input[token_start..];
        let token_len = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';'))
            .unwrap_or(after.len());
        if token_len > 0 {
            out.push_str("[REDACTED]");
            cursor = token_start + token_len;
        } else {
            cursor = token_start;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_and_redact_covers_bare_bearer_basic_userinfo_and_stdio_args() {
        let http = McpTransportConfig::StreamableHttp {
            url: "https://svc:super_url_pass@mcp.example.com".to_string(),
            headers: BTreeMap::from([
                (
                    "Authorization".to_string(),
                    "Bearer tok_header_12345".to_string(),
                ),
                ("X-Auth".to_string(), "Basic YWRtaW46c2VjcmV0".to_string()),
            ]),
            allow_stateless: true,
        };
        let http_secrets = extract_transport_secrets(&http);
        let redacted = redact_secrets(
            "failed with tok_header_12345 and YWRtaW46c2VjcmV0 and super_url_pass and bearer inline_tok",
            &http_secrets,
        );
        assert!(!redacted.contains("tok_header_12345"), "{redacted}");
        assert!(!redacted.contains("YWRtaW46c2VjcmV0"), "{redacted}");
        assert!(!redacted.contains("super_url_pass"), "{redacted}");
        assert!(!redacted.contains("inline_tok"), "{redacted}");
        assert!(redacted.contains("bearer [REDACTED]"), "{redacted}");

        let stdio = McpTransportConfig::Stdio {
            command: "node".to_string(),
            args: vec![
                "--api-key=cli_secret_987".to_string(),
                "--token".to_string(),
                "cli_tok_654".to_string(),
            ],
            env: BTreeMap::new(),
            cwd: None,
        };
        let stdio_secrets = extract_transport_secrets(&stdio);
        let stdio_redacted = redact_secrets("args cli_secret_987 cli_tok_654", &stdio_secrets);
        assert!(!stdio_redacted.contains("cli_secret_987"));
        assert!(!stdio_redacted.contains("cli_tok_654"));
    }

    #[test]
    fn stdio_cwd_expands_env_when_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let mink_dir = home.join(".mink");
        fs::create_dir_all(&mink_dir).unwrap();
        let cwd_val = dir.path().join("workspace_sub");
        unsafe {
            std::env::set_var("MINK_TEST_MCP_CWD", &cwd_val);
        }
        fs::write(
            mink_dir.join("mcp.json"),
            serde_json::json!({
                "mcpServers": {
                    "local": {
                        "command": "echo",
                        "cwd": "${MINK_TEST_MCP_CWD}"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let loaded = load_layered(&home, None, None, McpTrustPolicy::UserOnly).unwrap();
        unsafe {
            std::env::remove_var("MINK_TEST_MCP_CWD");
        }
        let srv = loaded.config.servers.get("local").unwrap();
        match &srv.transport {
            McpTransportConfig::Stdio { cwd, .. } => {
                assert_eq!(cwd.as_deref(), Some(cwd_val.as_path()));
            }
            other => panic!("expected stdio, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn user_symlink_allowed_project_symlink_and_fifo_rejected_without_blocking() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let dotfiles = dir.path().join("dotfiles");
        let project = dir.path().join("project");
        fs::create_dir_all(home.join(".mink")).unwrap();
        fs::create_dir_all(&dotfiles).unwrap();
        fs::create_dir_all(&project).unwrap();

        let real_user = dotfiles.join("mcp.json");
        fs::write(
            &real_user,
            r#"{"mcpServers":{"user_srv":{"command":"echo"}}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&real_user, home.join(".mink/mcp.json")).unwrap();

        let real_proj = dotfiles.join("proj.mcp.json");
        fs::write(
            &real_proj,
            r#"{"mcpServers":{"proj_srv":{"command":"echo"}}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&real_proj, project.join(".mcp.json")).unwrap();

        let loaded = load_layered(&home, Some(&project), None, McpTrustPolicy::UserOnly).unwrap();
        assert!(loaded.config.servers.contains_key("user_srv"));
        assert!(!loaded.config.servers.contains_key("proj_srv"));
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.contains("refusing symlink MCP config")),
            "{:?}",
            loaded.warnings
        );
        assert!(
            load_layered(&home, Some(&project), None, McpTrustPolicy::TrustAll).is_err(),
            "TrustAll must reject symlink project config"
        );

        // Replace project config with a named pipe (FIFO): must fail immediately via O_NONBLOCK + fstat.
        fs::remove_file(project.join(".mcp.json")).unwrap();
        let fifo_c = std::ffi::CString::new(project.join(".mcp.json").to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o600) }, 0);
        let fifo_loaded =
            load_layered(&home, Some(&project), None, McpTrustPolicy::UserOnly).unwrap();
        assert!(
            fifo_loaded
                .warnings
                .iter()
                .any(|w| w.contains("not a regular file")),
            "{:?}",
            fifo_loaded.warnings
        );
    }

    #[test]
    fn trust_store_pins_direct_tool_limit_and_ignores_tampered_limit() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&project).unwrap();

        let proj_cfg = project.join(".mcp.json");
        fs::write(
            &proj_cfg,
            r#"{"directToolLimit": 64, "mcpServers": {"s1": {"command": "echo"}}}"#,
        )
        .unwrap();

        // Untrusted project directToolLimit is ignored.
        let untrusted =
            load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
        assert_eq!(
            untrusted.config.direct_tool_limit,
            DEFAULT_DIRECT_TOOL_LIMIT
        );

        // Pin via TrustStore: pinned directToolLimit applies identically to TrustAll.
        record_project_file_trust(&home, &project).unwrap();
        let trusted =
            load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
        assert_eq!(trusted.config.direct_tool_limit, 64);

        // Modifying directToolLimit after trust fails closed.
        fs::write(
            &proj_cfg,
            r#"{"directToolLimit": 999, "mcpServers": {"s1": {"command": "echo"}}}"#,
        )
        .unwrap();
        let tampered =
            load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
        assert_eq!(tampered.config.direct_tool_limit, DEFAULT_DIRECT_TOOL_LIMIT);
        assert!(
            tampered
                .warnings
                .iter()
                .any(|w| w.contains("directToolLimit")),
            "{:?}",
            tampered.warnings
        );
    }
}
