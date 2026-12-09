use crate::bridge::map_role_scope;
use crate::client::{McpClientHandler, McpListDirtyFlags, McpRunningService};
use crate::config::{
    LoadedMcpConfig, McpConfig, McpRoleScopeConfig, McpServerConfig, McpToolExposure,
    McpTransportConfig, UntrustedServerNotice, extract_transport_secrets, redact_secrets,
};
use crate::naming::McpToolNameMap;
use crate::schema::{NormalizedSchema, normalize_input_schema};
use crate::transport::{StderrTail, build_http_transport, new_stderr_tail, spawn_stdio_transport};
use anyhow::{Context, Result, anyhow, bail};
use mink::runtime::CancellationToken;
use mink::runtime::tools::ToolRoleScope;
use rmcp::ServiceError;
use rmcp::model::{
    CallToolRequestParams, CallToolResult, ErrorCode, GetPromptRequestParams, GetPromptResult,
    JsonObject, Prompt, ReadResourceRequestParams, ReadResourceResult, Resource, ResourceTemplate,
    Tool,
};
use rmcp::service::{Peer, RoleClient};
use rmcp::transport::IntoTransport;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, Notify};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedExposure {
    Direct,
    Meta,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum McpServerState {
    Connected,
    Failed { error: String },
    Disconnected,
}

#[derive(Debug, Clone, Serialize)]
pub struct McpServerStatus {
    pub name: String,
    pub transport: String,
    pub state: McpServerState,
    pub exposure: ResolvedExposure,
    pub tool_count: usize,
    pub resource_count: usize,
    pub resource_template_count: usize,
    pub prompt_count: usize,
    pub instructions_present: bool,
    pub stderr_tail: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct CachedMcpTool {
    pub server: String,
    pub tool: Tool,
    pub normalized_schema: NormalizedSchema,
}

pub(crate) struct PluginSnapshot {
    pub(crate) direct_tools: Vec<(String, CachedMcpTool, McpServerConfig)>,
    pub(crate) registered_tools: Vec<String>,
    pub(crate) has_meta: bool,
    pub(crate) has_resources: bool,
    pub(crate) has_prompts: bool,
    pub(crate) meta_role_scope: ToolRoleScope,
    pub(crate) resources_role_scope: ToolRoleScope,
    pub(crate) prompts_role_scope: ToolRoleScope,
    pub(crate) should_install_model_hook: bool,
}

struct DirtyResetGuard<'a>(&'a AtomicBool, bool);

impl Drop for DirtyResetGuard<'_> {
    fn drop(&mut self) {
        if self.1 {
            self.0.store(true, Ordering::Release);
        }
    }
}

fn max_role_scope(a: McpRoleScopeConfig, b: McpRoleScopeConfig) -> McpRoleScopeConfig {
    match (a, b) {
        (McpRoleScopeConfig::All, _) | (_, McpRoleScopeConfig::All) => McpRoleScopeConfig::All,
        (McpRoleScopeConfig::PrimaryAndSubAgent, _)
        | (_, McpRoleScopeConfig::PrimaryAndSubAgent) => McpRoleScopeConfig::PrimaryAndSubAgent,
        (McpRoleScopeConfig::PrimaryOnly, McpRoleScopeConfig::PrimaryOnly) => {
            McpRoleScopeConfig::PrimaryOnly
        }
    }
}

#[derive(Debug, Clone)]
pub struct CachedMcpResource {
    pub server: String,
    pub resource: Resource,
}

#[derive(Debug, Clone)]
pub struct CachedMcpResourceTemplate {
    pub server: String,
    pub template: ResourceTemplate,
}

#[derive(Debug, Clone)]
pub struct CachedMcpPrompt {
    pub server: String,
    pub prompt: Prompt,
    pub zero_arg_content: Option<String>,
}

#[derive(Debug)]
pub enum McpCallError {
    InvalidParams(String),
    Cancelled(String),
    Timeout(String),
    Other(anyhow::Error),
}

