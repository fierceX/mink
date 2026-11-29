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
