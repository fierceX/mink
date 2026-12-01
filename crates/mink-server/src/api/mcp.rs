use super::*;

pub(super) async fn get_mcp_status(State(state): State<Arc<ApiState>>) -> ApiResponse {
    #[cfg(feature = "mcp-http")]
    {
        let servers = state.registry.mcp_statuses();
        ApiResponse::ok(json!({
            "enabled": true,
            "servers": servers,
        }))
    }
    #[cfg(not(feature = "mcp-http"))]
    {
        let _ = state;
        ApiResponse::ok(json!({
            "enabled": false,
            "servers": [],
        }))
    }
}
