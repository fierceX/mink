use super::*;

async fn put_config(app: &Router, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/config")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
pub(super) async fn config_reads_empty_workspace_without_error() {
    let (app, home, _cwd) = creation_router();
    let (status, body) = req(&app, Method::GET, "/api/config").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["exists"], false);
    assert!(body["data"]["parse_error"].is_null());
    assert_eq!(body["data"]["bytes"], 0);
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn config_put_persists_and_masks_the_api_key() {
    let (app, home, cwd) = creation_router();
    let text = "[provider]\nmodel = \"flash\"\napi_key = \"sk-1234567890abcdef\"\nbase_url = \"https://api.deepseek.com/v1\"\n";
    let (status, body) = put_config(&app, json!({ "text": text })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["bytes"], text.len());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(cwd.join(".minkrc"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
    let written = std::fs::read_to_string(cwd.join(".minkrc")).unwrap();
    assert_eq!(written, text, "写入内容必须与提交的一致");

    let (status, body) = req(&app, Method::GET, "/api/config").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["exists"], true);
    assert_eq!(body["data"]["model"], "flash");
    assert_eq!(body["data"]["base_url"], "https://api.deepseek.com/v1");
    // 明文密钥不得回显。
    let echoed = body["data"]["api_key"].as_str().unwrap_or_default();
    assert_eq!(echoed, "sk-1****cdef");
    assert!(!body.to_string().contains("sk-1234567890abcdef"));
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn config_put_rejects_invalid_toml_and_keeps_the_existing_file() {
    let (app, home, cwd) = creation_router();
    let good = "[provider]\nmodel = \"flash\"\n";
    let (status, _) = put_config(&app, json!({ "text": good })).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = put_config(&app, json!({ "text": "this is not toml [" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    let still = std::fs::read_to_string(cwd.join(".minkrc")).unwrap();
    assert_eq!(still, good, "校验失败不得覆盖既有配置");
    assert!(!cwd.join(".minkrc.staged").exists(), "临时文件必须清理");
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn config_scopes_to_selected_workspace_and_redacts_invalid_input() {
    let (app, home, cwd) = creation_router();
    let project = home.join("another");
    std::fs::create_dir(&project).unwrap();
    let uri = format!(
        "/api/config?cwd={}",
        urlencoding_simple(project.to_str().unwrap())
    );
    let text = "[provider]\nmodel='other'\n";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(&uri)
                .header("content-type", "application/json")
                .body(Body::from(json!({"text": text}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(!cwd.join(".minkrc").exists());
    assert_eq!(
        std::fs::read_to_string(project.join(".minkrc")).unwrap(),
        text
    );
    assert_eq!(
        req(&app, Method::GET, &uri).await.1["data"]["model"],
        "other"
    );

    let invalid = "[provider]\napi_key='test-private-value";
    std::fs::write(cwd.join(".minkrc"), invalid).unwrap();
    let read = req(&app, Method::GET, "/api/config").await.1;
    assert!(read["data"]["parse_error"].is_string());
    assert!(!read.to_string().contains("test-private-value"));
    let (status, response) = put_config(&app, json!({"text": invalid})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!response.to_string().contains("test-private-value"));
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn workspace_file_preview_denies_config_and_upload_preserves_existing_files() {
    let (app, home, id) = open_goal_router().await;
    let cwd = home.join("workspace");
    std::fs::write(cwd.join(".minkrc"), "[provider]\napi_key='test-only'").unwrap();
    let files = format!("/api/sessions/{id}/files");
    let (status, _) = req(&app, Method::GET, &format!("{files}?path=.minkrc&raw=true")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let upload = format!("{files}?name=notes.txt");
    assert_eq!(post_raw(&app, &upload, "first").await.0, StatusCode::OK);
    assert_eq!(
        post_raw(&app, &upload, "second").await.0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("notes.txt")).unwrap(),
        "first"
    );
    let _ = req(&app, Method::POST, &format!("/api/sessions/{id}/close")).await;
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn concurrent_config_saves_publish_complete_private_files() {
    let (app, home, cwd) = creation_router();
    let texts: Vec<_> = (1..=12)
        .map(|i| format!("[provider]\nmodel='{}'\n", "x".repeat(i * 2039)))
        .collect();
    let responses = futures::future::join_all(
        texts
            .iter()
            .map(|text| put_config(&app, json!({"text": text}))),
    )
    .await;
    for (status, body) in responses {
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    assert!(texts.contains(&std::fs::read_to_string(cwd.join(".minkrc")).unwrap()));
    assert_eq!(std::fs::read_dir(cwd).unwrap().count(), 1);
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
pub(super) async fn config_put_creates_a_missing_workspace_directory() {
    let (app, home, _cwd) = creation_router();
    let fresh = home.join("not-yet-created");
    assert!(!fresh.exists(), "用例前提：目录尚不存在");
    let uri = format!(
        "/api/config?cwd={}",
        urlencoding_simple(&fresh.display().to_string())
    );
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "text": "[provider]\nmodel = \"flash\"\n" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(fresh.join(".minkrc").is_file(), "配置应写入新工作区");
    let _ = std::fs::remove_dir_all(home);
}
