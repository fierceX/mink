//! REST + SSE API. Unified `ApiResponse{code,message,data}` envelope.

use crate::session::registry::Registry;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
pub(super) use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

mod config;
mod controls;
mod goals;
pub(crate) mod inputs;
mod mcp;
pub mod middleware;
mod mounts;
mod notifications;
pub(crate) mod resources;
mod sessions;
mod stream;
mod trace;

#[cfg(test)]
mod tests;

pub struct ApiState {
    pub registry: Arc<Registry>,
    pub cwd: PathBuf,
    /// Set to `true` when the server begins graceful shutdown. SSE handlers
    /// subscribe to this sender so long-lived streams can terminate without
    /// waiting for the runtime broadcast senders to be dropped. Keeping the
    /// sender in state also prevents receiver `Closed` errors in tests where
    /// no external shutdown sender is held.
    pub shutdown: tokio::sync::watch::Sender<bool>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ApiResponse {
    pub code: u16,
    pub message: String,
    pub data: serde_json::Value,
}

impl ApiResponse {
    pub(super) fn ok(data: serde_json::Value) -> Self {
        Self {
            code: 200,
            message: String::new(),
            data,
        }
    }

    pub(crate) fn err(code: u16, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: serde_json::Value::Null,
        }
    }
}

impl IntoResponse for ApiResponse {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self)).into_response()
    }
}

pub fn api_routes(state: Arc<ApiState>) -> Router {
    let attachment_route = Router::new()
        .route(
            "/api/sessions/{id}/attachments",
            post(inputs::upload_attachment),
        )
        .route("/api/sessions/{id}/files", post(inputs::upload_file))
        .route(
            "/api/sessions/{id}/mounts/{mount_id}/files",
            post(mounts::upload_mount_file),
        )
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024));

    let standard_routes = Router::new()
        .route("/api/version", get(sessions::api_version))
        .route("/api/notifications", get(notifications::list_notifications))
        .route(
            "/api/notifications/stream",
            get(notifications::stream_notifications),
        )
        .route("/api/mcp", get(mcp::get_mcp_status))
        .route("/api/mcp/reload", post(mcp::reload_mcp))
        .route(
            "/api/config",
            get(config::get_config)
                .put(config::put_config)
                .patch(config::patch_config),
        )
        .route(
            "/api/sessions",
            get(sessions::list_sessions).post(sessions::create_session),
        )
        .route(
            "/api/workspace",
            get(sessions::check_workspace).post(sessions::create_workspace),
        )
        .route(
            "/api/sessions/{id}",
            get(sessions::get_session).delete(sessions::delete_session),
        )
        .route("/api/sessions/{id}/open", post(sessions::open_session))
        .route("/api/sessions/{id}/close", post(sessions::close_session))
        .route("/api/sessions/{id}/turn", post(sessions::turn_session))
        .route(
            "/api/sessions/{id}/inputs",
            get(inputs::list_inputs).post(inputs::submit_input),
        )
        .route(
            "/api/sessions/{id}/inputs/{input_id}",
            axum::routing::patch(inputs::edit_input).delete(inputs::withdraw_input),
        )
        .route(
            "/api/sessions/{id}/inputs/{input_id}/resume",
            post(inputs::resume_input),
        )
        .route(
            "/api/sessions/{id}/attachments/{attachment_id}",
            get(inputs::read_attachment),
        )
        .route(
            "/api/sessions/{id}/interrupt",
            post(controls::interrupt_session),
        )
        .route("/api/sessions/{id}/events", get(stream::events_history))
        .route(
            "/api/sessions/{id}/conversation",
            get(stream::conversation_history),
        )
        .route("/api/sessions/{id}/stream", get(stream::stream_events))
        .route("/api/sessions/{id}/plan", get(resources::get_plan))
        .route("/api/sessions/{id}/todo", get(resources::get_todo))
        .route(
            "/api/sessions/{id}/goal",
            get(goals::get_goal).post(goals::create_goal),
        )
        .route("/api/sessions/{id}/goal/{action}", post(goals::goal_action))
        .route("/api/providers", get(controls::providers))
        .route(
            "/api/sessions/{id}/provider",
            get(controls::session_provider).post(controls::switch_provider),
        )
        .route(
            "/api/sessions/{id}/model",
            get(controls::get_session_model).post(controls::set_session_model),
        )
        .route(
            "/api/sessions/{id}/compact",
            post(controls::compact_session),
        )
        .route(
            "/api/sessions/{id}/artifacts",
            get(resources::list_artifacts),
        )
        .route(
            "/api/sessions/{id}/artifacts/{name}",
            get(resources::get_artifact),
        )
        .route("/api/sessions/{id}/files", get(resources::get_files))
        .route(
            "/api/sessions/{id}/mounts",
            get(mounts::list_mounts).post(mounts::add_mount),
        )
        .route(
            "/api/sessions/{id}/mounts/{mount_id}",
            axum::routing::delete(mounts::remove_mount),
        )
        .route(
            "/api/sessions/{id}/mounts/{mount_id}/files",
            get(mounts::get_mount_files),
        )
        .route(
            "/api/sessions/{id}/files/reveal",
            post(resources::reveal_file),
        )
        .route("/api/sessions/{id}/trace", get(trace::get_trace))
        .route("/health", get(stream::health))
        .route("/api", axum::routing::any(api_not_found))
        .route("/api/{*path}", axum::routing::any(api_not_found))
        .layer(axum::extract::DefaultBodyLimit::max(2 * 1024 * 1024));

    standard_routes.merge(attachment_route).with_state(state)
}