impl McpCallError {
    pub fn into_tool_error(self) -> mink::runtime::tools::ToolError {
        match self {
            Self::InvalidParams(msg) => mink::runtime::tools::ToolError::argument(msg),
            Self::Cancelled(msg) | Self::Timeout(msg) => mink::runtime::tools::ToolError::new(msg),
            Self::Other(err) => mink::runtime::tools::ToolError::new(format!("{err:#}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaServerAvailability {
    Connected,
    Unavailable(String),
    NotMeta,
}

struct ServerRuntimeState {
    peer: Option<Peer<RoleClient>>,
    state: McpServerState,
    exposure: ResolvedExposure,
    tools: Vec<CachedMcpTool>,
    resources: Vec<CachedMcpResource>,
    resource_templates: Vec<CachedMcpResourceTemplate>,
    prompts: Vec<CachedMcpPrompt>,
    instructions: Option<String>,
    supports_resources: bool,
    supports_prompts: bool,
}

struct ServerEntry {
    name: String,
    config: McpServerConfig,
    transport_label: String,
    service: AsyncMutex<Option<McpRunningService>>,
    dirty: McpListDirtyFlags,
    inner: RwLock<ServerRuntimeState>,
    stderr_tail: StderrTail,
    secrets: Arc<Vec<String>>,
    refresh_lock: AsyncMutex<()>,
}

impl ServerEntry {
    fn new_failed(
        name: String,
        config: McpServerConfig,
        transport_label: String,
        error: String,
        stderr_tail: StderrTail,
        secrets: Arc<Vec<String>>,
    ) -> Self {
        let default_exposure = match config.exposure {
            McpToolExposure::Meta => ResolvedExposure::Meta,
            McpToolExposure::Auto | McpToolExposure::Direct => ResolvedExposure::Direct,
        };
        Self {
            name,
            config,
            transport_label,
            service: AsyncMutex::new(None),
            dirty: McpListDirtyFlags::default(),
            inner: RwLock::new(ServerRuntimeState {
                peer: None,
                state: McpServerState::Failed { error },
                exposure: default_exposure,
                tools: Vec::new(),
                resources: Vec::new(),
                resource_templates: Vec::new(),
                prompts: Vec::new(),
                instructions: None,
                supports_resources: false,
                supports_prompts: false,
            }),
            stderr_tail,
            secrets,
            refresh_lock: AsyncMutex::new(()),
        }
    }

    /// Retire a server connection when the underlying transport closes or fails
    /// to send; avoids blind automatic reconnect that could replay side effects
    /// and closes the underlying running service to reap child processes.
    async fn retire_if_transport_error(&self, err: &ServiceError) {
        if matches!(
            err,
            ServiceError::TransportClosed | ServiceError::TransportSend(_)
        ) {
            {
                let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
                inner.peer = None;
                let msg = redact_secrets(&format!("transport disconnected: {err}"), &self.secrets);
                inner.state = McpServerState::Failed { error: msg };
            }
            let mut service_opt = self.service.lock().await.take();
            if let Some(ref mut service) = service_opt {
                let _ = service.close_with_timeout(Duration::from_secs(2)).await;
            }
        }
    }

    fn is_tool_allowed(&self, tool_name: &str) -> bool {
        if self.config.denied_tools.contains(tool_name) {
            return false;
        }
        match &self.config.allowed_tools {
            Some(allowed) => allowed.contains(tool_name),
            None => true,
        }
    }

    async fn refresh_tools_if_dirty(
        &self,
        hub_cancel: &CancellationToken,
        caller_cancel: &CancellationToken,
    ) -> Result<bool> {
        if !self.dirty.tools.load(Ordering::Acquire) {
            return Ok(false);
        }
        let _guard = self.refresh_lock.lock().await;
        if !self.dirty.tools.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        let mut dirty_guard = DirtyResetGuard(&self.dirty.tools, true);
        let peer = self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .peer
            .clone();
        let Some(peer) = peer else {
            dirty_guard.1 = false;
            return Ok(false);
        };
        let timeout = Duration::from_secs(self.config.tool_timeout_secs.max(1));
        let outcome = tokio::select! {
            biased;
            _ = hub_cancel.cancelled() => {
                bail!("refreshing tools for '{}' cancelled by hub shutdown", self.name);
            }
            _ = caller_cancel.cancelled() => {
                bail!("refreshing tools for '{}' cancelled", self.name);
            }
            _ = tokio::time::sleep(timeout) => {
                bail!("refreshing tools for '{}' timed out after {}s", self.name, timeout.as_secs());
            }
            res = peer.list_all_tools() => res,
        };
        match outcome {
            Ok(tools) => {
                let cached = filter_and_cache_tools(&self.name, &self.config, tools);
                self.inner.write().unwrap_or_else(|e| e.into_inner()).tools = cached;
                dirty_guard.1 = false;
                Ok(true)
            }
            Err(err) => {
                self.retire_if_transport_error(&err).await;
                Err(anyhow!(
                    "refreshing tools for '{}' failed: {}",
                    self.name,
                    redact_secrets(&err.to_string(), &self.secrets)
                ))
            }
        }
    }

    async fn refresh_resources_if_dirty(
        &self,
        hub_cancel: &CancellationToken,
        caller_cancel: &CancellationToken,
    ) -> Result<bool> {
        if !self.dirty.resources.load(Ordering::Acquire) {
            return Ok(false);
        }
        let _guard = self.refresh_lock.lock().await;
        if !self.dirty.resources.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        let mut dirty_guard = DirtyResetGuard(&self.dirty.resources, true);
        let (peer, supports_resources) = {
            let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
            (inner.peer.clone(), inner.supports_resources)
        };
        let Some(peer) = peer else {
            dirty_guard.1 = false;
            return Ok(false);
        };
        if !supports_resources {
            dirty_guard.1 = false;
            return Ok(false);
        }
        let timeout = Duration::from_secs(self.config.tool_timeout_secs.max(1));
        let resources = tokio::select! {
            biased;
            _ = hub_cancel.cancelled() => {
                bail!("refreshing resources for '{}' cancelled by hub shutdown", self.name);
            }
            _ = caller_cancel.cancelled() => {
                bail!("refreshing resources for '{}' cancelled", self.name);
            }
            _ = tokio::time::sleep(timeout) => {
                bail!("refreshing resources for '{}' timed out after {}s", self.name, timeout.as_secs());
            }
            res = peer.list_all_resources() => res,
        };
        let resources = match resources {
            Ok(list) => list,
            Err(e) => {
                self.retire_if_transport_error(&e).await;
                return Err(anyhow!(
                    "refreshing resources for '{}': {}",
                    self.name,
                    redact_secrets(&e.to_string(), &self.secrets)
                ));
            }
        };
        let templates_res = tokio::select! {
            biased;
            _ = hub_cancel.cancelled() => {
                bail!("refreshing resource templates for '{}' cancelled by hub shutdown", self.name);
            }
            _ = caller_cancel.cancelled() => {
                bail!("refreshing resource templates for '{}' cancelled", self.name);
            }
            _ = tokio::time::sleep(timeout) => {
                bail!("refreshing resource templates for '{}' timed out after {}s", self.name, timeout.as_secs());
            }
            res = peer.list_all_resource_templates() => res,
        };
        let templates = match templates_res {
            Ok(list) => list,
            Err(ServiceError::McpError(err_data))
                if err_data.code == ErrorCode::METHOD_NOT_FOUND =>
            {
                Vec::new()
            }
            Err(e) => {
                self.retire_if_transport_error(&e).await;
                return Err(anyhow!(
                    "refreshing resource templates for '{}': {}",
                    self.name,
                    redact_secrets(&e.to_string(), &self.secrets)
                ));
            }
        };
        {
            let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
            inner.resources = resources
                .into_iter()
                .map(|resource| CachedMcpResource {
                    server: self.name.clone(),
                    resource,
                })
                .collect();
            inner.resource_templates = templates
                .into_iter()
                .map(|template| CachedMcpResourceTemplate {
                    server: self.name.clone(),
                    template,
                })
                .collect();
        }
        dirty_guard.1 = false;
        Ok(true)
    }

    async fn refresh_prompts_if_dirty(
        &self,
        hub_cancel: &CancellationToken,
        caller_cancel: &CancellationToken,
    ) -> Result<bool> {
        if !self.dirty.prompts.load(Ordering::Acquire) {
            return Ok(false);
        }
        let _guard = self.refresh_lock.lock().await;
        if !self.dirty.prompts.swap(false, Ordering::AcqRel) {
            return Ok(false);
        }
        let mut dirty_guard = DirtyResetGuard(&self.dirty.prompts, true);
        let (peer, supports_prompts) = {
            let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
            (inner.peer.clone(), inner.supports_prompts)
        };
        let Some(peer) = peer else {
            dirty_guard.1 = false;
            return Ok(false);
        };
        if !supports_prompts {
            dirty_guard.1 = false;
            return Ok(false);
        }
        let timeout = Duration::from_secs(self.config.tool_timeout_secs.max(1));
        let raw_prompts = tokio::select! {
            biased;
            _ = hub_cancel.cancelled() => {
                bail!("refreshing prompts for '{}' cancelled by hub shutdown", self.name);
            }
            _ = caller_cancel.cancelled() => {
                bail!("refreshing prompts for '{}' cancelled", self.name);
            }
            _ = tokio::time::sleep(timeout) => {
                bail!("refreshing prompts for '{}' timed out after {}s", self.name, timeout.as_secs());
            }
            res = peer.list_all_prompts() => res,
        };
        let raw_prompts = match raw_prompts {
            Ok(list) => list,
            Err(e) => {
                self.retire_if_transport_error(&e).await;
                return Err(anyhow!(
                    "refreshing prompts for '{}': {}",
                    self.name,
                    redact_secrets(&e.to_string(), &self.secrets)
                ));
            }
        };
        let cached = fetch_cached_prompts(
            &self.name,
            &peer,
            raw_prompts,
            hub_cancel,
            caller_cancel,
            timeout,
        )
        .await?;
        self.inner
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .prompts = cached;
        dirty_guard.1 = false;
        Ok(true)
    }
}

/// Process- or session-level owner of live MCP connections, child processes,
/// tool/resource/prompt caches, and root cancellation.
///
/// Multi-session hosts (`mink-server`) hold one shared `Arc<McpHub>` and mount
/// lightweight per-session [`McpPlugin`](crate::McpPlugin) adapters via
/// [`McpPlugin::from_hub`](crate::McpPlugin::from_hub).
pub struct McpHub {
    servers: BTreeMap<String, Arc<ServerEntry>>,
    direct_name_map: RwLock<McpToolNameMap>,
    direct_tool_limit: usize,
    untrusted_servers: Vec<UntrustedServerNotice>,
    warnings: Vec<String>,
    root_cancel: CancellationToken,
    runtime_handle: Option<tokio::runtime::Handle>,
    shutting_down: AtomicBool,
    shutdown_done: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
}

/// Builder allowing callers/tests to mix configured servers and pre-constructed
/// in-memory `rmcp` transports in the same `McpHub`.
pub struct McpHubBuilder {
    config: McpConfig,
    untrusted_servers: Vec<UntrustedServerNotice>,
    warnings: Vec<String>,
    custom_connectors: HashMap<String, BoxedCustomConnect>,
}

type BoxedCustomConnect = Box<
    dyn FnOnce(McpClientHandler) -> futures::future::BoxFuture<'static, Result<McpRunningService>>
        + Send,
>;

impl McpHubBuilder {
    pub fn new(config: McpConfig) -> Self {
        Self {
            config,
            untrusted_servers: Vec::new(),
            warnings: Vec::new(),
            custom_connectors: HashMap::new(),
        }
    }

    pub fn with_untrusted_servers(mut self, notices: Vec<UntrustedServerNotice>) -> Self {
        self.untrusted_servers = notices;
        self
    }

    pub fn with_warnings(mut self, warnings: Vec<String>) -> Self {
        self.warnings = warnings;
        self
    }

    /// Register a custom `rmcp` transport for `name` (used primarily for
    /// hermetic in-memory tests or embedded host bridges).
    pub fn with_transport<T, E, A>(
        mut self,
        name: impl Into<String>,
        server_config: McpServerConfig,
        transport: T,
    ) -> Self
    where
        T: IntoTransport<RoleClient, E, A> + Send + 'static,
        E: std::error::Error + Send + Sync + 'static,
        A: Send + 'static,
    {
        let name = name.into();
        self.config.servers.insert(name.clone(), server_config);
        self.custom_connectors.insert(
            name,
            Box::new(move |handler| {
                Box::pin(async move {
                    rmcp::serve_client(handler, transport)
                        .await
                        .map_err(|e| anyhow!("MCP handshake failed: {e}"))
                })
            }),
        );
        self
    }

    pub async fn connect(mut self) -> Result<Arc<McpHub>> {
        let runtime_handle = tokio::runtime::Handle::try_current().ok();
        let mut join_handles = Vec::with_capacity(self.config.servers.len());

        for (name, server_cfg) in self.config.servers {
            if !server_cfg.enabled {
                continue;
            }
            let custom = self.custom_connectors.remove(&name);
            join_handles.push(tokio::spawn(async move {
                connect_single_server(name, server_cfg, custom).await
            }));
        }

        let mut connected_entries: BTreeMap<String, Arc<ServerEntry>> = BTreeMap::new();
        let mut required_failure: Option<anyhow::Error> = None;

        for handle in join_handles {
            let outcome = match handle.await {
                Ok(res) => res,
                Err(join_err) => {
                    required_failure
                        .get_or_insert_with(|| anyhow!("MCP connect task panicked: {join_err}"));
                    continue;
                }
            };
            match outcome {
                Ok(entry) => {
                    connected_entries.insert(entry.name.clone(), Arc::new(entry));
                }
                Err(boxed) => {
                    let (entry, err) = *boxed;
                    if entry.config.required && required_failure.is_none() {
                        required_failure = Some(err.context(format!(
                            "required MCP server '{}' failed to start",
                            entry.name
                        )));
                    }
                    connected_entries.insert(entry.name.clone(), Arc::new(entry));
                }
            }
        }

        if let Some(err) = required_failure {
            // Fail-closed: clean up any servers that already connected before returning Err.
            for entry in connected_entries.values() {
                shutdown_server_entry(entry, Duration::from_secs(1)).await;
            }
            return Err(err);
        }

        resolve_exposures(&connected_entries, self.config.direct_tool_limit);
        let direct_name_map = build_direct_name_map(&connected_entries);

        Ok(Arc::new(McpHub {
            servers: connected_entries,
            direct_name_map: RwLock::new(direct_name_map),
            direct_tool_limit: self.config.direct_tool_limit,
            untrusted_servers: self.untrusted_servers,
            warnings: self.warnings,
            root_cancel: CancellationToken::new(),
            runtime_handle,
            shutting_down: AtomicBool::new(false),
            shutdown_done: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
        }))
    }
}

impl McpHub {
    pub async fn connect(config: McpConfig) -> Result<Arc<Self>> {
        McpHubBuilder::new(config).connect().await
    }

    pub async fn connect_loaded(loaded: LoadedMcpConfig) -> Result<Arc<Self>> {
        McpHubBuilder::new(loaded.config)
            .with_untrusted_servers(loaded.untrusted_servers)
            .with_warnings(loaded.warnings)
            .connect()
            .await
    }

    pub fn builder(config: McpConfig) -> McpHubBuilder {
        McpHubBuilder::new(config)
    }

    pub fn child_cancel(&self) -> CancellationToken {
        self.root_cancel.linked_child_token()
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire) || self.root_cancel.is_cancelled()
    }

    pub fn untrusted_servers(&self) -> &[UntrustedServerNotice] {
        &self.untrusted_servers
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn direct_name_map(&self) -> McpToolNameMap {
        self.direct_name_map
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn server_config(&self, name: &str) -> Option<&McpServerConfig> {
        self.servers.get(name).map(|e| &e.config)
    }

    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.servers
            .values()
            .map(|entry| {
                let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
                McpServerStatus {
                    name: entry.name.clone(),
                    transport: entry.transport_label.clone(),
                    state: inner.state.clone(),
                    exposure: inner.exposure,
                    tool_count: inner.tools.len(),
                    resource_count: inner.resources.len(),
                    resource_template_count: inner.resource_templates.len(),
                    prompt_count: inner.prompts.len(),
                    instructions_present: inner
                        .instructions
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                    stderr_tail: entry
                        .stderr_tail
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .cloned()
                        .collect(),
                }
            })
            .collect()
    }

    fn direct_tools_with_map(
        &self,
        map: &McpToolNameMap,
    ) -> Vec<(String, CachedMcpTool, McpServerConfig)> {
        let mut out = Vec::new();
        for entry in self.servers.values() {
            let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
            if !matches!(inner.state, McpServerState::Connected)
                || inner.exposure != ResolvedExposure::Direct
            {
                continue;
            }
            for cached in &inner.tools {
                if let Some(exposed) = map.exposed_name(&cached.server, cached.tool.name.as_ref()) {
                    out.push((exposed.to_string(), cached.clone(), entry.config.clone()));
                }
            }
        }
        out
    }

    pub fn direct_tools(&self) -> Vec<(String, CachedMcpTool, McpServerConfig)> {
        let map = self
            .direct_name_map
            .read()
            .unwrap_or_else(|e| e.into_inner());
        self.direct_tools_with_map(&map)
    }

    fn reconcile_exposures_and_map(&self) {
        let mut map = self
            .direct_name_map
            .write()
            .unwrap_or_else(|e| e.into_inner());
        reconcile_auto_exposures(&self.servers, self.direct_tool_limit);
        *map = build_direct_name_map(&self.servers);
    }

    pub fn meta_server_availability(&self, server: &str) -> MetaServerAvailability {
        let Some(entry) = self.servers.get(server) else {
            return MetaServerAvailability::NotMeta;
        };
        let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
        if inner.exposure != ResolvedExposure::Meta {
            return MetaServerAvailability::NotMeta;
        }
        match &inner.state {
            McpServerState::Connected => MetaServerAvailability::Connected,
            McpServerState::Disconnected => MetaServerAvailability::Unavailable(format!(
                "MCP server '{server}' is disconnected"
            )),
            McpServerState::Failed { error } => MetaServerAvailability::Unavailable(format!(
                "MCP server '{server}' is unavailable: {error}"
            )),
        }
    }

    pub fn is_meta_server(&self, server: &str) -> bool {
        matches!(
            self.meta_server_availability(server),
            MetaServerAvailability::Connected
        )
    }

    pub(crate) fn plugin_snapshot(&self) -> PluginSnapshot {
        // Hold `direct_name_map` read guard across exposure/tool inspection so
        // `reconcile_exposures_and_map` cannot expose a half-updated transition.
        let map = self
            .direct_name_map
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let direct_tools = self.direct_tools_with_map(&map);
        let mut has_meta = false;
        let mut meta_scope = None;
        let mut has_resources = false;
        let mut resources_scope = None;
        let mut has_prompts = false;
        let mut prompts_scope = None;
        let mut has_instructions = false;

        for entry in self.servers.values() {
            let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
            if !matches!(inner.state, McpServerState::Connected) {
                continue;
            }
            if inner.exposure == ResolvedExposure::Meta {
                has_meta = true;
                meta_scope = Some(match meta_scope {
                    Some(prev) => max_role_scope(prev, entry.config.role_scope),
                    None => entry.config.role_scope,
                });
            }
            if inner.supports_resources {
                has_resources = true;
                resources_scope = Some(match resources_scope {
                    Some(prev) => max_role_scope(prev, entry.config.role_scope),
                    None => entry.config.role_scope,
                });
            }
            if inner.prompts.iter().any(|p| p.zero_arg_content.is_none()) {
                has_prompts = true;
                prompts_scope = Some(match prompts_scope {
                    Some(prev) => max_role_scope(prev, entry.config.role_scope),
                    None => entry.config.role_scope,
                });
            }
            if inner
                .instructions
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
            {
                has_instructions = true;
            }
        }
        drop(map);
        let mut registered_tools: Vec<String> = direct_tools
            .iter()
            .map(|(name, _, _)| name.clone())
            .collect();
        if has_meta {
            registered_tools.push("McpSearchTools".to_string());
            registered_tools.push("McpCallTool".to_string());
        }
        if has_resources {
            registered_tools.push("McpListResources".to_string());
            registered_tools.push("McpReadResource".to_string());
        }
        if has_prompts {
            registered_tools.push("McpGetPrompt".to_string());
        }
        PluginSnapshot {
            direct_tools,
            registered_tools,
            has_meta,
            has_resources,
            has_prompts,
            meta_role_scope: map_role_scope(meta_scope.unwrap_or(McpRoleScopeConfig::PrimaryOnly)),
            resources_role_scope: map_role_scope(
                resources_scope.unwrap_or(McpRoleScopeConfig::PrimaryAndSubAgent),
            ),
            prompts_role_scope: map_role_scope(
                prompts_scope.unwrap_or(McpRoleScopeConfig::PrimaryAndSubAgent),
            ),
            should_install_model_hook: has_meta || has_instructions,
        }
    }

    /// Bounded, best-effort dirty tool refresh used by `McpModelRequestHook` so
    /// slow or hung optional MCP servers cannot abort the main LLM turn.
    pub async fn refresh_tools_dirty_bounded(&self, cancel: &CancellationToken, budget: Duration) {
        if self.is_shutting_down() || cancel.is_cancelled() {
            return;
        }
        let dirty_connected: Vec<&Arc<ServerEntry>> = self
            .servers
            .values()
            .filter(|entry| {
                entry.dirty.tools.load(Ordering::Acquire)
                    && matches!(
                        entry.inner.read().unwrap_or_else(|e| e.into_inner()).state,
                        McpServerState::Connected
                    )
            })
            .collect();
        if dirty_connected.is_empty() {
            return;
        }
        // The budget bounds the wait, not the bookkeeping: a server that
        // answered before the deadline already replaced its tool list, and its
        // dirty flag is cleared, so a skipped reconcile here would never be
        // retried.
        let changed = std::sync::atomic::AtomicBool::new(false);
        let futs = dirty_connected.into_iter().map(|entry| {
            let changed = &changed;
            async move {
                if matches!(
                    entry
                        .refresh_tools_if_dirty(&self.root_cancel, cancel)
                        .await,
                    Ok(true)
                ) {
                    changed.store(true, Ordering::Release);
                }
            }
        });
        let _ = tokio::time::timeout(budget, futures::future::join_all(futs)).await;
        if changed.load(Ordering::Acquire) {
            self.reconcile_exposures_and_map();
        }
    }

    /// Refresh any servers whose dirty flags were set by `tools/list_changed`,
    /// `resources/list_changed`, or `prompts/list_changed` notifications, and
    /// rebuild `direct_name_map` if any `Direct` server's tool list changed.
    pub async fn refresh_dirty(&self) {
        self.refresh_dirty_with_cancel(&CancellationToken::new())
            .await;
    }

    pub async fn refresh_dirty_with_cancel(&self, cancel: &CancellationToken) {
        if self.is_shutting_down() || cancel.is_cancelled() {
            return;
        }
        let connected: Vec<&Arc<ServerEntry>> = self
            .servers
            .values()
            .filter(|entry| {
                matches!(
                    entry.inner.read().unwrap_or_else(|e| e.into_inner()).state,
                    McpServerState::Connected
                )
            })
            .collect();
        let futs = connected.into_iter().map(|entry| async move {
            let tools_changed = matches!(
                entry
                    .refresh_tools_if_dirty(&self.root_cancel, cancel)
                    .await,
                Ok(true)
            );
            let _ = entry
                .refresh_resources_if_dirty(&self.root_cancel, cancel)
                .await;
            let _ = entry
                .refresh_prompts_if_dirty(&self.root_cancel, cancel)
                .await;
            tools_changed
        });
        let changed_flags = futures::future::join_all(futs).await;
        if changed_flags.into_iter().any(|changed| changed) {
            self.reconcile_exposures_and_map();
        }
    }

    /// 这个 hub 实际会注册的工具名：直连工具 + 按能力启用的元工具。
    ///
    /// 宿主把它并入 `enabled_tools` 白名单时必须用这一份。自己按 `has_*`
    /// 重写一套判断迟早会和 `McpPlugin::install_into` 漂移，而白名单里多一个
    /// 没有注册的名字，会让会话创建直接以 `unknown tool` 失败。
    pub fn registered_tool_names(&self) -> Vec<String> {
        self.plugin_snapshot().registered_tools
    }

    pub fn has_meta_servers(&self) -> bool {
        self.servers.values().any(|entry| {
            let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
            matches!(inner.state, McpServerState::Connected)
                && inner.exposure == ResolvedExposure::Meta
        })
    }

    pub fn meta_server_summaries(&self) -> Vec<(String, usize)> {
        self.servers
            .values()
            .filter_map(|entry| {
                let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
                (matches!(inner.state, McpServerState::Connected)
                    && inner.exposure == ResolvedExposure::Meta)
                    .then(|| (entry.name.clone(), inner.tools.len()))
            })
            .collect()
    }

    pub fn server_instructions(&self) -> Vec<(String, String)> {
        self.servers
            .values()
            .filter_map(|entry| {
                let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
                if !matches!(inner.state, McpServerState::Connected) {
                    return None;
                }
                let text = inner.instructions.as_deref()?.trim();
                (!text.is_empty()).then(|| (entry.name.clone(), text.to_string()))
            })
            .collect()
    }

    pub fn has_resource_servers(&self) -> bool {
        self.servers.values().any(|entry| {
            let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
            inner.supports_resources && matches!(inner.state, McpServerState::Connected)
        })
    }

    pub fn has_parameterized_prompts(&self) -> bool {
        self.servers.values().any(|entry| {
            let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
            matches!(inner.state, McpServerState::Connected)
                && inner
                    .prompts
                    .iter()
                    .any(|p| p.prompt.arguments.as_ref().is_some_and(|a| !a.is_empty()))
        })
    }

    pub fn cached_prompts(&self) -> Vec<CachedMcpPrompt> {
        let mut out = Vec::new();
        for entry in self.servers.values() {
            let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
            if matches!(inner.state, McpServerState::Connected) {
                out.extend(inner.prompts.iter().cloned());
            }
        }
        out
    }

    pub async fn search_tools(
        &self,
        query: Option<&str>,
        server_filter: Option<&str>,
        meta_only: bool,
        limit: usize,
    ) -> Result<Vec<CachedMcpTool>> {
        let mut matches = Vec::new();
        let mut rebuild_direct_map = false;
        let needle = query.map(|q| q.trim().to_ascii_lowercase());
        let no_caller_cancel = CancellationToken::new();
        'servers: for entry in self.servers.values() {
            if let Some(filter) = server_filter
                && entry.name != filter
            {
                continue;
            }
            {
                let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
                if meta_only && inner.exposure != ResolvedExposure::Meta {
                    continue;
                }
                if !matches!(inner.state, McpServerState::Connected) {
                    continue;
                }
            }
            if matches!(
                entry
                    .refresh_tools_if_dirty(&self.root_cancel, &no_caller_cancel)
                    .await,
                Ok(true)
            ) {
                rebuild_direct_map = true;
            }
            let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
            for cached in &inner.tools {
                if let Some(needle) = &needle
                    && !needle.is_empty()
                {
                    let name_hit = cached.tool.name.to_ascii_lowercase().contains(needle);
                    let desc_hit = cached
                        .tool
                        .description
                        .as_deref()
                        .is_some_and(|d| d.to_ascii_lowercase().contains(needle));
                    let server_hit = cached.server.to_ascii_lowercase().contains(needle);
                    if !name_hit && !desc_hit && !server_hit {
                        continue;
                    }
                }
                matches.push(cached.clone());
                if matches.len() >= limit {
                    // Break before rebuilding `direct_name_map` so `inner` read
                    // guard is dropped first (avoiding lock-order inversion).
                    break 'servers;
                }
            }
        }
        if rebuild_direct_map {
            self.reconcile_exposures_and_map();
        }
        Ok(matches)
    }

    pub async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: serde_json::Value,
        session_cancel: &CancellationToken,
        timeout_override: Option<Duration>,
    ) -> std::result::Result<CallToolResult, McpCallError> {
        if self.is_shutting_down() || session_cancel.is_cancelled() {
            return Err(McpCallError::Cancelled(format!(
                "MCP call '{server}.{tool}' cancelled because session or hub is closing"
            )));
        }
        let Some(entry) = self.servers.get(server) else {
            return Err(McpCallError::InvalidParams(format!(
                "unknown MCP server '{server}'"
            )));
        };
        if !entry.is_tool_allowed(tool) {
            return Err(McpCallError::InvalidParams(format!(
                "tool '{tool}' on MCP server '{server}' is denied by policy"
            )));
        }
        let peer = entry
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .peer
            .clone()
            .ok_or_else(|| {
                McpCallError::Other(anyhow!("MCP server '{server}' is not connected"))
            })?;

        let arg_obj: Option<JsonObject> = match arguments {
            serde_json::Value::Null => None,
            serde_json::Value::Object(map) => Some(map),
            _ => {
                return Err(McpCallError::InvalidParams(
                    "MCP tool arguments must be a JSON object".to_string(),
                ));
            }
        };

        let mut params = CallToolRequestParams::new(tool.to_string());
        if let Some(args) = arg_obj {
            params = params.with_arguments(args);
        }

        let timeout =
            timeout_override.unwrap_or_else(|| Duration::from_secs(entry.config.tool_timeout_secs));
        // `rmcp::Peer::call_tool` routes through `send_request_cancel_on_drop`
        // (`AbandonedRequestGuard`), so dropping `fut` on timeout or cancellation
        // automatically sends `notifications/cancelled` to the remote server.
        let fut = peer.call_tool(params);
        let result = tokio::select! {
            biased;
            _ = self.root_cancel.cancelled() => {
                return Err(McpCallError::Cancelled(format!("MCP call '{server}.{tool}' cancelled by hub shutdown")));
            }
            _ = session_cancel.cancelled() => {
                return Err(McpCallError::Cancelled(format!("MCP call '{server}.{tool}' cancelled by session closing")));
            }
            _ = tokio::time::sleep(timeout) => {
                return Err(McpCallError::Timeout(format!(
                    "MCP call '{server}.{tool}' timed out after {}s",
                    timeout.as_secs()
                )));
            }
            res = fut => res,
        };

        match result {
            Ok(res) => Ok(res),
            Err(ServiceError::McpError(err_data)) if err_data.code == ErrorCode::INVALID_PARAMS => {
                Err(McpCallError::InvalidParams(redact_secrets(
                    err_data.message.as_ref(),
                    &entry.secrets,
                )))
            }
            Err(ServiceError::Cancelled { reason }) => Err(McpCallError::Cancelled(
                reason
                    .map(|r| redact_secrets(&r, &entry.secrets))
                    .unwrap_or_else(|| format!("MCP call '{server}.{tool}' cancelled")),
            )),
            Err(ServiceError::Timeout { .. }) => Err(McpCallError::Timeout(format!(
                "MCP call '{server}.{tool}' timed out"
            ))),
            Err(err) => {
                entry.retire_if_transport_error(&err).await;
                Err(McpCallError::Other(anyhow!(
                    "MCP tool '{server}.{tool}' failed: {}",
                    redact_secrets(&err.to_string(), &entry.secrets)
                )))
            }
        }
    }

    pub async fn list_resources(
        &self,
        server_filter: Option<&str>,
        session_cancel: &CancellationToken,
    ) -> Result<Vec<CachedMcpResource>> {
        if self.is_shutting_down() || session_cancel.is_cancelled() {
            bail!("MCP session or hub is closing");
        }
        let mut out = Vec::new();
        for entry in self.servers.values() {
            if let Some(filter) = server_filter
                && entry.name != filter
            {
                continue;
            }
            {
                let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
                if !inner.supports_resources || !matches!(inner.state, McpServerState::Connected) {
                    continue;
                }
            }
            let _ = entry
                .refresh_resources_if_dirty(&self.root_cancel, session_cancel)
                .await;
            out.extend(
                entry
                    .inner
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .resources
                    .iter()
                    .cloned(),
            );
        }
        Ok(out)
    }

    pub async fn list_resource_templates(
        &self,
        server_filter: Option<&str>,
        session_cancel: &CancellationToken,
    ) -> Result<Vec<CachedMcpResourceTemplate>> {
        if self.is_shutting_down() || session_cancel.is_cancelled() {
            bail!("MCP session or hub is closing");
        }
        let mut out = Vec::new();
        for entry in self.servers.values() {
            if let Some(filter) = server_filter
                && entry.name != filter
            {
                continue;
            }
            {
                let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
                if !inner.supports_resources || !matches!(inner.state, McpServerState::Connected) {
                    continue;
                }
            }
            let _ = entry
                .refresh_resources_if_dirty(&self.root_cancel, session_cancel)
                .await;
            out.extend(
                entry
                    .inner
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .resource_templates
                    .iter()
                    .cloned(),
            );
        }
        Ok(out)
    }

    pub async fn read_resource(
        &self,
        server: &str,
        uri: &str,
        session_cancel: &CancellationToken,
    ) -> std::result::Result<ReadResourceResult, McpCallError> {
        if self.is_shutting_down() || session_cancel.is_cancelled() {
            return Err(McpCallError::Cancelled(
                "MCP resource read cancelled because session or hub is closing".to_string(),
            ));
        }
        let Some(entry) = self.servers.get(server) else {
            return Err(McpCallError::InvalidParams(format!(
                "unknown MCP server '{server}'"
            )));
        };
        let peer = entry
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .peer
            .clone()
            .ok_or_else(|| {
                McpCallError::Other(anyhow!("MCP server '{server}' is not connected"))
            })?;
        let timeout = Duration::from_secs(entry.config.tool_timeout_secs);
        // `rmcp::Peer::read_resource` uses `send_request_cancel_on_drop`, notifying the server if dropped.
        let fut = peer.read_resource(ReadResourceRequestParams::new(uri.to_string()));
        let res = tokio::select! {
            biased;
            _ = self.root_cancel.cancelled() => {
                return Err(McpCallError::Cancelled("MCP resource read cancelled by hub shutdown".into()));
            }
            _ = session_cancel.cancelled() => {
                return Err(McpCallError::Cancelled("MCP resource read cancelled by session closing".into()));
            }
            _ = tokio::time::sleep(timeout) => {
                return Err(McpCallError::Timeout(format!(
                    "MCP resource read '{server}:{uri}' timed out after {}s",
                    timeout.as_secs()
                )));
            }
            res = fut => res,
        };
        match res {
            Ok(result) => Ok(result),
            Err(ServiceError::McpError(err_data)) if err_data.code == ErrorCode::INVALID_PARAMS => {
                Err(McpCallError::InvalidParams(redact_secrets(
                    err_data.message.as_ref(),
                    &entry.secrets,
                )))
            }
            Err(ServiceError::Cancelled { reason }) => Err(McpCallError::Cancelled(
                reason
                    .map(|r| redact_secrets(&r, &entry.secrets))
                    .unwrap_or_else(|| {
                        format!("reading resource '{uri}' from '{server}' cancelled")
                    }),
            )),
            Err(ServiceError::Timeout { .. }) => Err(McpCallError::Timeout(format!(
                "reading resource '{uri}' from MCP server '{server}' timed out"
            ))),
            Err(err) => {
                entry.retire_if_transport_error(&err).await;
                Err(McpCallError::Other(anyhow!(
                    "reading resource '{uri}' from MCP server '{server}' failed: {}",
                    redact_secrets(&err.to_string(), &entry.secrets)
                )))
            }
        }
    }

    pub async fn get_prompt(
        &self,
        server: &str,
        prompt: &str,
        arguments: Option<BTreeMap<String, String>>,
        session_cancel: &CancellationToken,
    ) -> std::result::Result<GetPromptResult, McpCallError> {
        if self.is_shutting_down() || session_cancel.is_cancelled() {
            return Err(McpCallError::Cancelled(
                "MCP prompt fetch cancelled because session or hub is closing".to_string(),
            ));
        }
        let Some(entry) = self.servers.get(server) else {
            return Err(McpCallError::InvalidParams(format!(
                "unknown MCP server '{server}'"
            )));
        };
        let _ = entry
            .refresh_prompts_if_dirty(&self.root_cancel, session_cancel)
            .await;
        let peer = entry
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .peer
            .clone()
            .ok_or_else(|| {
                McpCallError::Other(anyhow!("MCP server '{server}' is not connected"))
            })?;

        let mut params = GetPromptRequestParams::new(prompt.to_string());
        if let Some(args) = arguments {
            let mut obj = JsonObject::new();
            for (k, v) in args {
                obj.insert(k, serde_json::Value::String(v));
            }
            params = params.with_arguments(obj);
        }
        let timeout = Duration::from_secs(entry.config.tool_timeout_secs);
        // `rmcp::Peer::get_prompt` uses `send_request_cancel_on_drop`, notifying the server if dropped.
        let fut = peer.get_prompt(params);
        let res = tokio::select! {
            biased;
            _ = self.root_cancel.cancelled() => {
                return Err(McpCallError::Cancelled("MCP prompt fetch cancelled by hub shutdown".into()));
            }
            _ = session_cancel.cancelled() => {
                return Err(McpCallError::Cancelled("MCP prompt fetch cancelled by session closing".into()));
            }
            _ = tokio::time::sleep(timeout) => {
                return Err(McpCallError::Timeout(format!(
                    "MCP prompt '{server}.{prompt}' timed out after {}s",
                    timeout.as_secs()
                )));
            }
            res = fut => res,
        };
        match res {
            Ok(result) => Ok(result),
            Err(ServiceError::McpError(err_data)) if err_data.code == ErrorCode::INVALID_PARAMS => {
                Err(McpCallError::InvalidParams(redact_secrets(
                    err_data.message.as_ref(),
                    &entry.secrets,
                )))
            }
            Err(ServiceError::Cancelled { reason }) => Err(McpCallError::Cancelled(
                reason
                    .map(|r| redact_secrets(&r, &entry.secrets))
                    .unwrap_or_else(|| {
                        format!("getting prompt '{prompt}' from '{server}' cancelled")
                    }),
            )),
            Err(ServiceError::Timeout { .. }) => Err(McpCallError::Timeout(format!(
                "getting prompt '{prompt}' from MCP server '{server}' timed out"
            ))),
            Err(err) => {
                entry.retire_if_transport_error(&err).await;
                Err(McpCallError::Other(anyhow!(
                    "getting prompt '{prompt}' from MCP server '{server}' failed: {}",
                    redact_secrets(&err.to_string(), &entry.secrets)
                )))
            }
        }
    }

    /// Gracefully close all MCP connections and reap stdio child processes.
    /// Idempotent across repeated or concurrent invocations: waits up to
    /// `grace` for an already-started shutdown to finish.
    pub async fn shutdown(&self, grace: Duration) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            let _ = tokio::time::timeout(grace, async {
                loop {
                    let notified = self.shutdown_notify.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.shutdown_done.load(Ordering::Acquire) {
                        return;
                    }
                    notified.await;
                }
            })
            .await;
            return;
        }
        self.root_cancel.cancel();
        let futs = self
            .servers
            .values()
            .map(|entry| shutdown_server_entry(entry, grace));
        futures::future::join_all(futs).await;
        self.shutdown_done.store(true, Ordering::Release);
        self.shutdown_notify.notify_waiters();
    }

