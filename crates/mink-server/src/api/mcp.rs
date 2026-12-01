use super::*;

pub(super) async fn get_mcp_status(State(state): State<Arc<ApiState>>) -> ApiResponse {
    #[cfg(feature = "mcp-http")]
    {
        let servers = state.registry.mcp_statuses();
        let warnings = state.registry.mcp_warnings();
        ApiResponse::ok(json!({
            "enabled": true,
            "stdio_enabled": cfg!(feature = "mcp"),
            "servers": servers,
            "warnings": warnings,
        }))
    }
    #[cfg(not(feature = "mcp-http"))]
    {
        let _ = state;
        ApiResponse::ok(json!({
            "enabled": false,
            "stdio_enabled": false,
            "servers": [],
            "warnings": [],
        }))
    }
}

pub(super) async fn reload_mcp(State(state): State<Arc<ApiState>>) -> ApiResponse {
    #[cfg(feature = "mcp-http")]
    {
        match state.registry.reload_mcp().await {
            Ok(()) => {
                let servers = state.registry.mcp_statuses();
                let warnings = state.registry.mcp_warnings();
                ApiResponse::ok(json!({
                    "enabled": true,
                    "reloaded": true,
                    "stdio_enabled": cfg!(feature = "mcp"),
                    "servers": servers,
                    "warnings": warnings,
                }))
            }
            Err(error) => ApiResponse::err(500, format!("failed to reload MCP: {error:#}")),
        }
    }
    #[cfg(not(feature = "mcp-http"))]
    {
        let _ = state;
        ApiResponse::ok(json!({
            "enabled": false,
            "reloaded": false,
            "stdio_enabled": false,
            "servers": [],
            "warnings": [],
        }))
    }
}