async fn api_not_found() -> ApiResponse {
    ApiResponse::err(404, "not found")
}

#[cfg(test)]
pub fn router(state: Arc<ApiState>) -> Router {
    middleware::apply_security_layer(
        api_routes(state),
        Arc::new(middleware::HostGuardConfig::loopback_default()),
    )
}

#[derive(Default, Deserialize)]
pub(super) struct ProjectQuery {
    pub(super) project: Option<String>,
    pub(super) snapshot: Option<bool>,
    pub(super) request_id: Option<String>,
    /// Goal reads ask for the full contract only when a detail view is open.
    #[serde(default)]
    pub(super) full: Option<bool>,
}

pub(super) fn registry_error(error: crate::session::registry::RegistryError) -> ApiResponse {
    use crate::session::registry::RegistryError;
    let code = match &error {
        RegistryError::NotFound(_) => 404,
        RegistryError::Ambiguous(_) | RegistryError::Locked(_) | RegistryError::Busy(_) => 409,
        RegistryError::Capacity(_) => 429,
        RegistryError::Internal(_) => 500,
    };
    ApiResponse::err(code, error.to_string())
}

/// Ceiling for a text read (`/files?raw=true` on a text type, and artifacts).
///
/// The workbench renders at most the first MiB of a document; the extra headroom
/// is for files the agent wrote in one go and for artifact logs.
pub(super) const FILE_TEXT_MAX_BYTES: u64 = 2 * 1024 * 1024;
/// Ceiling for media and unknown binaries: images, SVG, PDF, audio, video.
pub(super) const FILE_BINARY_MAX_BYTES: u64 = 20 * 1024 * 1024;
use resources::resource_text;
use sessions::session_dir_or_err;

#[cfg(feature = "peer")]
pub(crate) fn peer_business(state: Arc<ApiState>) -> Router {
    fn model_options(mut response: ApiResponse) -> ApiResponse {
        if let Some(providers) = response
            .data
            .get_mut("providers")
            .and_then(|v| v.as_array_mut())
        {
            for item in providers {
                if let Some(fields) = item.as_object_mut() {
                    fields.retain(|k, _| {
                        matches!(k.as_str(), "provider" | "model" | "aliases" | "available")
                    });
                }
            }
        }
        response
    }
    Router::new()
        .route(
            "/api/sessions",
            get(sessions::list_sessions).post(crate::peer::create),
        )
        .route("/api/sessions/{id}", get(sessions::get_session))
        .route("/api/sessions/{id}/open", post(sessions::open_session))
        .route("/api/model-options", get(|s|async move{model_options(controls::providers(s).await)}))
        .route(
            "/api/sessions/{id}/model",
            get(|s,id,q|async move{model_options(controls::get_session_model(s,id,q).await)}).post(controls::set_session_model),
        )
        .route(
            "/api/sessions/{id}/provider",
            get(|s,id,q|async move{model_options(controls::session_provider(s,id,q).await)}).post(|s,id,q,b|async move{model_options(controls::switch_provider(s,id,q,b).await)}),
        )
        .route("/api/sessions/{id}/files", get(resources::get_files))
        .route(
            "/api/sessions/{id}/mounts",
            get(mounts::list_mounts).post(mounts::add_mount),
        )
        .route(
            "/api/sessions/{id}/mounts/{mount_id}",
            axum::routing::delete(mounts::remove_mount),
        )
        .route(
            "/api/sessions/{id}/mounts/{mount_id}/files",
            get(mounts::get_mount_files).post(mounts::upload_mount_file).layer(
                axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024),
            ),
        )
        .route("/api/sessions/{id}/plan", get(resources::get_plan))
        .route("/api/sessions/{id}/todo", get(resources::get_todo))
        .route("/api/sessions/{id}/goal", get(goals::get_goal))
        .route(
            "/api/sessions/{id}/artifacts",
            get(resources::list_artifacts),
        )
        .route(
            "/api/sessions/{id}/artifacts/{name}",
            get(resources::get_artifact),
        )
        .route("/api/sessions/{id}/interrupt", post(crate::peer::interrupt))
        .route(
            "/api/sessions/{id}/inputs",
            get(inputs::list_inputs).post(inputs::submit_input),
        )
        .route("/api/sessions/{id}/stream", get(stream::stream_events))
        .route(
            "/api/notifications/stream",
            get(notifications::peer_notifications_stream),
        )
        .route(
            "/api/sessions/{id}/conversation",
            get(stream::conversation_history),
        )
        .route(
            "/api/sessions/{id}/attachments/{attachment}",
            get(inputs::read_attachment),
        )
        .route(
            "/api/sessions/{id}/attachments",
            post(inputs::upload_attachment)
                .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024)),
        )
        .with_state(state)
}