    /// Synchronous best-effort shutdown hook for `AgentOptions::add_teardown` / `Drop`.
    pub fn begin_shutdown(self: &Arc<Self>) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        self.root_cancel.cancel();
        if let Some(handle) = &self.runtime_handle {
            let hub = Arc::clone(self);
            handle.spawn(async move {
                let futs = hub
                    .servers
                    .values()
                    .map(|entry| shutdown_server_entry(entry, Duration::from_secs(1)));
                futures::future::join_all(futs).await;
                hub.shutdown_done.store(true, Ordering::Release);
                hub.shutdown_notify.notify_waiters();
            });
        } else {
            for entry in self.servers.values() {
                {
                    let mut inner = entry.inner.write().unwrap_or_else(|e| e.into_inner());
                    inner.peer = None;
                    inner.state = McpServerState::Disconnected;
                }
                if let Ok(mut guard) = entry.service.try_lock() {
                    guard.take();
                }
            }
            self.shutdown_done.store(true, Ordering::Release);
            self.shutdown_notify.notify_waiters();
        }
    }
}

impl Drop for McpHub {
    fn drop(&mut self) {
        if self.shutting_down.swap(true, Ordering::AcqRel) {
            return;
        }
        self.root_cancel.cancel();
        if let Some(handle) = &self.runtime_handle {
            let entries: Vec<Arc<ServerEntry>> = self.servers.values().cloned().collect();
            let done = Arc::clone(&self.shutdown_done);
            let notify = Arc::clone(&self.shutdown_notify);
            if !entries.is_empty() {
                handle.spawn(async move {
                    let futs = entries
                        .iter()
                        .map(|entry| shutdown_server_entry(entry, Duration::from_secs(1)));
                    futures::future::join_all(futs).await;
                    done.store(true, Ordering::Release);
                    notify.notify_waiters();
                });
            } else {
                done.store(true, Ordering::Release);
                notify.notify_waiters();
            }
        } else {
            for entry in self.servers.values() {
                {
                    let mut inner = entry.inner.write().unwrap_or_else(|e| e.into_inner());
                    inner.peer = None;
                    inner.state = McpServerState::Disconnected;
                }
                if let Ok(mut guard) = entry.service.try_lock() {
                    guard.take();
                }
            }
            self.shutdown_done.store(true, Ordering::Release);
            self.shutdown_notify.notify_waiters();
        }
    }
}

