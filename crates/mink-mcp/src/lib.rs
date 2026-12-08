//! Model Context Protocol (MCP) client extension for `mink-core`.
//!
//! Built exclusively over `mink::runtime` public seams (`AgentTool`,
//! `RuntimePlugin`, `PostInitHook`, `ModelRequestHook`, `RuntimeSkill`, and
//! `add_on_closing` / `add_teardown`) with zero coupling to `mink-core`.

pub mod bridge;
pub mod client;
pub mod config;
pub mod manager;
pub mod naming;
pub mod plugin;
#[cfg(feature = "rim")]
pub mod rim;
pub mod schema;
pub mod transport;

pub use bridge::hooks::{FilteredMcpTool, McpSessionDiagnostics, McpToolFilterReason};
pub use bridge::meta_tools::META_TOOL_NAMES;
pub use config::{
    DEFAULT_DIRECT_TOOL_LIMIT, DEFAULT_STARTUP_TIMEOUT_SECS, DEFAULT_TOOL_TIMEOUT_SECS,
    LoadedMcpConfig, McpApprovalOverride, McpConfig, McpRoleScopeConfig, McpServerConfig,
    McpToolExposure, McpTransportConfig, McpTrustPolicy, UntrustedServerNotice, load_layered,
    load_layered_async, record_project_file_trust, record_project_trust, trust_store_path,
    user_mcp_config_path,
};
pub use manager::{
    CachedMcpPrompt, CachedMcpResource, CachedMcpResourceTemplate, CachedMcpTool, McpCallError,
    McpHub, McpHubBuilder, McpServerState, McpServerStatus, MetaServerAvailability,
    ResolvedExposure,
};
pub use naming::{McpToolNameMap, McpToolRef};
pub use plugin::McpPlugin;
#[cfg(feature = "rim")]
pub use rim::{MCP_HUB_SEAT, McpRimBundle};
