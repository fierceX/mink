//! Session dynamic mount management & file proxy REST handlers
//! (`/api/sessions/{id}/mounts*`).

use super::*;
use axum::body::Bytes;

#[derive(Deserialize)]
#[cfg_attr(not(feature = "peer"), allow(dead_code))]
pub(super) struct AddMountReq {
    peer_id: String,
    share_id: String,
    #[serde(default)]
    alias: Option<String>,
}

#[derive(Deserialize)]
#[cfg_attr(not(feature = "peer"), allow(dead_code))]
pub(super) struct MountFilesQuery {
    project: Option<String>,
    path: Option<String>,
    #[serde(default)]
    raw: bool,
    #[serde(default)]
    download: bool,
}

#[derive(Deserialize)]
#[cfg_attr(not(feature = "peer"), allow(dead_code))]
pub(super) struct MountUploadQuery {
    project: Option<String>,
    name: String,
}

/// `GET /api/sessions/{id}/mounts`
pub(super) async fn list_mounts(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    match state
        .registry
        .list_mounts(&id, query.project.as_deref())
        .await
    {
        Ok(mounts) => {
            let summaries: Vec<_> = mounts.iter().map(|m| m.summary()).collect();
            ApiResponse::ok(json!({ "mounts": summaries }))
        }
        Err(error) => registry_error(error),
    }
}

/// `POST /api/sessions/{id}/mounts`
pub(super) async fn add_mount(
    State(state): State<Arc<ApiState>>,
    AxumPath(id): AxumPath<String>,
    Query(query): Query<ProjectQuery>,
    Json(req): Json<AddMountReq>,
) -> ApiResponse {
    let dir = match session_dir_or_err(&state, &id, query.project.as_deref()).await {
        Ok(dir) => dir,
        Err(resp) => return resp,
    };
    if crate::session::execution_target::read_execution_target(&dir)
        .ok()
        .flatten()
        .is_some()
    {
        return ApiResponse::err(400, "远端单目标会话不支持再叠加动态挂载目录");
    }

    #[cfg(feature = "peer")]
    {
        let Some(hub) = state.registry.peer_hub() else {
            return ApiResponse::err(400, "peer subsystem is not initialized");
        };
        let peer_id = req.peer_id.trim().to_owned();
        let share_id = req.share_id.trim().to_owned();
        if peer_id.is_empty() || share_id.is_empty() {
            return ApiResponse::err(400, "peer_id and share_id are required");
        }
        let settings = hub.settings().await;
        let Some(peer_rec) = settings.peers.get(&peer_id) else {
            return ApiResponse::err(403, "目标设备未与当前服务端配对");
        };
        let peer_alias = peer_rec.alias.clone();

        let remote = match crate::peer::exec_dispatcher::list_remote_workspaces(hub, &peer_id).await
        {
            Ok(r) => r,
            Err(err) => {
                let (code, msg) = err.status_and_message();
                return ApiResponse::err(code, msg);
            }
        };
        let Some(ws) = remote.workspaces.into_iter().find(|w| w.id == share_id) else {
            return ApiResponse::err(403, "目标设备未向本机开放该共享目录或目录不可用");
        };

        let input = crate::session::mounts::UpsertMountInput {
            peer_id,
            peer_alias,
            share_id,
            share_label: ws.label,
            remote_path: ws.path,
            os: remote.os,
            arch: remote.arch,
            read_only: ws.read_only,
            allow_shell: !ws.read_only && ws.allow_shell,
            alias: req.alias,
        };
        match state
            .registry
            .upsert_mount(&id, query.project.as_deref(), input)
            .await
        {
            Ok(mount) => {
                let all = state
                    .registry
                    .list_mounts(&id, query.project.as_deref())
                    .await
                    .unwrap_or_else(|_| vec![mount.clone()]);
                let summaries: Vec<_> = all.iter().map(|m| m.summary()).collect();
                ApiResponse::ok(json!({
                    "mount": mount.summary(),
                    "mounts": summaries,
                }))
            }
            Err(crate::session::registry::RegistryError::Internal(err)) => {
                ApiResponse::err(400, err.to_string())
            }
            Err(err) => registry_error(err),
        }
    }
    #[cfg(not(feature = "peer"))]
    {
        let _ = req;
        ApiResponse::err(400, "session mounts require the 'peer' feature")
    }
}

/// `DELETE /api/sessions/{id}/mounts/{mount_id}`
pub(super) async fn remove_mount(
    State(state): State<Arc<ApiState>>,
    AxumPath((id, mount_id)): AxumPath<(String, String)>,
    Query(query): Query<ProjectQuery>,
) -> ApiResponse {
    match state
        .registry
        .remove_mount(&id, query.project.as_deref(), &mount_id)
        .await
    {
        Ok(Some(_removed)) => {
            let remaining = state
                .registry
                .list_mounts(&id, query.project.as_deref())
                .await
                .unwrap_or_default();
            let summaries: Vec<_> = remaining.iter().map(|m| m.summary()).collect();
            ApiResponse::ok(json!({
                "removed": true,
                "mount_id": mount_id,
                "mounts": summaries,
            }))
        }
        Ok(None) => ApiResponse::err(404, "mount not found"),
        Err(error) => registry_error(error),
    }
}

