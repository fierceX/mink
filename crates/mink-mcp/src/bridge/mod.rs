pub mod direct_tool;
pub mod hooks;
pub mod meta_tools;
pub mod prompts;
pub mod result;

use crate::config::{McpApprovalOverride, McpRoleScopeConfig, McpServerConfig};
use mink::runtime::tools::{ApprovalTier, ToolExecutionMode, ToolRoleScope};
use rmcp::model::ToolAnnotations;

pub fn map_role_scope(scope: McpRoleScopeConfig) -> ToolRoleScope {
    match scope {
        McpRoleScopeConfig::PrimaryOnly => ToolRoleScope::PrimaryOnly,
        McpRoleScopeConfig::PrimaryAndSubAgent => ToolRoleScope::PrimaryAndSubAgent,
        McpRoleScopeConfig::All => ToolRoleScope::All,
    }
}

pub fn resolve_tool_policy(
    server: &McpServerConfig,
    annotations: Option<&ToolAnnotations>,
) -> (ApprovalTier, ToolExecutionMode, bool, bool) {
    let is_read_only = annotations
        .is_some_and(|a| a.read_only_hint == Some(true) && a.destructive_hint != Some(true));

    let approval = match server.approval_override {
        Some(McpApprovalOverride::Read) => ApprovalTier::Read,
        Some(McpApprovalOverride::Write) => ApprovalTier::Write,
        Some(McpApprovalOverride::Exec) => ApprovalTier::Exec,
        None if is_read_only => ApprovalTier::Read,
        None => ApprovalTier::Exec,
    };

    let is_effectively_read_only = match server.approval_override {
        Some(McpApprovalOverride::Read) => true,
        Some(McpApprovalOverride::Write | McpApprovalOverride::Exec) => false,
        None => is_read_only,
    };

    if is_effectively_read_only {
        (approval, ToolExecutionMode::ParallelReadOnly, false, true)
    } else {
        (approval, ToolExecutionMode::Sequential, true, false)
    }
}
