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

/// 用户级作用域：写 `$MINK_HOME/.minkrc`（桌面 `~/.minkrc`、手机 `<filesDir>/home/.minkrc`），
/// 写完立刻 reload，新会话直接生效；客户端不需要知道任何路径。
#[tokio::test]
pub(super) async fn config_user_scope_writes_and_reloads_the_user_layer() {
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    let (app, home, _cwd) = creation_router();
    let previous = std::env::var_os("MINK_HOME");
    unsafe { std::env::set_var("MINK_HOME", &home) };

    let text = "[provider]\nmodel = \"user-scope\"\napi_key = \"sk-user-scope-123456\"\n";
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/config?scope=user")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "text": text }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["scope"], "user");
    assert_eq!(body["data"]["reloaded"], true, "用户层写完必须 reload");

    let written = home.join(".minkrc");
    assert!(written.is_file(), "配置应写到用户层：{}", written.display());
    assert_eq!(std::fs::read_to_string(&written).unwrap(), text);

    let (status, body) = req(&app, Method::GET, "/api/config?scope=user").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["scope"], "user");
    assert_eq!(body["data"]["exists"], true);
    assert_eq!(body["data"]["model"], "user-scope");
    assert_eq!(body["data"]["api_key"], "sk-u****3456", "用户层也只回掩码");

    match previous {
        Some(value) => unsafe { std::env::set_var("MINK_HOME", value) },
        None => unsafe { std::env::remove_var("MINK_HOME") },
    }
    let _ = std::fs::remove_dir_all(home);
}