/// `GET /api/sessions/{id}/mounts/{mount_id}/files`
pub(super) async fn get_mount_files(
    State(state): State<Arc<ApiState>>,
    AxumPath((id, mount_id)): AxumPath<(String, String)>,
    Query(query): Query<MountFilesQuery>,
) -> Response {
    let mount = match state
        .registry
        .get_mount(&id, query.project.as_deref(), &mount_id)
        .await
    {
        Ok(Some(m)) => m,
        Ok(None) => return ApiResponse::err(404, "mount not found").into_response(),
        Err(error) => return registry_error(error).into_response(),
    };
    #[cfg(feature = "peer")]
    {
        let Some(hub) = state.registry.peer_hub() else {
            return ApiResponse::err(503, "peer hub unavailable").into_response();
        };
        crate::peer::exec_dispatcher::proxy_exec_get_files(
            hub,
            &mount.peer_id,
            &mount.share_id,
            query.path.as_deref().unwrap_or_default(),
            query.raw,
            query.download,
        )
        .await
    }
    #[cfg(not(feature = "peer"))]
    {
        let _ = mount;
        ApiResponse::err(400, "session mounts require the 'peer' feature").into_response()
    }
}

/// `POST /api/sessions/{id}/mounts/{mount_id}/files`
pub(super) async fn upload_mount_file(
    State(state): State<Arc<ApiState>>,
    AxumPath((id, mount_id)): AxumPath<(String, String)>,
    Query(query): Query<MountUploadQuery>,
    bytes: Bytes,
) -> ApiResponse {
    let mount = match state
        .registry
        .get_mount(&id, query.project.as_deref(), &mount_id)
        .await
    {
        Ok(Some(m)) => m,
        Ok(None) => return ApiResponse::err(404, "mount not found"),
        Err(error) => return registry_error(error),
    };
    if mount.read_only {
        return ApiResponse::err(403, "该挂载目录为只读模式，禁止上传文件");
    }
    #[cfg(feature = "peer")]
    {
        let Some(hub) = state.registry.peer_hub() else {
            return ApiResponse::err(503, "peer hub unavailable");
        };
        crate::peer::exec_dispatcher::proxy_exec_upload_file(
            hub,
            &mount.peer_id,
            &mount.share_id,
            &query.name,
            bytes,
        )
        .await
    }
    #[cfg(not(feature = "peer"))]
    {
        let _ = (mount, bytes);
        ApiResponse::err(400, "session mounts require the 'peer' feature")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::mounts::UpsertMountInput;
    use axum::body::Body;
    use axum::http::{Method, Request};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    #[tokio::test]
    async fn session_mounts_routes_list_delete_and_peer_boot_guard() -> anyhow::Result<()> {
        let base = tempfile::tempdir()?;
        let cwd = base.path().join("project");
        std::fs::create_dir_all(&cwd)?;
        let registry = Arc::new(Registry::new(
            base.path().to_path_buf(),
            "test-model".to_owned(),
            2,
        ));
        let summary = registry.create("mount-api-test", &cwd).await?;
        let state = Arc::new(ApiState {
            registry: registry.clone(),
            cwd: cwd.clone(),
            shutdown: tokio::sync::watch::channel(false).0,
        });

        let inserted = registry
            .upsert_mount(
                &summary.id,
                Some(&summary.project_key),
                UpsertMountInput {
                    peer_id: "e".repeat(64),
                    peer_alias: "Laptop".into(),
                    share_id: "ws_demo".into(),
                    share_label: "mink".into(),
                    remote_path: "/Users/dev/mink".into(),
                    os: "macos".into(),
                    arch: "aarch64".into(),
                    read_only: true,
                    allow_shell: false,
                    alias: Some("mac-mink".into()),
                },
            )
            .await?;

        let app = api_routes(state.clone());

        // GET /api/sessions/{id}/mounts returns the mount.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!(
                        "/api/sessions/{}/mounts?project={}",
                        summary.id, summary.project_key
                    ))
                    .body(Body::empty())?,
            )
            .await?;
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value =
            serde_json::from_slice(&resp.into_body().collect().await?.to_bytes())?;
        assert_eq!(body["data"]["mounts"].as_array().unwrap().len(), 1);
        assert_eq!(body["data"]["mounts"][0]["alias"], "mac-mink");

        // Read-only mount rejects upload with 403.
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!(
                        "/api/sessions/{}/mounts/{}/files?project={}&name=test.txt",
                        summary.id, inserted.mount_id, summary.project_key
                    ))
                    .body(Body::from("blocked"))?,
            )
            .await?;
        assert_eq!(resp.status(), 403);

        // Peer business DELETE without x-mink-boot is rejected with 409 stale boot;
        // with x-mink-boot succeeds and empties the mount list.
        #[cfg(feature = "peer")]
        {
            let peer_app = crate::peer::business(state.clone(), "boot-xyz".to_owned());
            let resp = peer_app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::DELETE)
                        .uri(format!(
                            "/api/sessions/{}/mounts/{}?project={}",
                            summary.id, inserted.mount_id, summary.project_key
                        ))
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(resp.status(), 409);

            let resp = peer_app
                .oneshot(
                    Request::builder()
                        .method(Method::DELETE)
                        .uri(format!(
                            "/api/sessions/{}/mounts/{}?project={}",
                            summary.id, inserted.mount_id, summary.project_key
                        ))
                        .header("x-mink-boot", "boot-xyz")
                        .body(Body::empty())?,
                )
                .await?;
            assert_eq!(resp.status(), 200);
            assert!(
                registry
                    .list_mounts(&summary.id, Some(&summary.project_key))
                    .await?
                    .is_empty()
            );
        }
        Ok(())
    }
}
