use rmcp::ClientHandler;
use rmcp::model::{ClientCapabilities, ClientConfig, Implementation};
use rmcp::service::{NotificationContext, RoleClient, RunningService};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Default)]
pub struct McpListDirtyFlags {
    pub tools: Arc<AtomicBool>,
    pub resources: Arc<AtomicBool>,
    pub prompts: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct McpClientHandler {
    pub dirty: McpListDirtyFlags,
}

impl McpClientHandler {
    pub fn new() -> Self {
        Self {
            dirty: McpListDirtyFlags::default(),
        }
    }
}

impl Default for McpClientHandler {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientHandler for McpClientHandler {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("mink-mcp", env!("CARGO_PKG_VERSION")),
        )
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.dirty.tools.store(true, Ordering::Release);
    }

    async fn on_resource_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.dirty.resources.store(true, Ordering::Release);
    }

    async fn on_prompt_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.dirty.prompts.store(true, Ordering::Release);
    }
}

pub type McpRunningService = RunningService<RoleClient, McpClientHandler>;