async fn fetch_cached_prompts(
    server_name: &str,
    peer: &Peer<RoleClient>,
    raw_prompts: Vec<Prompt>,
    hub_cancel: &CancellationToken,
    caller_cancel: &CancellationToken,
    timeout: Duration,
) -> Result<Vec<CachedMcpPrompt>> {
    let mut cached_prompts = Vec::with_capacity(raw_prompts.len());
    for prompt in raw_prompts {
        let has_args = prompt.arguments.as_ref().is_some_and(|a| !a.is_empty());
        let zero_arg_content = if !has_args {
            let fetched = tokio::select! {
                biased;
                _ = hub_cancel.cancelled() => {
                    bail!("fetching prompt '{}' for '{}' cancelled by hub shutdown", prompt.name, server_name);
                }
                _ = caller_cancel.cancelled() => {
                    bail!("fetching prompt '{}' for '{}' cancelled", prompt.name, server_name);
                }
                _ = tokio::time::sleep(timeout) => {
                    bail!("fetching prompt '{}' for '{}' timed out after {}s", prompt.name, server_name, timeout.as_secs());
                }
                res = peer.get_prompt(GetPromptRequestParams::new(prompt.name.clone())) => res,
            };
            let res = match fetched {
                Ok(res) => Some(res),
                Err(ServiceError::McpError(_)) => None,
                Err(err) => {
                    return Err(anyhow!(
                        "fetching prompt '{}' for '{}': {err}",
                        prompt.name,
                        server_name
                    ));
                }
            };
            res.and_then(|res| {
                let rendered = crate::bridge::result::render_prompt_result(&res, None);
                (!rendered.trim().is_empty()).then_some(rendered)
            })
        } else {
            None
        };
        cached_prompts.push(CachedMcpPrompt {
            server: server_name.to_string(),
            prompt,
            zero_arg_content,
        });
    }
    Ok(cached_prompts)
}