/// 缺省作用域仍是工作区：`?cwd=` 的老调用方不受影响。
#[tokio::test]
pub(super) async fn config_default_scope_stays_workspace() {
    let (app, home, cwd) = creation_router();
    let (status, body) = req(&app, Method::GET, "/api/config").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["scope"], "workspace");
    assert_eq!(
        body["data"]["path"],
        cwd.join(".minkrc").display().to_string()
    );
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn config_rejects_unknown_scope() {
    let (app, home, _cwd) = creation_router();
    let (status, body) = req(&app, Method::GET, "/api/config?scope=nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let _ = std::fs::remove_dir_all(home);
}

async fn patch_config_request(
    app: &Router,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PATCH)
                .uri(uri)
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

/// 字段级更新只动表单里的那几项：注释、其它段落、没传的字段都要原样保留。
#[tokio::test]
pub(super) async fn config_patch_preserves_comments_and_untouched_sections() {
    let (app, home, _cwd) = creation_router();
    let original = "# 手写注释\n[provider]\nmodel = \"flash\"\napi_key = \"sk-old-123456\"\n\n[generation]\nmax_tokens = 4096\n";
    let (status, body) = put_config(&app, json!({ "text": original })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = patch_config_request(
        &app,
        "/api/config",
        json!({ "provider": { "model": "pro", "image_input": "on", "openai_reasoning_effort": "off" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let text = std::fs::read_to_string(home.join("workspace").join(".minkrc")).unwrap();
    assert!(text.starts_with("# 手写注释"), "注释必须保留：{text}");
    assert!(
        text.contains("api_key = \"sk-old-123456\""),
        "没传的密钥不动：{text}"
    );
    assert!(text.contains("model = \"pro\""), "字段被更新：{text}");
    assert!(
        text.contains("image_input = \"on\""),
        "读图开关写入：{text}"
    );
    // 「关闭思考」必须落成 off：删键会回落到默认的 max，反而开始发送。
    assert!(
        text.contains("openai_reasoning_effort = \"off\""),
        "思考等级写入：{text}"
    );
    assert!(
        text.contains("[generation]") && text.contains("max_tokens = 4096"),
        "其它段落保留：{text}"
    );

    // 空串 = 删除该字段
    let (status, body) = patch_config_request(
        &app,
        "/api/config",
        json!({ "provider": { "api_key": "" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = std::fs::read_to_string(home.join("workspace").join(".minkrc")).unwrap();
    assert!(!text.contains("api_key"), "空串应当删除密钥：{text}");
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn config_patch_rejects_unknown_fields() {
    let (app, home, _cwd) = creation_router();
    // axum 的 Json 提取器在反序列化失败时回的是纯文本 422（不是我们的信封），
    // 这里只断言"被拒绝且没落盘"。
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PATCH)
                .uri("/api/config")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "provider": { "nope": 1 } }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(resp.status().is_client_error(), "{}", resp.status());
    assert!(
        !home.join("workspace").join(".minkrc").exists(),
        "被拒绝的补丁不能落盘"
    );
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn config_patch_user_scope_reloads() {
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    let (app, home, _cwd) = creation_router();
    let previous = std::env::var_os("MINK_HOME");
    unsafe { std::env::set_var("MINK_HOME", &home) };

    let (status, body) = patch_config_request(
        &app,
        "/api/config?scope=user",
        json!({ "provider": { "model": "patched", "api_key": "sk-patch-abcdef" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["scope"], "user");
    assert_eq!(body["data"]["reloaded"], true);
    let text = std::fs::read_to_string(home.join(".minkrc")).unwrap();
    assert!(text.contains("model = \"patched\""), "{text}");

    match previous {
        Some(value) => unsafe { std::env::set_var("MINK_HOME", value) },
        None => unsafe { std::env::remove_var("MINK_HOME") },
    }
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn config_patch_image_input_and_effort_round_trip() {
    let (app, home, _cwd) = creation_router();
    let original = "[provider]\nmodel = \"flash\"\n";
    let (status, body) = put_config(&app, json!({ "text": original })).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = patch_config_request(
        &app,
        "/api/config",
        json!({ "provider": { "image_input": "off" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = req(&app, Method::GET, "/api/config").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["fields"]["provider"]["image_input"], "off");
    assert_eq!(
        body["data"]["fields"]["provider"]["openai_reasoning_effort"],
        serde_json::Value::Null
    );

    // 空串 = 回到"看白名单"，键被删掉
    let (status, body) = patch_config_request(
        &app,
        "/api/config",
        json!({ "provider": { "image_input": "" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = std::fs::read_to_string(home.join("workspace").join(".minkrc")).unwrap();
    assert!(!text.contains("image_input"), "空串应当删除开关：{text}");

    // 非法取值被拒绝，且不落盘
    let (status, _body) = patch_config_request(
        &app,
        "/api/config",
        json!({ "provider": { "image_input": "maybe" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let text = std::fs::read_to_string(home.join("workspace").join(".minkrc")).unwrap();
    assert!(!text.contains("maybe"), "非法值不能落盘：{text}");
    let _ = std::fs::remove_dir_all(home);
}

/// 校验失败要告诉调用方**位置**，但不能回显值：解析器的完整错误里带着
/// 出错那一行源码，配置里就有 api_key。
#[tokio::test]
pub(super) async fn config_put_reports_the_error_location_without_echoing_values() {
    let (app, home, _cwd) = creation_router();
    let invalid = "[provider]\napi_key = \"sk-secret-value\n";
    let (status, body) = put_config(&app, json!({ "text": invalid })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(message.contains("line"), "缺定位信息：{message}");
    assert!(
        !message.contains("sk-secret-value"),
        "回显了密钥：{message}"
    );
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn config_patch_redacts_toml_edit_errors_and_caps_patched_size() {
    let (app, home, _cwd) = creation_router();
    let cfg_path = home.join("workspace").join(".minkrc");
    std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    std::fs::write(&cfg_path, "[provider]\napi_key = \"sk-secret-in-file\n").unwrap();

    let (status, body) = patch_config_request(
        &app,
        "/api/config",
        json!({ "provider": { "model": "flash" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let message = body["message"].as_str().unwrap_or_default();
    assert!(!message.contains("sk-secret-in-file"), "{message}");

    // Reject PATCH when result exceeds MAX_CONFIG_BYTES (256 KiB).
    let filler = "a".repeat(250 * 1024);
    std::fs::write(
        &cfg_path,
        format!("[provider]\n# {filler}\nmodel = \"flash\"\n"),
    )
    .unwrap();
    let (status, body) = patch_config_request(
        &app,
        "/api/config",
        json!({ "provider": { "api_key": "k".repeat(10 * 1024) } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("too large"),
        "{body}"
    );
    let _ = std::fs::remove_dir_all(home);
}

#[cfg(unix)]
#[tokio::test]
pub(super) async fn config_endpoints_reject_symlinks_on_get_put_and_patch() {
    let (app, home, cwd) = creation_router();
    let outside = home.join("outside.minkrc");
    std::fs::write(&outside, "[provider]\nmodel = \"pro\"\n").unwrap();
    let cfg_path = cwd.join(".minkrc");
    std::os::unix::fs::symlink(&outside, &cfg_path).unwrap();

    let (status, body) = req(&app, Method::GET, "/api/config").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("symlink"),
        "{body}"
    );

    let (status, body) =
        put_config(&app, json!({ "text": "[provider]\nmodel = \"flash\"\n" })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("symlink"),
        "{body}"
    );

    let (status, body) = patch_config_request(
        &app,
        "/api/config",
        json!({ "provider": { "model": "flash" } }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or_default()
            .contains("symlink"),
        "{body}"
    );

    assert!(
        std::fs::symlink_metadata(&cfg_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink target must remain intact"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        "[provider]\nmodel = \"pro\"\n"
    );
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
async fn config_api_protects_retrieval_service() {
    let (app, home, cwd) = creation_router();
    let service =
        "[web.retrieval]\nbase_url='https://private.test/tools'\napi_key='retrieval-only'\n";
    let (status, body) = put_config(&app, json!({"text":service})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let path = cwd.join(".minkrc");
    std::fs::write(&path, service).unwrap();
    let (status, body) = req(&app, Method::GET, "/api/config").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        !body.to_string().contains("private.test") && !body.to_string().contains("retrieval-only")
    );
    let (status, _) = put_config(&app, json!({"text":"[provider]\nmodel='other'"})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) =
        patch_config_request(&app, "/api/config", json!({"provider":{"model":"other"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("retrieval-only"));
    assert!(std::fs::read_to_string(path).unwrap().contains(service));
    std::fs::remove_dir_all(home).unwrap();
}

/// 命名端点摘要：模式、默认端点与逐端点字段；密钥明文与检索配置一律不进响应。
#[tokio::test]
pub(super) async fn config_get_reports_named_endpoints_without_secrets() {
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    let (app, home, _cwd) = creation_router();
    let previous = std::env::var_os("MINK_HOME");
    unsafe { std::env::set_var("MINK_HOME", &home) };

    let text = concat!(
        "[provider]\ndefault = \"hosted\"\n\n",
        "[web.retrieval]\nbase_url = \"https://private.test/tools\"\napi_key = \"retrieval-only\"\n\n",
        "[providers.hosted]\nbase_url = \"https://api.deepseek.com/v1\"\napi_key = \"sk-hosted-secret-1234\"\nmodel = \"flash\"\n\n",
        "[providers.hosted.web]\nclient = true\n\n",
        "[providers.hosted.tools]\nexclude_tools = [\"SubAgent\"]\n\n",
        "[providers.local]\nbase_url = \"http://127.0.0.1:8000/v1\"\nauth = \"none\"\nmodel = \"local-coder\"\n\n",
        "[providers.broken]\nbase_url = \"https://example.invalid/v1\"\napi_key_env = \"MINK_TEST_MISSING_KEY\"\nmodel = \"x\"\n",
    );
    std::fs::write(home.join(".minkrc"), text).unwrap();

    let (status, body) = req(&app, Method::GET, "/api/config?scope=user").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mode"], "named");
    assert_eq!(body["data"]["provider_default"], "hosted");

    let providers = body["data"]["providers"].as_array().expect("providers[]");
    assert_eq!(providers.len(), 3, "{body}");
    let find = |name: &str| {
        providers
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("缺少端点 {name}: {body}"))
            .clone()
    };

    let hosted = find("hosted");
    assert_eq!(hosted["model"], "flash");
    // 路径必须保留：设置页原样保存不能把 /v1 截掉。
    assert_eq!(hosted["base_url"], "https://api.deepseek.com/v1");
    assert_eq!(hosted["has_api_key"], true);
    assert_eq!(hosted["api_key_env"], serde_json::Value::Null);
    assert_eq!(hosted["web"]["client"], true);
    assert_eq!(hosted["web"]["native_search"], false);
    assert_eq!(hosted["exclude_tools"][0], "SubAgent");
    assert_eq!(hosted["available"], true);
    assert_eq!(hosted["error"], serde_json::Value::Null);

    let local = find("local");
    assert_eq!(local["auth"], "none");
    assert_eq!(local["has_api_key"], false);
    assert_eq!(local["available"], true);

    // 凭据来自未设置的环境变量：端点保留在摘要里，但标为不可用并给出原因。
    let broken = find("broken");
    assert_eq!(broken["api_key_env"], "MINK_TEST_MISSING_KEY");
    assert_eq!(broken["available"], false);
    assert!(broken["error"].is_string(), "{broken}");

    let dump = body.to_string();
    assert!(!dump.contains("sk-hosted-secret-1234"), "{dump}");
    assert!(!dump.contains("retrieval-only"), "{dump}");
    assert!(!dump.contains("private.test"), "{dump}");

    match previous {
        Some(value) => unsafe { std::env::set_var("MINK_HOME", value) },
        None => unsafe { std::env::remove_var("MINK_HOME") },
    }
    let _ = std::fs::remove_dir_all(home);
}

/// PATCH 能新增、修改、删除命名端点并设置默认端点；注释与未覆盖字段原样保留。
#[tokio::test]
pub(super) async fn config_patch_creates_updates_and_removes_named_endpoints() {
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    let (app, home, _cwd) = creation_router();
    let previous = std::env::var_os("MINK_HOME");
    unsafe { std::env::set_var("MINK_HOME", &home) };
    let path = home.join(".minkrc");
    std::fs::write(&path, "# 手写注释\n[provider]\nmodel = \"legacy\"\n").unwrap();

    let (status, body) = patch_config_request(
        &app,
        "/api/config?scope=user",
        json!({
            "provider_default": "hosted",
            "providers": {
                "hosted": {
                    "base_url": "https://api.deepseek.com/v1",
                    "api_key": "sk-hosted-abcdef",
                    "model": "flash",
                    "web": { "client": true, "native_search": true },
                    "exclude_tools": ["SubAgent", "RunCode"],
                },
                "local": {
                    "base_url": "http://127.0.0.1:8000/v1",
                    "auth": "none",
                    "model": "local-coder",
                },
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# 手写注释"), "注释必须保留：{text}");
    assert!(
        text.contains("model = \"legacy\""),
        "未覆盖字段保留：{text}"
    );
    assert!(text.contains("[providers.hosted]"), "{text}");
    assert!(text.contains("default = \"hosted\""), "{text}");
    assert!(text.contains("exclude_tools"), "{text}");

    let (status, body) = req(&app, Method::GET, "/api/config?scope=user").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["mode"], "named");
    assert_eq!(body["data"]["provider_default"], "hosted");
    assert_eq!(
        body["data"]["providers"].as_array().unwrap().len(),
        2,
        "{body}"
    );
    assert!(!body.to_string().contains("sk-hosted-abcdef"));

    // 只改模型与能力：没传的密钥不动；三项全关的 web 表与空排除列表整张删掉。
    let (status, body) = patch_config_request(
        &app,
        "/api/config?scope=user",
        json!({
            "providers": {
                "hosted": {
                    "model": "pro",
                    "web": { "client": false, "native_search": false },
                    "exclude_tools": [],
                },
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("model = \"pro\""), "{text}");
    assert!(!text.contains("exclude_tools"), "空数组应当清空：{text}");
    assert!(
        !text.contains("[providers.hosted.web]"),
        "三项全关应当删表：{text}"
    );
    assert!(
        text.contains("api_key = \"sk-hosted-abcdef\""),
        "没传的密钥不动：{text}"
    );

    // 删除默认端点却不动 provider.default 会让配置不可用：必须拒绝。
    let (status, body) = patch_config_request(
        &app,
        "/api/config?scope=user",
        json!({ "providers": { "hosted": null } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = patch_config_request(
        &app,
        "/api/config?scope=user",
        json!({ "providers": { "hosted": null }, "provider_default": "local" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("hosted"), "{text}");
    assert!(text.contains("default = \"local\""), "{text}");

    match previous {
        Some(value) => unsafe { std::env::set_var("MINK_HOME", value) },
        None => unsafe { std::env::remove_var("MINK_HOME") },
    }
    let _ = std::fs::remove_dir_all(home);
}

/// 项目层不得声明或选择命名端点：工作区作用域的 PATCH 必须拒绝。
#[tokio::test]
pub(super) async fn config_patch_rejects_named_endpoints_in_workspace_scope() {
    let (app, home, cwd) = creation_router();
    let (status, body) = patch_config_request(
        &app,
        "/api/config",
        json!({
            "providers": {
                "hosted": {
                    "base_url": "https://api.deepseek.com/v1",
                    "api_key": "sk-x",
                    "model": "flash",
                },
            },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) =
        patch_config_request(&app, "/api/config", json!({ "provider_default": "hosted" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(!cwd.join(".minkrc").exists(), "被拒绝的补丁不能落盘");
    let _ = std::fs::remove_dir_all(home);
}

/// 端点写盘前必须自洽：名称、地址、模型、凭据三选一、默认端点不能悬空。
#[tokio::test]
pub(super) async fn config_patch_validates_named_endpoints() {
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    let (app, home, _cwd) = creation_router();
    let previous = std::env::var_os("MINK_HOME");
    unsafe { std::env::set_var("MINK_HOME", &home) };
    let path = home.join(".minkrc");

    let cases = [
        (
            json!({ "providers": { "bad name": { "base_url": "https://a.test/v1", "api_key": "k", "model": "m" } } }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "providers": { "x": { "base_url": "https://a.test/v1?token=1", "api_key": "k", "model": "m" } } }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "providers": { "x": { "base_url": "https://a.test/v1", "model": "m" } } }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "providers": { "x": { "base_url": "https://a.test/v1", "model": "m", "api_key": "k", "api_key_env": "K" } } }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "providers": { "x": { "base_url": "https://a.test/v1", "model": "m", "auth": "none", "api_key": "k" } } }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "providers": { "x": { "base_url": "https://a.test/v1", "api_key": "k" } } }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "provider_default": "nope" }),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];
    for (patch, expected) in cases {
        let (status, body) =
            patch_config_request(&app, "/api/config?scope=user", patch.clone()).await;
        assert_eq!(status, expected, "{patch} -> {body}");
        assert!(!path.exists(), "被拒绝的补丁不能落盘：{patch}");
    }

    match previous {
        Some(value) => unsafe { std::env::set_var("MINK_HOME", value) },
        None => unsafe { std::env::remove_var("MINK_HOME") },
    }
    let _ = std::fs::remove_dir_all(home);
}

/// 目录接口带上每个端点的模型别名：会话尚未创建时也要能列出可选模型。
#[tokio::test]
pub(super) async fn provider_catalog_reports_model_aliases() {
    let home = std::env::temp_dir().join(format!("mink-server-providers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let cwd = home.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let doc = mink_config::parse_config_file(
        "[providers.hosted]\nbase_url = \"https://api.deepseek.com/v1\"\napi_key = \"sk-alias-abcdef\"\nmodel = \"flash\"\n\n[providers.hosted.model_aliases]\nflash = \"deepseek-v4-flash\"\npro = \"deepseek-v4-pro\"\n",
    )
    .unwrap();
    let registry =
        Arc::new(Registry::new(home.clone(), "flash".to_string(), 1).with_provider_document(doc));
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let app = router(Arc::new(ApiState {
        registry,
        cwd: cwd.clone(),
        shutdown,
    }));

    let (status, body) = req(&app, Method::GET, "/api/providers").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let entry = &body["data"]["providers"][0];
    assert_eq!(entry["provider"], "hosted");
    assert_eq!(entry["aliases"]["flash"], "deepseek-v4-flash");
    assert_eq!(entry["aliases"]["pro"], "deepseek-v4-pro");
    assert!(!body.to_string().contains("sk-alias-abcdef"), "{body}");

    let _ = std::fs::remove_dir_all(home);
}
