use super::super::controls::control_error;
use super::*;

#[test]
pub(super) fn control_error_uses_runtime_error_variants() {
    assert_eq!(
        control_error(&mink::runtime::RuntimeError::ExternallyControlled { owner: "goal" }),
        "当前目标执行中，先暂停目标再操作"
    );
    assert_eq!(
        control_error(&mink::runtime::RuntimeError::Busy {
            active_turn_id: mink::runtime::TurnId::new("turn-1"),
        }),
        "本轮尚未结束，请稍后重试"
    );
}

#[tokio::test]
pub(super) async fn workspace_checks_are_read_only_and_creation_is_explicit() {
    let (app, home, cwd) = creation_router();
    let uri = format!(
        "/api/workspace?path={}",
        urlencoding_simple(&cwd.display().to_string())
    );
    let (status, body) = req(&app, Method::GET, &uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["name"], "workspace");
    assert!(
        body["data"]["project_key"]
            .as_str()
            .is_some_and(|key| !key.is_empty())
    );

    let missing = home.join("missing/nested");
    let uri = format!(
        "/api/workspace?path={}",
        urlencoding_simple(&missing.display().to_string())
    );
    let (status, body) = req(&app, Method::GET, &uri).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(!missing.exists());
    let (status, body) = req(&app, Method::POST, &uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(missing.is_dir());
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn first_prompt_is_bounded_before_creation_and_in_the_session_list() {
    let (app, home, cwd) = creation_router();
    let too_long = "x".repeat(128 * 1024 + 1);
    let (status, body) = post_json(
        &app,
        "/api/sessions",
        serde_json::json!({
            "cwd": cwd.display().to_string(),
            "draft_id": "draft-too-long",
            "first_prompt": too_long,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (_, listed) = req(&app, Method::GET, "/api/sessions").await;
    assert!(listed["data"].as_array().unwrap().is_empty(), "{listed}");

    let (status, created) = post_json(
        &app,
        "/api/sessions",
        serde_json::json!({
            "cwd": cwd.display().to_string(),
            "draft_id": "draft-long-list",
            "first_prompt": "y".repeat(600),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    let (_, listed) = req(&app, Method::GET, "/api/sessions").await;
    let prompt = listed["data"][0]["first_prompt"].as_str().unwrap();
    assert!(prompt.ends_with('…'), "{prompt}");
    assert!(prompt.len() <= 512 + '…'.len_utf8(), "{prompt}");
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
pub(super) async fn conversation_pagination_and_seq() {
    let app = test_router();
    // tail：返回最后 2 行，注入行号 seq
    let (s, body) = req(
        &app,
        Method::GET,
        "/api/sessions/test-session/conversation?limit=2&tail=true",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let rows = body["data"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["seq"], serde_json::json!(2));
    assert_eq!(rows[1]["content"], serde_json::json!("three"));
    // before_seq：取 seq 之前的行
    let (_, body) = req(
        &app,
        Method::GET,
        "/api/sessions/test-session/conversation?limit=1&before_seq=3",
    )
    .await;
    let rows = body["data"].as_array().unwrap();
    assert_eq!(rows[0]["seq"], serde_json::json!(2));
    // 不存在的会话 → 404
    let (s, _) = req(&app, Method::GET, "/api/sessions/nope/conversation").await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
pub(super) async fn files_path_escape_rejected() {
    let app = test_router();
    let (s, body) = req(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=../../../etc",
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(body["message"].as_str().unwrap_or("").contains("escape"));
}

#[tokio::test]
pub(super) async fn files_raw_serves_bytes_without_executing_them() {
    let (app, sess) = test_router_with_session_dir();
    std::fs::write(sess.join("a.txt"), "hello").unwrap();
    std::fs::write(sess.join("page.html"), "<script>alert(1)</script>").unwrap();
    std::fs::write(
        sess.join("logo.svg"),
        "<svg xmlns='http://www.w3.org/2000/svg'/>",
    )
    .unwrap();
    std::fs::write(sess.join("shot.png"), [0x89, b'P', b'N', b'G', 0xff]).unwrap();
    std::fs::write(sess.join("clip.mp4"), [0, 0, 0, 0x18]).unwrap();
    std::fs::write(sess.join("report.pdf"), b"%PDF-1.7\n").unwrap();
    std::fs::write(sess.join("book.docx"), [0x50, 0x4b, 0x03, 0x04]).unwrap();

    // A text file is served as text, verbatim, and never marked executable.
    let (status, headers, body) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=a.txt&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, b"hello");
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap_or_default()
            .starts_with("inline; filename=\"a.txt\""),
        "{:?}",
        headers["content-disposition"]
    );
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["cache-control"], "no-store");

    // HTML and SVG keep their own type but must not run script in our origin.
    let (status, headers, _) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=page.html&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    let (status, headers, _) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=logo.svg&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "image/svg+xml");
    assert_eq!(headers["content-security-policy"], "sandbox");

    for (name, kind) in [
        ("shot.png", "image/png"),
        ("clip.mp4", "video/mp4"),
        ("report.pdf", "application/pdf"),
    ] {
        let (status, headers, body) = req_raw(
            &app,
            Method::GET,
            &format!("/api/sessions/test-session/files?path={name}&raw=true"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(headers["content-type"], kind, "{name}");
        assert!(
            headers["content-disposition"]
                .to_str()
                .unwrap_or_default()
                .starts_with("inline"),
            "{name}"
        );
        assert!(!body.is_empty(), "{name}");
    }

    // An unknown binary downloads rather than rendering in place.
    let (status, headers, body) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=book.docx&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/octet-stream");
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap_or_default()
            .starts_with("attachment; filename=\"book.docx\""),
        "{:?}",
        headers["content-disposition"]
    );
    assert_eq!(body, [0x50, 0x4b, 0x03, 0x04]);

    // `download=true` forces the attachment form for anything.
    let (status, headers, _) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=a.txt&raw=true&download=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap_or_default()
            .starts_with("attachment; filename=\"a.txt\""),
        "{:?}",
        headers["content-disposition"]
    );

    // A directory listing carries the size the panel labels entries with.
    let (status, body) = req(&app, Method::GET, "/api/sessions/test-session/files?path=").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["data"]["items"].as_array().unwrap();
    let text = items
        .iter()
        .find(|item| item["name"] == "a.txt")
        .expect("a.txt listed");
    assert_eq!(text["size"], serde_json::json!(5));
    let dir = items
        .iter()
        .find(|item| item["name"] == "artifacts")
        .expect("artifacts listed");
    assert_eq!(dir["dir"], serde_json::json!(true));
    assert_eq!(dir["size"], serde_json::Value::Null);

    // A file whose name is its type carries no extension at all.
    std::fs::write(sess.join(".gitignore"), "target/\n").unwrap();
    let (status, headers, body) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=.gitignore&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "text/plain; charset=utf-8");
    assert_eq!(body, b"target/\n");

    // An extensionless binary is the other half of the same rule: no name in
    // the text table, so it downloads rather than being read into a page.
    std::fs::write(sess.join("program"), [0x7f, b'E', b'L', b'F', 0x00]).unwrap();
    let (status, headers, _) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=program&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-type"], "application/octet-stream");
    assert!(
        headers["content-disposition"]
            .to_str()
            .unwrap_or_default()
            .starts_with("attachment"),
        "{:?}",
        headers["content-disposition"]
    );

    // The `.minkrc` guard and the size ceiling survive the byte path.
    std::fs::write(sess.join(".minkrc"), "[llm]\n").unwrap();
    let (status, _headers, _) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=.minkrc&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    std::fs::write(
        sess.join("huge.png"),
        vec![0u8; FILE_BINARY_MAX_BYTES as usize + 1],
    )
    .unwrap();
    let (status, _headers, body) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=huge.png&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let error: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(error["code"], serde_json::json!(413));

    // A binary file no longer needs to be UTF-8 to be readable.
    std::fs::write(sess.join("broken.txt"), [0xff, 0xfe]).unwrap();
    let (status, _headers, body) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=broken.txt&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, [0xff, 0xfe]);
}

#[tokio::test]
pub(super) async fn artifact_name_filtered() {
    let app = test_router();
    let (s, _body) = req(
        &app,
        Method::GET,
        "/api/sessions/test-session/artifacts/..%2F..%2Fpasswd",
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    // 正常 artifact 可读
    let (s, body) = req(
        &app,
        Method::GET,
        "/api/sessions/test-session/artifacts/abc",
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["data"]["content"], serde_json::json!("artifact body"));
}

#[tokio::test]
pub(super) async fn health_and_plan() {
    let app = test_router();
    let (s, body) = req(&app, Method::GET, "/health").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["data"]["status"], serde_json::json!("ok"));
    let (s, body) = req(&app, Method::GET, "/api/sessions/test-session/plan").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["data"]["plan"], serde_json::Value::Null);
}

/// A resource file that exists but cannot be read is an error, not an empty
/// state: the workbench must be able to tell "nothing here" from
/// "unreadable", or a broken session looks like an empty one.
#[tokio::test]
pub(super) async fn unreadable_resources_are_not_reported_as_absent() {
    let (app, dir) = test_router_with_session_dir();
    let uri = |suffix: &str| format!("/api/sessions/test-session{suffix}");

    // Missing files keep their existing absent representation.
    let (status, body) = req(&app, Method::GET, &uri("/plan")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["plan"].is_null(), "{body}");
    assert!(body["data"]["draft"].is_null(), "{body}");
    let (status, body) = req(&app, Method::GET, &uri("/todo")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["todos"].is_null(), "{body}");
    let (status, body) = req(&app, Method::GET, &uri("/goal")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["data"]["goal"].is_null(), "{body}");
    let (status, body) = req(&app, Method::GET, &uri("/artifacts")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["artifacts"], serde_json::json!([]), "{body}");

    // A permission refusal is a read failure. A privileged test runner can
    // still read the file, so the assertion is skipped there instead of
    // passing on a false premise.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let draft = dir.join("plan.draft");
        std::fs::write(&draft, "draft body").unwrap();
        std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_to_string(&draft).is_err() {
            let (status, body) = req(&app, Method::GET, &uri("/plan")).await;
            assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
            assert!(
                body["message"]
                    .as_str()
                    .unwrap_or("")
                    .contains("plan.draft"),
                "the refusal must name the resource: {body}"
            );
        } else {
            eprintln!("skipping permission assertion: the test runner can read mode 000");
        }
        std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&draft).unwrap();
    }

    // A directory where a file belongs is an I/O error, not "no plan".
    std::fs::create_dir_all(dir.join("plan.md")).unwrap();
    let (status, body) = req(&app, Method::GET, &uri("/plan")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body["message"].as_str().unwrap_or("").contains("plan.md"),
        "{body}"
    );

    // Invalid UTF-8 is a read/decoding failure, not an empty resource.
    std::fs::write(dir.join("todos.json"), [0xff, 0xfe, 0xfd]).unwrap();
    let (status, body) = req(&app, Method::GET, &uri("/todo")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body["message"]
            .as_str()
            .unwrap_or("")
            .contains("todos.json"),
        "{body}"
    );
    std::fs::write(dir.join("goal.json"), [0xff]).unwrap();
    let (status, body) = req(&app, Method::GET, &uri("/goal")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body["message"].as_str().unwrap_or("").contains("goal.json"),
        "{body}"
    );

    // A missing artifact stays 404; an unreadable one does not.
    let (status, body) = req(&app, Method::GET, &uri("/artifacts/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    std::fs::create_dir_all(dir.join("artifacts/broken.txt")).unwrap();
    let (status, body) = req(&app, Method::GET, &uri("/artifacts/broken")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(
        body["message"].as_str().unwrap_or("").contains("broken"),
        "{body}"
    );
    // The read ceiling is unchanged for a readable but oversized artifact.
    std::fs::write(
        dir.join("artifacts/big.txt"),
        vec![b'x'; FILE_TEXT_MAX_BYTES as usize + 1],
    )
    .unwrap();
    let (status, body) = req(&app, Method::GET, &uri("/artifacts/big")).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");

    // A corrupted artifact index is still tolerated line by line (the
    // documented index format), but an unreadable index is an error.
    std::fs::write(
        dir.join("artifacts/index.jsonl"),
        "{\"id\":\"abc\"}\nnot-json\n",
    )
    .unwrap();
    let (status, body) = req(&app, Method::GET, &uri("/artifacts")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"]["artifacts"].as_array().unwrap().len(),
        1,
        "{body}"
    );
}

#[tokio::test]
async fn text_download_allows_up_to_binary_limit_while_inline_preview_stays_at_2_mib() {
    let (app, workspace) = test_router_with_session_dir();
    let big_log = workspace.join("large.log");
    let size = (FILE_TEXT_MAX_BYTES as usize) + 64 * 1024;
    std::fs::write(&big_log, vec![b'a'; size]).unwrap();

    // Inline preview stays strictly capped at FILE_TEXT_MAX_BYTES (2 MiB).
    let (status, _, _) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=large.log&raw=true",
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);

    // Explicit download relaxes the cap to FILE_BINARY_MAX_BYTES (20 MiB).
    let (status, headers, bytes) = req_raw(
        &app,
        Method::GET,
        "/api/sessions/test-session/files?path=large.log&raw=true&download=true",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes.len(), size);
    assert!(
        headers
            .get(axum::http::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("attachment;")),
        "expected attachment Content-Disposition"
    );
}

#[tokio::test]
async fn reveal_file_rejects_missing_private_forwarded_and_non_loopback() {
    let (app, workspace) = test_router_with_session_dir();
    std::fs::write(workspace.join(".minkrc"), "[provider]\n").unwrap();

    let post_reveal = |router: &Router, path: &str, extra_header: Option<(&str, &str)>| {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri("/api/sessions/test-session/files/reveal")
            .header(axum::http::header::HOST, "127.0.0.1:8765")
            .header(axum::http::header::CONTENT_TYPE, "application/json");
        if let Some((k, v)) = extra_header {
            builder = builder.header(k, v);
        }
        let req = builder
            .body(Body::from(serde_json::json!({ "path": path }).to_string()))
            .unwrap();
        let router = router.clone();
        async move {
            let resp = router.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_default();
            (status, body)
        }
    };

    // Reverse proxy headers must always be rejected with 403.
    let (status, _) = post_reveal(&app, "missing.txt", Some(("x-forwarded-for", "10.0.0.1"))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    if crate::api::resources::can_reveal_files(Some(
        &crate::api::middleware::HostGuardConfig::loopback_default(),
    )) {
        // Missing files must return 404 (not pass through resolve_within).
        let (status, _) = post_reveal(&app, "does-not-exist.txt", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Private workspace config must be rejected with 403.
        let (status, _) = post_reveal(&app, ".minkrc", None).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Path traversal must be rejected with 400.
        let (status, _) = post_reveal(&app, "../outside.txt", None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    // Non-loopback HostGuardConfig disables reveal completely (403) and reports false in /api/version.
    let (shutdown, _) = tokio::sync::watch::channel(false);
    let state = Arc::new(ApiState {
        registry: Arc::new(Registry::new(workspace.clone(), "flash".into(), 4)),
        cwd: workspace.clone(),
        shutdown,
    });
    let remote_guard = Arc::new(crate::api::middleware::HostGuardConfig::from_bind_host(
        "0.0.0.0", None,
    ));
    let remote_app = crate::api::middleware::apply_security_layer(api_routes(state), remote_guard);
    let (status, body) = req(&remote_app, Method::GET, "/api/version").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["data"]["can_reveal_files"], serde_json::json!(false));

    let (status, _) = post_reveal(&remote_app, "", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