async fn shutdown_server_entry(entry: &ServerEntry, grace: Duration) {
    entry.inner.write().unwrap_or_else(|e| e.into_inner()).peer = None;
    let mut service_opt = entry.service.lock().await.take();
    if let Some(ref mut service) = service_opt {
        let _ = service.close_with_timeout(grace).await;
    }
    drop(service_opt);
    let mut inner = entry.inner.write().unwrap_or_else(|e| e.into_inner());
    if matches!(inner.state, McpServerState::Connected) {
        inner.state = McpServerState::Disconnected;
    }
}

async fn connect_single_server(
    name: String,
    config: McpServerConfig,
    custom: Option<BoxedCustomConnect>,
) -> std::result::Result<ServerEntry, Box<(ServerEntry, anyhow::Error)>> {
    let transport_label = match &config.transport {
        McpTransportConfig::Stdio { .. } => "stdio".to_string(),
        McpTransportConfig::StreamableHttp { .. } => "streamable-http".to_string(),
    };
    let stderr_tail = new_stderr_tail();
    let secrets = Arc::new(extract_transport_secrets(&config.transport));
    let startup_timeout = Duration::from_secs(config.startup_timeout_secs);
    let handler = McpClientHandler::new();
    let dirty = handler.dirty.clone();

    let connect_fut = async {
        let service = if let Some(connector) = custom {
            connector(handler).await?
        } else {
            match &config.transport {
                McpTransportConfig::Stdio { .. } => {
                    #[cfg(feature = "stdio")]
                    {
                        let proc = spawn_stdio_transport(
                            &name,
                            &config.transport,
                            stderr_tail.clone(),
                            Arc::clone(&secrets),
                        )?;
                        rmcp::serve_client(handler, proc)
                            .await
                            .with_context(|| format!("MCP stdio handshake failed for '{name}'"))?
                    }
                    #[cfg(not(feature = "stdio"))]
                    {
                        let _ = spawn_stdio_transport(
                            &name,
                            &config.transport,
                            stderr_tail.clone(),
                            Arc::clone(&secrets),
                        );
                        bail!("stdio transport is disabled in this build");
                    }
                }
                McpTransportConfig::StreamableHttp { .. } => {
                    #[cfg(feature = "streamable-http")]
                    {
                        let transport = build_http_transport(&name, &config.transport)?;
                        rmcp::serve_client(handler, transport)
                            .await
                            .with_context(|| format!("MCP HTTP handshake failed for '{name}'"))?
                    }
                    #[cfg(not(feature = "streamable-http"))]
                    {
                        let _ = build_http_transport(&name, &config.transport);
                        bail!("streamable-http transport is disabled in this build");
                    }
                }
            }
        };

        let peer = service.peer().clone();
        let peer_info = peer.peer_info();
        let instructions = peer_info
            .as_ref()
            .and_then(|info| info.instructions.clone());
        let caps = peer_info.as_ref().map(|info| &info.capabilities);
        let supports_tools = caps.is_none_or(|c| c.tools.is_some());
        let supports_resources = caps.is_some_and(|c| c.resources.is_some());
        let supports_prompts = caps.is_some_and(|c| c.prompts.is_some());

        let tools = if supports_tools {
            let raw_tools = peer
                .list_all_tools()
                .await
                .with_context(|| format!("listing tools from MCP server '{name}'"))?;
            filter_and_cache_tools(&name, &config, raw_tools)
        } else {
            Vec::new()
        };

        let (resources, resource_templates) = if supports_resources {
            let resources = peer
                .list_all_resources()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|resource| CachedMcpResource {
                    server: name.clone(),
                    resource,
                })
                .collect();
            let templates = peer
                .list_all_resource_templates()
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|template| CachedMcpResourceTemplate {
                    server: name.clone(),
                    template,
                })
                .collect();
            (resources, templates)
        } else {
            (Vec::new(), Vec::new())
        };

        let prompts = if supports_prompts {
            let raw_prompts = peer.list_all_prompts().await.unwrap_or_default();
            let no_cancel = CancellationToken::new();
            fetch_cached_prompts(
                &name,
                &peer,
                raw_prompts,
                &no_cancel,
                &no_cancel,
                startup_timeout,
            )
            .await
            .unwrap_or_default()
        } else {
            Vec::new()
        };

        Ok::<_, anyhow::Error>((
            service,
            peer,
            instructions,
            supports_resources,
            supports_prompts,
            tools,
            resources,
            resource_templates,
            prompts,
        ))
    };

    match tokio::time::timeout(startup_timeout, connect_fut).await {
        Ok(Ok((
            service,
            peer,
            instructions,
            supports_resources,
            supports_prompts,
            tools,
            resources,
            resource_templates,
            prompts,
        ))) => {
            let default_exposure = match config.exposure {
                McpToolExposure::Meta => ResolvedExposure::Meta,
                McpToolExposure::Auto | McpToolExposure::Direct => ResolvedExposure::Direct,
            };
            Ok(ServerEntry {
                name,
                config,
                transport_label,
                service: AsyncMutex::new(Some(service)),
                dirty,
                inner: RwLock::new(ServerRuntimeState {
                    peer: Some(peer),
                    state: McpServerState::Connected,
                    exposure: default_exposure,
                    tools,
                    resources,
                    resource_templates,
                    prompts,
                    instructions,
                    supports_resources,
                    supports_prompts,
                }),
                stderr_tail,
                secrets,
                refresh_lock: AsyncMutex::new(()),
            })
        }
        Ok(Err(err)) => {
            let msg = redact_secrets(&format!("{err:#}"), &secrets);
            let err_redacted = anyhow!("{msg}");
            Err(Box::new((
                ServerEntry::new_failed(name, config, transport_label, msg, stderr_tail, secrets),
                err_redacted,
            )))
        }
        Err(_) => {
            let err = anyhow!(
                "MCP server '{name}' timed out after {}s during startup",
                startup_timeout.as_secs()
            );
            let msg = redact_secrets(&format!("{err:#}"), &secrets);
            Err(Box::new((
                ServerEntry::new_failed(name, config, transport_label, msg, stderr_tail, secrets),
                err,
            )))
        }
    }
}

fn filter_and_cache_tools(
    server_name: &str,
    config: &McpServerConfig,
    tools: Vec<Tool>,
) -> Vec<CachedMcpTool> {
    let mut seen = HashSet::new();
    tools
        .into_iter()
        .filter(|tool| {
            let name = tool.name.as_ref();
            if config.denied_tools.contains(name) {
                return false;
            }
            if let Some(allowed) = &config.allowed_tools
                && !allowed.contains(name)
            {
                return false;
            }
            seen.insert(name.to_string())
        })
        .map(|tool| {
            let raw_schema = tool.schema_as_json_value();
            let normalized_schema = normalize_input_schema(&raw_schema);
            CachedMcpTool {
                server: server_name.to_string(),
                tool,
                normalized_schema,
            }
        })
        .collect()
}

fn resolve_exposures(entries: &BTreeMap<String, Arc<ServerEntry>>, direct_tool_limit: usize) {
    let mut direct_budget_used: usize = entries
        .values()
        .filter(|e| e.config.exposure == McpToolExposure::Direct)
        .map(|e| {
            e.inner
                .read()
                .unwrap_or_else(|err| err.into_inner())
                .tools
                .len()
        })
        .sum();

    for entry in entries.values() {
        let mut inner = entry.inner.write().unwrap_or_else(|e| e.into_inner());
        let resolved = match entry.config.exposure {
            McpToolExposure::Direct => ResolvedExposure::Direct,
            McpToolExposure::Meta => ResolvedExposure::Meta,
            McpToolExposure::Auto => {
                let count = inner.tools.len();
                let has_open_schema = inner
                    .tools
                    .iter()
                    .any(|t| t.normalized_schema.relaxed_open_properties);
                if !has_open_schema && direct_budget_used.saturating_add(count) <= direct_tool_limit
                {
                    direct_budget_used = direct_budget_used.saturating_add(count);
                    ResolvedExposure::Direct
                } else {
                    ResolvedExposure::Meta
                }
            }
        };
        inner.exposure = resolved;
    }
}

fn reconcile_auto_exposures(
    entries: &BTreeMap<String, Arc<ServerEntry>>,
    direct_tool_limit: usize,
) {
    let mut direct_budget_used: usize = entries
        .values()
        .filter(|e| e.config.exposure == McpToolExposure::Direct)
        .filter_map(|e| {
            let inner = e.inner.read().unwrap_or_else(|err| err.into_inner());
            matches!(inner.state, McpServerState::Connected).then_some(inner.tools.len())
        })
        .sum();

    for entry in entries.values() {
        if entry.config.exposure != McpToolExposure::Auto {
            continue;
        }
        let mut inner = entry.inner.write().unwrap_or_else(|e| e.into_inner());
        if !matches!(inner.state, McpServerState::Connected)
            || inner.exposure != ResolvedExposure::Direct
        {
            continue;
        }
        let count = inner.tools.len();
        let has_open_schema = inner
            .tools
            .iter()
            .any(|t| t.normalized_schema.relaxed_open_properties);
        if !has_open_schema && direct_budget_used.saturating_add(count) <= direct_tool_limit {
            direct_budget_used = direct_budget_used.saturating_add(count);
        } else {
            inner.exposure = ResolvedExposure::Meta;
        }
    }
}

fn build_direct_name_map(entries: &BTreeMap<String, Arc<ServerEntry>>) -> McpToolNameMap {
    let mut pairs = Vec::new();
    for entry in entries.values() {
        let inner = entry.inner.read().unwrap_or_else(|e| e.into_inner());
        if !matches!(inner.state, McpServerState::Connected)
            || inner.exposure != ResolvedExposure::Direct
        {
            continue;
        }
        for cached in &inner.tools {
            pairs.push((cached.server.clone(), cached.tool.name.to_string()));
        }
    }
    McpToolNameMap::build(pairs)
}
