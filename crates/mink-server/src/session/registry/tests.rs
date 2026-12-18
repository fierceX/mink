use super::*;

#[tokio::test]
async fn reload_user_layer_replaces_model_for_new_sessions() {
    // MINK_HOME 是进程级环境变量：同文件里几个 reload 用例必须串行，否则互相
    // 把 home 指到别处，断言会随机失败。
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    let root = std::env::temp_dir().join(format!("mink-reload-{}", std::process::id()));
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".minkrc"), "[provider]\nmodel = \"first\"\n").unwrap();
    let previous = std::env::var_os("MINK_HOME");
    unsafe { std::env::set_var("MINK_HOME", &home) };
    let registry = Registry::new_with_user_layer(root.clone(), "default".to_string(), 1).unwrap();
    assert_eq!(
        registry.agent_layer.read().unwrap().model.as_deref(),
        Some("first")
    );
    std::fs::write(home.join(".minkrc"), "[provider]\nmodel = \"second\"\n").unwrap();
    registry.reload_user_layer().unwrap();
    assert_eq!(
        registry.agent_layer.read().unwrap().model.as_deref(),
        Some("second"),
        "reload must replace the user layer for later sessions"
    );
    match previous {
        Some(value) => unsafe { std::env::set_var("MINK_HOME", value) },
        None => unsafe { std::env::remove_var("MINK_HOME") },
    }
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn reload_user_layer_replays_the_host_overlay_as_defaults() {
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    // 嵌入方（手机端）用 `with_user_layer_overlay` 注入 vision 模型默认值：
    // 文件里没写时用它填，写了时以文件为准；保存配置触发的 reload 不能把它冲掉。
    let root = std::env::temp_dir().join(format!("mink-overlay-{}", std::process::id()));
    let home = root.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".minkrc"), "[provider]\nmodel = \"first\"\n").unwrap();
    let previous = std::env::var_os("MINK_HOME");
    unsafe { std::env::set_var("MINK_HOME", &home) };

    let overlay = crate::session::agent_config::AgentConfig {
        vision_models: Some(vec!["default-vision".to_string()]),
        ..Default::default()
    };
    let registry = Registry::new_with_user_layer(root.clone(), "default".to_string(), 1)
        .unwrap()
        .with_user_layer_overlay(overlay);
    {
        let layer = registry.agent_layer.read().unwrap();
        assert_eq!(
            layer.model.as_deref(),
            Some("first"),
            "文件里的字段以文件为准"
        );
        assert_eq!(
            layer.vision_models,
            Some(vec!["default-vision".to_string()]),
            "文件没写的字段由默认值层填上"
        );
    }

    // 用户改完配置（自己声明了 vision_models）：reload 后以文件为准，
    // 其余字段仍然可以保存。
    std::fs::write(
        home.join(".minkrc"),
        "[provider]\nmodel = \"second\"\nvision_models = [\"mine\"]\n",
    )
    .unwrap();
    registry.reload_user_layer().unwrap();
    let layer = registry.agent_layer.read().unwrap();
    assert_eq!(
        layer.model.as_deref(),
        Some("second"),
        "reload 必须重读文件"
    );
    assert_eq!(
        layer.vision_models,
        Some(vec!["mine".to_string()]),
        "文件声明的 vision_models 不被默认值层覆盖"
    );
    drop(layer);

    // 用户把声明删掉：默认值层要重新填上（证明 reload 重放了 overlay）。
    std::fs::write(home.join(".minkrc"), "[provider]\nmodel = \"third\"\n").unwrap();
    registry.reload_user_layer().unwrap();
    assert_eq!(
        registry.agent_layer.read().unwrap().vision_models,
        Some(vec!["default-vision".to_string()]),
        "reload 后必须重放默认值层"
    );

    match previous {
        Some(value) => unsafe { std::env::set_var("MINK_HOME", value) },
        None => unsafe { std::env::remove_var("MINK_HOME") },
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn lease_errors_are_classified_by_io_kind() {
    let locked = RegistryError::from_lease(
        anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::WouldBlock))
            .context("session is locked by another process"),
    );
    assert!(matches!(locked, RegistryError::Locked(_)));

    let failed = RegistryError::from_lease(
        anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context("session is locked by another process"),
    );
    assert!(matches!(failed, RegistryError::Internal(_)));
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "mink-server-{label}-{}-{nonce}",
        std::process::id()
    ))
}

#[test]
fn embedded_registry_returns_user_layer_errors() {
    let _guard = crate::session::TEST_ENV_LOCK.blocking_lock();
    let home = unique_temp_dir("bad-user-layer");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".minkrc"), "[tools\n").unwrap();
    let previous = std::env::var_os("MINK_HOME");
    unsafe { std::env::set_var("MINK_HOME", &home) };
    let result = Registry::new_with_user_layer(home.clone(), "flash".into(), 1);
    unsafe {
        match previous {
            Some(value) => std::env::set_var("MINK_HOME", value),
            None => std::env::remove_var("MINK_HOME"),
        }
    }
    std::fs::remove_dir_all(home).unwrap();
    assert!(result.is_err());
}

#[tokio::test]
async fn backfill_title_keeps_image_only_untitled_and_never_resurrects_a_deletion() {
    let dir = unique_temp_dir("backfill");
    let cwd = dir.join("workspace");
    std::fs::create_dir_all(&cwd).unwrap();
    let registry = Registry::new(dir.clone(), "flash".into(), 4);
    let created = registry
        .create_draft("draft-backfill", &cwd, None)
        .await
        .unwrap();
    let session_dir = PathBuf::from(&created.path);
    let read = || {
        serde_json::from_str::<SessionMetadata>(
            &std::fs::read_to_string(session_dir.join("session.json")).unwrap(),
        )
        .unwrap()
    };

    // Image-only input writes no placeholder prompt: a later text turn can
    // still become the title.
    assert!(
        !registry
            .backfill_title(&created.id, Some(&created.project_key), "   ")
            .await
            .unwrap()
    );
    assert_eq!(read().first_prompt, None);
    assert!(read().untitled);

    assert!(
        registry
            .backfill_title(
                &created.id,
                Some(&created.project_key),
                "fix the reconnect path"
            )
            .await
            .unwrap()
    );
    let metadata = read();
    assert_eq!(
        metadata.first_prompt.as_deref(),
        Some("fix the reconnect path")
    );
    assert_eq!(metadata.title.as_deref(), Some("fix the reconnect path"));
    assert!(!metadata.untitled);

    registry
        .delete(&created.id, Some(&created.project_key))
        .await
        .unwrap();
    assert!(!session_dir.exists());
    assert!(
        registry
            .backfill_title(&created.id, Some(&created.project_key), "late text")
            .await
            .is_err()
    );
    assert!(
        !session_dir.exists(),
        "a late write must not recreate the session"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn poisoned_state_lock_fails_closed() {
    let dir = unique_temp_dir("poison");
    std::fs::create_dir_all(&dir).unwrap();
    let registry = Registry::new(dir.clone(), "flash".into(), 4);

    // Simulate a panic while the state lock was held.
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = registry.active.lock().expect("state lock");
        panic!("inject poison");
    }));

    let error = match registry.lock_active_state() {
        Ok(_) => panic!("poisoned state lock must fail closed"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("poisoned"), "{error}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn lease_is_exclusive_reusable_and_ignores_stale_file_contents() {
    let dir = unique_temp_dir("lease");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(LOCK_FILE);
    std::fs::write(&path, "").unwrap();
    let lease = SessionLease::acquire(path.clone()).unwrap();
    assert!(SessionLease::acquire(path.clone()).is_err());
    drop(lease);
    SessionLease::acquire(path.clone()).unwrap();
    assert!(path.is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_open_publishes_one_runtime_and_one_lease() {
    let root = unique_temp_dir("concurrent-open");
    let home = root.join("home");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let registry = Arc::new(Registry::new(home, "flash".to_string(), 4));
    let created = registry.create("race", &cwd).await.unwrap();

    let mut tasks = Vec::new();
    for _ in 0..32 {
        let registry = registry.clone();
        let id = created.id.clone();
        let project = created.project_key.clone();
        tasks.push(tokio::spawn(async move {
            registry.open(&id, Some(&project)).await
        }));
    }
    for task in tasks {
        task.await.unwrap().unwrap();
    }

    assert_eq!(registry.active.lock().unwrap().len(), 1);
    let session_dir = registry
        .session_dir(&created.id, Some(&created.project_key))
        .await
        .unwrap();
    assert!(session_dir.join(LOCK_FILE).is_file());

    registry
        .close(&created.id, Some(&created.project_key))
        .await
        .unwrap();
    assert!(session_dir.join(LOCK_FILE).exists());
    SessionLease::acquire(session_dir.join(LOCK_FILE)).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_create_reuses_one_project_alias() {
    let root = unique_temp_dir("concurrent-create");
    let home = root.join("home");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let registry = Arc::new(Registry::new(home, "flash".to_string(), 4));

    let mut tasks = Vec::new();
    for _ in 0..32 {
        let registry = registry.clone();
        let cwd = cwd.clone();
        tasks.push(tokio::spawn(async move {
            registry.create("same alias", &cwd).await
        }));
    }
    let mut ids = std::collections::BTreeSet::new();
    for task in tasks {
        ids.insert(task.await.unwrap().unwrap().id);
    }

    assert_eq!(ids.len(), 1);
    assert_eq!(registry.list().await.unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

/// The pool is the single owner of goal capacity: a permit occupies the
/// slot until it is dropped, a competitor is refused, and the same session
/// cannot hold two permits at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn goal_run_permits_are_exclusive_and_release_on_drop() {
    let root = unique_temp_dir("goal-reservation");
    let home = root.join("home");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let registry = Registry::new(home, "flash".to_string(), 1);
    let first = registry.create("first", &cwd).await.unwrap();
    let second = registry.create("second", &cwd).await.unwrap();
    registry
        .open(&first.id, Some(&first.project_key))
        .await
        .unwrap();
    registry
        .open(&second.id, Some(&second.project_key))
        .await
        .unwrap();

    // A creation attempt takes the single slot; a competitor is refused.
    let attempt = registry
        .reserve_goal_run(&first.id, Some(&first.project_key))
        .await
        .unwrap();
    assert!(matches!(
        registry
            .reserve_goal_run(&second.id, Some(&second.project_key))
            .await,
        Err(RegistryError::Capacity(_))
    ));
    // The same session cannot hold a second permit either.
    assert!(matches!(
        registry
            .reserve_goal_run(&first.id, Some(&first.project_key))
            .await,
        Err(RegistryError::Busy(_))
    ));
    // Dropping the failed attempt's lease frees exactly its own slot.
    drop(attempt);
    let claimed = registry
        .reserve_goal_run(&second.id, Some(&second.project_key))
        .await
        .unwrap();
    drop(claimed);

    // A stale permit from a closed instance must not release the reopened
    // instance's slot.
    let stale = registry
        .reserve_goal_run(&first.id, Some(&first.project_key))
        .await
        .unwrap();
    registry
        .close(&first.id, Some(&first.project_key))
        .await
        .unwrap();
    drop(stale);
    registry
        .open(&first.id, Some(&first.project_key))
        .await
        .unwrap();
    let reopened = registry
        .reserve_goal_run(&first.id, Some(&first.project_key))
        .await
        .unwrap();
    assert!(matches!(
        registry
            .reserve_goal_run(&second.id, Some(&second.project_key))
            .await,
        Err(RegistryError::Capacity(_))
    ));
    drop(reopened);
    let freed = registry
        .reserve_goal_run(&second.id, Some(&second.project_key))
        .await
        .unwrap();
    drop(freed);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn delete_respects_a_lease_owned_by_another_registry() {
    let root = unique_temp_dir("cross-registry-delete");
    let home = root.join("home");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let owner = Registry::new(home.clone(), "flash".to_string(), 4);
    let deleter = Registry::new(home, "flash".to_string(), 4);
    let created = owner.create("leased", &cwd).await.unwrap();
    owner
        .open(&created.id, Some(&created.project_key))
        .await
        .unwrap();

    // The second Registry has an empty local active map, so this assertion
    // specifically verifies the OS-backed lease rather than the in-memory
    // operation lock. A locked delete must leave every session file intact.
    let error = deleter
        .delete(&created.id, Some(&created.project_key))
        .await
        .unwrap_err();
    assert!(matches!(error, RegistryError::Locked(_)));
    let session_dir = owner
        .session_dir(&created.id, Some(&created.project_key))
        .await
        .unwrap();
    assert!(session_dir.join("session.json").is_file());

    // Once the owner shuts down and drops its lease, the same independent
    // Registry can acquire the deletion lease and remove the directory.
    owner
        .close(&created.id, Some(&created.project_key))
        .await
        .unwrap();
    deleter
        .delete(&created.id, Some(&created.project_key))
        .await
        .unwrap();
    assert!(!session_dir.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn moved_copy_cannot_open_the_canonical_session() {
    let root = unique_temp_dir("moved-copy");
    let home = root.join("home");
    let cwd = root.join("cwd");
    std::fs::create_dir_all(&cwd).unwrap();
    let paths = runtime_session::paths_for(&home, &cwd, "duplicate");
    runtime_session::create_metadata(&paths, &cwd, Default::default())
        .await
        .unwrap();
    let copy = paths.base_dir.parent().unwrap().join("moved/duplicate");
    std::fs::create_dir_all(&copy).unwrap();
    for name in ["session.json", "session-format.json"] {
        std::fs::copy(paths.session_dir.join(name), copy.join(name)).unwrap();
    }
    let registry = Registry::new(home, "flash".into(), 1);
    let error = registry.open("duplicate", Some("moved")).await.unwrap_err();
    assert!(error.to_string().contains("does not match"), "{error}");
    assert!(!paths.events.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn catalog_and_resolution_exclude_child_sessions_by_directory_and_metadata() {
    let root = unique_temp_dir("child-catalog");
    let home = root.join("home");
    let project = home.join(".mink/projects/project-key");
    let fixtures = [
        ("user", Some("user"), None),
        ("sub_missing", None, None),
        ("sub_corrupt", None, None),
        ("sub_inherited", Some("inherited-id"), None),
        ("replan_legacy", Some("recovery-id"), None),
        ("renamed-sub", Some("sub_metadata"), None),
        ("renamed-replan", Some("replan_metadata"), None),
        ("custom-child", Some("custom-child"), Some("user")),
        ("broken-user", None, None),
        ("v1", Some("v1"), None),
        ("unmarked", Some("unmarked"), None),
    ];
    for (directory, id, parent) in fixtures {
        let dir = project.join(directory);
        std::fs::create_dir_all(&dir).unwrap();
        if directory != "unmarked" {
            let version = if directory == "v1" { 1 } else { 2 };
            std::fs::write(
                dir.join("session-format.json"),
                format!(r#"{{"version":{version}}}"#),
            )
            .unwrap();
        }
        if let Some(id) = id {
            let metadata = SessionMetadata {
                id: id.into(),
                parent: parent.map(str::to_owned),
                // A user alias is not an internal session identity.
                alias: Some("sub_user_alias".into()),
                ..Default::default()
            };
            std::fs::write(
                dir.join("session.json"),
                serde_json::to_vec(&metadata).unwrap(),
            )
            .unwrap();
        } else if directory.contains("corrupt") || directory == "broken-user" {
            std::fs::write(dir.join("session.json"), "{not-json").unwrap();
        }
    }
    std::fs::create_dir_all(project.join("user/subagents/sub_nested")).unwrap();

    let partial = project.join("partial");
    std::fs::create_dir(&partial).unwrap();
    std::fs::write(partial.join(".mink-initializing"), b"").unwrap();
    std::fs::write(partial.join("session-format.json"), r#"{"version":2}"#).unwrap();
    let registry = Registry::new(home, "flash".into(), 1);
    let mut ids = registry
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect::<Vec<_>>();
    ids.sort();
    assert_eq!(ids, ["broken-user", "user"]);
    assert_eq!(
        registry
            .session_dir("user", Some("project-key"))
            .await
            .unwrap(),
        project.join("user")
    );
    for (_, id, _) in fixtures.into_iter().skip(1).take(7) {
        if let Some(id) = id {
            assert!(matches!(
                registry.session_dir(id, Some("project-key")).await,
                Err(RegistryError::NotFound(_))
            ));
        }
    }
    assert!(project.join("sub_missing").is_dir());
    assert_eq!(
        std::fs::read_to_string(project.join("sub_corrupt/session.json")).unwrap(),
        "{not-json"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn list_marks_malformed_metadata_without_overwriting_it() {
    let root = unique_temp_dir("corrupt-list");
    let home = root.join("home");
    let session_dir = home
        .join(".mink")
        .join("projects")
        .join("project-key")
        .join("broken");
    std::fs::create_dir_all(&session_dir).unwrap();
    let metadata_path = session_dir.join("session.json");
    std::fs::write(&metadata_path, "{not-json").unwrap();

    let registry = Registry::new(home, "flash".to_string(), 1);
    let sessions = registry.list().await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "broken");
    assert!(sessions[0].corrupt);
    assert_eq!(std::fs::read_to_string(metadata_path).unwrap(), "{not-json");

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn list_skips_corrupt_usage_jsonl_without_failing_whole_list() {
    let root = unique_temp_dir("corrupt-usage-list");
    let home = root.join("home");
    let session_dir = home
        .join(".mink")
        .join("projects")
        .join("project-key")
        .join("ok");
    std::fs::create_dir_all(&session_dir).unwrap();
    std::fs::write(session_dir.join("usage.jsonl"), "not-json\n").unwrap();

    let registry = Registry::new(home, "flash".to_string(), 1);
    let sessions = registry.list().await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "ok");
    assert_eq!(sessions[0].tokens_in, 0);
    assert_eq!(sessions[0].tokens_out, 0);

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn list_degrades_when_usage_path_is_io_corrupt() {
    let root = unique_temp_dir("io-corrupt-usage-list");
    let home = root.join("home");
    let session_dir = home
        .join(".mink")
        .join("projects")
        .join("project-key")
        .join("ok");
    std::fs::create_dir_all(&session_dir).unwrap();
    // usage.jsonl 被替换成同名目录：read_to_string 会报 "Is a directory"。
    std::fs::create_dir_all(session_dir.join("usage.jsonl")).unwrap();

    let registry = Registry::new(home, "flash".to_string(), 1);
    let sessions = registry.list().await.unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].id, "ok");
    assert_eq!(sessions[0].tokens_in, 0);
    assert_eq!(sessions[0].tokens_out, 0);

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn build_options_applies_project_minkrc_and_env_overrides() {
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    use crate::session::agent_config;
    use std::sync::{Arc, Mutex};

    struct CapturingBackend {
        seen: Arc<Mutex<Vec<(String, String, String)>>>, // (model, api_key, api_url)
    }

    #[async_trait::async_trait]
    impl mink::runtime::llm::LlmBackend for CapturingBackend {
        fn name(&self) -> &str {
            "server-config-capture"
        }

        async fn stream(
            &self,
            request: mink::runtime::llm::LlmRequest,
        ) -> anyhow::Result<mink::runtime::llm::LlmResponseStream> {
            self.seen.lock().unwrap().push((
                request.model.clone(),
                request.api_key.clone(),
                request.api_url.clone(),
            ));
            Ok(mink::runtime::llm::LlmResponseStream {
                events: Box::pin(futures::stream::iter(vec![
                    Ok(mink::runtime::llm::LlmEvent::Text(
                        mink::runtime::llm::LlmTextEvent {
                            content: "ok".into(),
                        },
                    )),
                    Ok(mink::runtime::llm::LlmEvent::Stop(
                        mink::runtime::llm::LlmStopEvent {
                            reason: "end_turn".into(),
                        },
                    )),
                ])),
                attempt_count: 1,
            })
        }
    }

    let root = unique_temp_dir("build-options");
    let home = root.join("home");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    // Project-level .minkrc（与 CLI 相同的分组格式）。
    std::fs::write(
        cwd.join(".minkrc"),
        "[provider]\nmodel = \"project-model\"\napi_key = \"project-key\"\nbase_url = \"https://project.invalid/v1\"\n",
    )
    .unwrap();

    // 保留/恢复真实环境变量，避免测试互相污染。
    let env_keys = ["MODEL", "DEEPSEEK_API_KEY", "DEEPSEEK_BASE_URL"];
    let saved: Vec<Option<String>> = env_keys.iter().map(|k| std::env::var(k).ok()).collect();
    for key in env_keys {
        unsafe { std::env::remove_var(key) };
    }

    let seen = Arc::new(Mutex::new(Vec::new()));
    let user_layer = agent_config::parse_layer(
        "[provider]\nmodel = \"user-model\"\napi_key = \"user-key\"\n",
        "test",
    )
    .unwrap();
    let mut registry = Registry::new(home.clone(), "server-default".to_string(), 4);
    *registry.agent_layer.get_mut().expect("agent layer") = user_layer;
    registry.llm_backend = Some(Arc::new(CapturingBackend { seen: seen.clone() }));

    let options = registry.build_options("cfg-test", &cwd).unwrap();
    let runtime = mink::runtime::AgentRuntime::start(options).await.unwrap();
    runtime.run_turn("hi").await.unwrap();
    runtime.shutdown().await.unwrap();

    let captured = seen.lock().unwrap().clone();
    assert_eq!(captured.len(), 1);
    assert_eq!(
        captured[0].0, "project-model",
        "project .minkrc model must override the user layer and server default"
    );
    assert_eq!(captured[0].1, "project-key");
    assert_eq!(
        captured[0].2, "https://project.invalid/v1/chat/completions",
        "runtime appends the chat completions path to base_url"
    );

    // 环境变量覆盖文件层（server 文档化优先级：env 最高）。
    unsafe { std::env::set_var("MODEL", "env-model") };
    unsafe { std::env::set_var("DEEPSEEK_API_KEY", "env-key") };
    let options = registry.build_options("cfg-test", &cwd).unwrap();
    let runtime = mink::runtime::AgentRuntime::start(options).await.unwrap();
    runtime.run_turn("hi").await.unwrap();
    runtime.shutdown().await.unwrap();
    let captured = seen.lock().unwrap().clone();
    assert_eq!(captured[1].0, "env-model");
    assert_eq!(captured[1].1, "env-key");

    for (key, value) in env_keys.iter().zip(saved) {
        match value {
            Some(v) => unsafe { std::env::set_var(key, v) },
            None => unsafe { std::env::remove_var(key) },
        }
    }
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn invalid_project_minkrc_prevents_runtime_options_from_being_built() {
    let root = unique_temp_dir("invalid-project-config");
    let home = root.join("home");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join(".minkrc"),
        "[tools]\nenabled_tools = []\nunknown_key = true\n",
    )
    .unwrap();
    let registry = Registry::new(home, "flash".into(), 1);
    let error = match registry.build_options("config-test", &cwd) {
        Ok(_) => panic!("invalid project config must be rejected"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("unknown_key"));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn build_options_freezes_the_configured_image_capability() {
    let _guard = crate::session::TEST_ENV_LOCK.lock().await;
    // Env outranks the file layers (documented server precedence): start
    // from a clean environment so the project `.minkrc` is what is read.
    let saved_image = std::env::var("MINK_IMAGE_INPUT").ok();
    let saved_models = std::env::var("MINK_VISION_MODELS").ok();
    unsafe { std::env::remove_var("MINK_IMAGE_INPUT") };
    unsafe { std::env::remove_var("MINK_VISION_MODELS") };

    struct NoopBackend;

    #[async_trait::async_trait]
    impl mink::runtime::llm::LlmBackend for NoopBackend {
        fn name(&self) -> &str {
            "server-image-capture"
        }

        async fn stream(
            &self,
            _request: mink::runtime::llm::LlmRequest,
        ) -> anyhow::Result<mink::runtime::llm::LlmResponseStream> {
            unreachable!("this test never runs a turn")
        }
    }

    #[derive(serde::Deserialize)]
    struct Snapshot {
        image_input: mink::runtime::ImageInputCapability,
    }

    fn read_snapshot(session_path: &str) -> Snapshot {
        let raw = std::fs::read_to_string(
            std::path::Path::new(session_path).join("model-capabilities.json"),
        )
        .expect("model-capabilities.json");
        serde_json::from_str(&raw).expect("snapshot parses")
    }

    let root = unique_temp_dir("image-caps");
    let home = root.join("home");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join(".minkrc"),
        "[provider]\nmodel = \"flash\"\nimage_input = \"on\"\n",
    )
    .unwrap();
    let mut registry = Registry::new(home, "flash".to_string(), 4);
    registry.llm_backend = Some(Arc::new(NoopBackend));

    // `image_input = "on"` must freeze the same image capability the
    // CLI/TUI freezes, or sessions stop being openable across frontends.
    let created = registry.create("vision-cfg", &cwd).await.unwrap();
    match read_snapshot(&created.path).image_input {
        mink::runtime::ImageInputCapability::OpenAiChatImageUrl(limits) => {
            let default = mink::runtime::OpenAiChatImageUrlLimits::default();
            assert_eq!(limits.detail, default.detail);
            assert_eq!(
                limits.max_images_per_request,
                default.max_images_per_request
            );
        }
        mink::runtime::ImageInputCapability::Unsupported => {
            panic!("image_input = \"on\" must freeze an image-capable session snapshot")
        }
    }

    // `[provider.image]` overrides apply on top of the explicit override.
    let override_cwd = root.join("project-override");
    std::fs::create_dir_all(&override_cwd).unwrap();
    std::fs::write(
        override_cwd.join(".minkrc"),
        "[provider]\nimage_input = \"on\"\n\n[provider.image]\nmax_images_per_request = 3\n",
    )
    .unwrap();
    let created = registry
        .create("vision-override", &override_cwd)
        .await
        .unwrap();
    match read_snapshot(&created.path).image_input {
        mink::runtime::ImageInputCapability::OpenAiChatImageUrl(limits) => {
            assert_eq!(limits.max_images_per_request, 3);
        }
        mink::runtime::ImageInputCapability::Unsupported => {
            panic!("[provider.image] must apply on top of image_input = \"on\"")
        }
    }

    match saved_image {
        Some(value) => unsafe { std::env::set_var("MINK_IMAGE_INPUT", value) },
        None => unsafe { std::env::remove_var("MINK_IMAGE_INPUT") },
    }
    match saved_models {
        Some(value) => unsafe { std::env::set_var("MINK_VISION_MODELS", value) },
        None => unsafe { std::env::remove_var("MINK_VISION_MODELS") },
    }
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(test)]
mod poison_public_tests {
    use super::*;

    fn test_dir(label: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mink-server-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    #[tokio::test]
    async fn poisoned_state_lock_does_not_panic_public_entries() {
        let dir = test_dir("poison-public");
        std::fs::create_dir_all(&dir).unwrap();
        let registry = Registry::new(dir.clone(), "flash".into(), 4);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = registry.active.lock().expect("state lock");
            panic!("inject poison");
        }));

        assert!(registry.list().await.is_err(), "list must fail closed");
        assert!(
            registry.active_runtime("missing", None).is_err(),
            "active_runtime must fail closed"
        );
        assert!(
            registry.shutdown_all().await.is_err(),
            "shutdown_all must fail closed"
        );
        // Pure-read helpers recover the poisoned lock instead of panicking.
        assert!(registry.idle_session_ids(Duration::from_secs(0)).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn summary_offers_the_first_prompt_as_a_label_fallback() {
        // A session without a title still has the request that opened it; the
        // list uses that rather than showing a raw id.
        let dir =
            std::env::temp_dir().join(format!("mink-registry-first-prompt-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let metadata = SessionMetadata {
            id: "session-under-test".into(),
            alias: None,
            title: None,
            created_at: String::new(),
            updated_at: String::new(),
            cwd: "/tmp".into(),
            parent: None,
            first_prompt: Some("把这个会话的标题补上".into()),
            untitled: false,
            summary: None,
            provider_selection: None,
            subagent: None,
        };
        let summary = summary_from_metadata(Some(metadata), None, &dir, (0, 0, 0, 0));
        assert_eq!(summary.title, None);
        assert_eq!(
            summary.first_prompt.as_deref(),
            Some("把这个会话的标题补上")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(feature = "mcp-http")]
    #[tokio::test]
    async fn registry_shares_mcp_hub_across_sessions_and_shuts_down_on_shutdown_all() {
        let dir = test_dir("shared-mcp-hub");
        let cwd = dir.join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();
        // Project .mcp.json must be ignored by server UserOnly policy.
        std::fs::write(
            cwd.join(".mcp.json"),
            r#"{"mcpServers":{"proj_only":{"url":"http://127.0.0.1:9/mcp"}}}"#,
        )
        .unwrap();

        let hub = mink_mcp::McpHub::connect(mink_mcp::McpConfig::default())
            .await
            .unwrap();
        let registry = Registry::new(dir.clone(), "flash".into(), 2).with_mcp_hub(hub.clone());

        let first = registry.create("s1", &cwd).await.unwrap();
        let second = registry.create("s2", &cwd).await.unwrap();
        registry
            .open(&first.id, Some(&first.project_key))
            .await
            .unwrap();
        registry
            .open(&second.id, Some(&second.project_key))
            .await
            .unwrap();

        // Closing one session must NOT shut down the shared McpHub.
        registry
            .close(&first.id, Some(&first.project_key))
            .await
            .unwrap();
        assert!(!hub.is_shutting_down());
        assert!(registry.mcp_statuses().is_empty());

        // Server shutdown_all closes remaining sessions and shuts down the shared Hub.
        registry.shutdown_all().await.unwrap();
        assert!(hub.is_shutting_down());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(feature = "mcp-http")]
    #[tokio::test]
    async fn registry_init_mcp_ignores_project_config_and_loads_user_layer() {
        let dir = test_dir("user-mcp-layer");
        let home = dir.join("home");
        let cwd = dir.join("workspace");
        std::fs::create_dir_all(home.join(".mink")).unwrap();
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(
            home.join(".mink/mcp.json"),
            r#"{"mcpServers":{"user_srv":{"url":"http://127.0.0.1:1/mcp","startupTimeoutSecs":1}}}"#,
        )
        .unwrap();
        std::fs::write(
            cwd.join(".mcp.json"),
            r#"{"mcpServers":{"proj_srv":{"url":"http://127.0.0.1:1/mcp","startupTimeoutSecs":1}}}"#,
        )
        .unwrap();

        let registry = {
            let _guard = crate::session::TEST_ENV_LOCK.lock().await;
            let prev = std::env::var_os("MINK_HOME");
            unsafe { std::env::set_var("MINK_HOME", &home) };
            let registry = Registry::new(dir.clone(), "flash".into(), 1);
            registry.init_mcp_from_user_layer().await.unwrap();
            unsafe {
                match prev {
                    Some(v) => std::env::set_var("MINK_HOME", v),
                    None => std::env::remove_var("MINK_HOME"),
                }
            }
            registry
        };

        let statuses = registry.mcp_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].name, "user_srv");
        registry.shutdown_all().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(feature = "mcp-http")]
    #[tokio::test]
    async fn reload_mcp_preserves_live_session_hub_until_last_reference_drops() {
        let dir = test_dir("reload-mcp-hub");
        std::fs::create_dir_all(&dir).unwrap();
        let old_hub = mink_mcp::McpHub::connect(mink_mcp::McpConfig::default())
            .await
            .unwrap();
        let registry = Registry::new(dir.clone(), "flash".into(), 2).with_mcp_hub(old_hub.clone());

        // Simulate an active session still holding a clone (via McpPlugin) across reload_mcp.
        let active_plugin = mink_mcp::McpPlugin::from_hub(old_hub.clone());
        {
            let _guard = crate::session::TEST_ENV_LOCK.lock().await;
            let prev = std::env::var_os("MINK_HOME");
            unsafe { std::env::set_var("MINK_HOME", &dir) };
            registry.reload_mcp().await.unwrap();
            unsafe {
                match prev {
                    Some(v) => std::env::set_var("MINK_HOME", v),
                    None => std::env::remove_var("MINK_HOME"),
                }
            }
        }

        // Old hub must stay alive while `active_plugin` still references it.
        assert!(!old_hub.is_shutting_down());
        drop(active_plugin);
        let weak_old = Arc::downgrade(&old_hub);
        drop(old_hub);
        assert!(weak_old.upgrade().is_none());

        registry.shutdown_all().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn build_options_applies_minkrc_context_strategy_to_tool_surface() {
        let _guard = crate::session::TEST_ENV_LOCK.lock().await;
        use std::sync::{Arc, Mutex};

        struct ToolSurfaceCaptureBackend {
            tool_names: Arc<Mutex<Vec<Vec<String>>>>,
        }

        #[async_trait::async_trait]
        impl mink::runtime::llm::LlmBackend for ToolSurfaceCaptureBackend {
            fn name(&self) -> &str {
                "server-context-strategy-capture"
            }

            async fn stream(
                &self,
                request: mink::runtime::llm::LlmRequest,
            ) -> anyhow::Result<mink::runtime::llm::LlmResponseStream> {
                let names = request
                    .tools
                    .iter()
                    .filter_map(|t| t["name"].as_str().map(str::to_string))
                    .collect();
                self.tool_names.lock().unwrap().push(names);
                Ok(mink::runtime::llm::LlmResponseStream {
                    events: Box::pin(futures::stream::iter(vec![
                        Ok(mink::runtime::llm::LlmEvent::Text(
                            mink::runtime::llm::LlmTextEvent {
                                content: "ok".into(),
                            },
                        )),
                        Ok(mink::runtime::llm::LlmEvent::Stop(
                            mink::runtime::llm::LlmStopEvent {
                                reason: "end_turn".into(),
                            },
                        )),
                    ])),
                    attempt_count: 1,
                })
            }
        }

        let prev_env = std::env::var_os("MINK_CONTEXT_STRATEGY");
        unsafe { std::env::remove_var("MINK_CONTEXT_STRATEGY") };

        let root = unique_temp_dir("context-strategy");
        let home = root.join("home");
        let cwd = root.join("project");
        std::fs::create_dir_all(&cwd).unwrap();

        let captured = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new(home.clone(), "flash".to_string(), 4);
        registry.llm_backend = Some(Arc::new(ToolSurfaceCaptureBackend {
            tool_names: captured.clone(),
        }));

        // 1. Project .minkrc enables fork_curator -> SelectProjection exposed on wire.
        std::fs::write(
            cwd.join(".minkrc"),
            "[context]\nstrategy = \"fork_curator\"\n",
        )
        .unwrap();
        let options = registry.build_options("strat-fork", &cwd).unwrap();
        let runtime = mink::runtime::AgentRuntime::start(options).await.unwrap();
        runtime.run_turn("hi").await.unwrap();
        runtime.shutdown().await.unwrap();

        // 2. Project .minkrc switches back to auto_only -> SelectProjection hidden.
        std::fs::write(cwd.join(".minkrc"), "[context]\nstrategy = \"auto_only\"\n").unwrap();
        let options = registry.build_options("strat-auto", &cwd).unwrap();
        let runtime = mink::runtime::AgentRuntime::start(options).await.unwrap();
        runtime.run_turn("hi").await.unwrap();
        runtime.shutdown().await.unwrap();

        let runs = captured.lock().unwrap().clone();
        assert_eq!(runs.len(), 2);
        assert!(
            runs[0].iter().any(|n| n == "SelectProjection"),
            "fork_curator should expose SelectProjection: {:?}",
            runs[0]
        );
        assert!(
            !runs[1].iter().any(|n| n == "SelectProjection"),
            "auto_only must hide SelectProjection: {:?}",
            runs[1]
        );

        unsafe {
            match prev_env {
                Some(v) => std::env::set_var("MINK_CONTEXT_STRATEGY", v),
                None => std::env::remove_var("MINK_CONTEXT_STRATEGY"),
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(feature = "mcp-http")]
    #[test]
    fn reconcile_mcp_enabled_tools_enforces_strict_intersection_and_wildcard() {
        let registered = vec![
            "mcp__srv__tool".to_string(),
            "McpSearchTools".to_string(),
            "McpCallTool".to_string(),
        ];

        // Strict whitelist without `mcp:*` never injects MCP tools.
        let mut strict = vec!["Read".to_string()];
        super::options::reconcile_mcp_enabled_tools(&mut strict, &registered);
        assert_eq!(strict, vec!["Read"]);

        // Explicit MCP entries keep only currently registered tools.
        let mut explicit = vec![
            "Read".to_string(),
            "mcp__srv__tool".to_string(),
            "mcp__srv__missing".to_string(),
            "McpGetPrompt".to_string(),
        ];
        super::options::reconcile_mcp_enabled_tools(&mut explicit, &registered);
        assert_eq!(explicit, vec!["Read", "mcp__srv__tool"]);

        // Explicit `mcp:*` strips the wildcard token and expands all registered MCP tools.
        let mut wildcard = vec![
            "Read".to_string(),
            "mcp:*".to_string(),
            "mcp__srv__stale".to_string(),
        ];
        super::options::reconcile_mcp_enabled_tools(&mut wildcard, &registered);
        assert_eq!(
            wildcard,
            vec!["Read", "mcp__srv__tool", "McpSearchTools", "McpCallTool"]
        );
    }

    #[cfg(feature = "mcp-http")]
    #[tokio::test]
    async fn build_options_strict_enabled_tools_vs_mcp_wildcard() {
        let dir = test_dir("mcp-whitelist");
        let cwd = dir.join("workspace");
        std::fs::create_dir_all(&cwd).unwrap();

        let hub = mink_mcp::McpHub::connect(mink_mcp::McpConfig::default())
            .await
            .unwrap();
        let registry = Registry::new(dir.clone(), "flash".into(), 2).with_mcp_hub(hub);

        // Unready MCP names are pruned from enabled_tools so runtime start succeeds.
        std::fs::write(
            cwd.join(".minkrc"),
            "[tools]\nenabled_tools = [\"Read\", \"mcp__srv__tool\", \"McpCallTool\", \"mcp:*\"]\n",
        )
        .unwrap();
        let opts = registry.build_options("strict", &cwd).unwrap();
        let runtime = mink::runtime::AgentRuntime::start(opts).await.unwrap();
        runtime.shutdown().await.unwrap();

        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(feature = "mcp-http")]
    #[tokio::test]
    async fn reload_mcp_uses_registry_home_when_mink_home_unset() {
        let _guard = crate::session::TEST_ENV_LOCK.lock().await;
        let prev_mink_home = std::env::var_os("MINK_HOME");
        unsafe { std::env::remove_var("MINK_HOME") };

        let dir = test_dir("reload-self-home");
        std::fs::create_dir_all(dir.join(".mink")).unwrap();
        std::fs::write(
            dir.join(".mink/mcp.json"),
            r#"{"mcpServers":{"home_srv":{"url":"http://127.0.0.1:1/mcp","startupTimeoutSecs":1}}}"#,
        )
        .unwrap();

        let registry = Registry::new(dir.clone(), "flash".into(), 1);
        registry.reload_mcp().await.unwrap();
        let statuses = registry.mcp_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].name, "home_srv");

        registry.shutdown_all().await.unwrap();
        // Calling reload_mcp after shutdown_all must remain a no-op and leave mcp_statuses empty.
        registry.reload_mcp().await.unwrap();
        assert!(registry.mcp_statuses().is_empty());

        unsafe {
            if let Some(v) = prev_mink_home {
                std::env::set_var("MINK_HOME", v);
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn clearing_user_layer_model_falls_back_to_server_default() {
        let _guard = crate::session::TEST_ENV_LOCK.lock().await;
        let root = test_dir("fallback-model");
        std::fs::create_dir_all(&root).unwrap();
        let prev_home = std::env::var_os("MINK_HOME");
        let prev_model = std::env::var_os("MODEL");
        unsafe {
            std::env::set_var("MINK_HOME", &root);
            std::env::remove_var("MODEL");
        }
        std::fs::write(
            root.join(".minkrc"),
            "[provider]\nmodel = \"user-chosen\"\n",
        )
        .unwrap();

        let (cfg, user_layer, fallback_model) =
            crate::session::config::ServerConfig::load_with_user_layer_and_fallback(None).unwrap();
        assert_eq!(cfg.model, "user-chosen");
        assert_eq!(fallback_model, "flash");

        let registry = Registry::new(root.clone(), fallback_model, 1).with_agent_layer(user_layer);
        assert_eq!(
            registry.agent_layer.read().unwrap().model.as_deref(),
            Some("user-chosen")
        );

        std::fs::write(root.join(".minkrc"), "[provider]\n").unwrap();
        registry.reload_user_layer().unwrap();
        assert!(registry.agent_layer.read().unwrap().model.is_none());
        assert_eq!(registry.model, "flash");

        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("MINK_HOME", v),
                None => std::env::remove_var("MINK_HOME"),
            }
            match prev_model {
                Some(v) => std::env::set_var("MODEL", v),
                None => std::env::remove_var("MODEL"),
            }
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn set_user_layer_overlay_updates_defaults_without_clobbering_base() {
        let root = test_dir("overlay-update");
        let base = crate::session::agent_config::AgentConfig {
            model: Some("user-model".into()),
            ..Default::default()
        };

        let overlay1 = crate::session::agent_config::AgentConfig {
            model: Some("host-1".into()),
            vision_models: Some(vec!["v1".into()]),
            ..Default::default()
        };

        let registry = Registry::new(root.clone(), "flash".into(), 1)
            .with_agent_layer(base)
            .with_user_layer_overlay(overlay1);
        {
            let layer = registry.agent_layer.read().unwrap();
            assert_eq!(layer.model.as_deref(), Some("user-model"));
            assert_eq!(layer.vision_models, Some(vec!["v1".to_string()]));
        }

        let overlay2 = crate::session::agent_config::AgentConfig {
            model: Some("host-2".into()),
            vision_models: Some(vec!["v2".into()]),
            ..Default::default()
        };
        registry.set_user_layer_overlay(overlay2);

        let layer = registry.agent_layer.read().unwrap();
        assert_eq!(
            layer.model.as_deref(),
            Some("user-model"),
            "user layer override must still win over updated overlay"
        );
        assert_eq!(
            layer.vision_models,
            Some(vec!["v2".to_string()]),
            "updated overlay defaults must replace prior overlay defaults"
        );
        drop(layer);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[tokio::test]
async fn backfill_title_is_exclusive_across_registries() {
    let root = unique_temp_dir("backfill-cross-registry");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let owner = Registry::new(root.clone(), "flash".into(), 4);
    let other = Registry::new(root.clone(), "flash".into(), 4);
    let created = owner.create_draft("draft", &cwd, None).await.unwrap();
    let id = &created.id;
    let project = Some(created.project_key.as_str());
    owner.open(id, project).await.unwrap();
    let foreign = other.backfill_title(id, project, "foreign").await;
    let local = owner.backfill_title(id, project, "local").await;
    owner.close(id, project).await.unwrap();
    let meta = read_session_metadata(Path::new(&created.path)).unwrap();
    std::fs::remove_dir_all(root).unwrap();
    assert!(matches!(foreign, Err(RegistryError::Locked(_))));
    assert!(local.unwrap());
    assert_eq!(meta.first_prompt.as_deref(), Some("local"));
}

#[tokio::test]
async fn stale_attachments_cannot_recreate_a_deleted_session() {
    let root = unique_temp_dir("stale-attachments");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let registry = Registry::new(root.clone(), "flash".into(), 4);
    let created = registry.create("uploads", &cwd).await.unwrap();
    let id = &created.id;
    let project = Some(created.project_key.as_str());
    registry.open(id, project).await.unwrap();
    let store = registry
        .active_runtime(id, project)
        .unwrap()
        .unwrap()
        .attachments()
        .clone();
    store.commit_png(b"initial").unwrap();
    registry.close(id, project).await.unwrap();
    registry.delete(id, project).await.unwrap();
    assert!(!Path::new(&created.path).exists());
    let result = store.commit_png(b"late");
    assert!(!Path::new(&created.path).exists());
    assert!(result.is_err());
    std::fs::remove_dir_all(root).unwrap();
}
#[tokio::test]
async fn switch_provider_preserves_history_and_rejects_stale_generation() -> anyhow::Result<()> {
    let root = unique_temp_dir("provider-switch");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd)?;
    let doc = mink_config::parse_config_file(
        r#"
[provider]
default="a"
[providers.a]
base_url="http://127.0.0.1:8081/v1"
model="one"
auth="none"
[providers.b]
base_url="http://127.0.0.1:8082/v1"
model="two"
image_input="on"
api_key="secret-test-only"
[providers.b.tools]
exclude_tools=["SubAgent"]
[providers.conflict]
base_url="http://localhost"
model="conflict"
auth="none"
[providers.conflict.tools]
exclude_tools=["Read"]
[providers.bad]
base_url="http://127.0.0.1:8082/v1"
model="broken"
api_key_env="MINK_MISSING_PROVIDER_TEST"
"#,
    )?;
    let registry =
        Arc::new(Registry::new(root.clone(), "flash".into(), 2).with_provider_document(doc));
    let session = registry.create("switch", &cwd).await?;
    let id = &session.id;
    let project = Some(session.project_key.as_str());
    registry.open(id, project).await?;
    let active = || registry.active_runtime(id, project).unwrap().unwrap();
    let old = active();
    let generation = old.generation();
    assert_eq!(old.handle().unwrap().current_model(), "one");
    let history =
        || std::fs::read(Path::new(&session.path).join("conversation.jsonl")).unwrap_or_default();
    let before = history();
    let switch = |target| registry.switch_provider(id, project, target, None, &generation);
    assert!(switch("bad").await.is_err());
    assert!(matches!(switch("conflict").await, Err((422, _))));
    assert_eq!(active().generation(), generation);
    let guard = old.begin_operation().unwrap();
    assert!(switch("b").await.is_err());
    drop(guard);
    switch("b").await.unwrap();
    assert!(old.handle().is_none());
    assert!(switch("a").await.is_err());
    assert_ne!(generation, active().generation());
    assert_eq!(history(), before);
    assert!(active().current_image_input().supported());
    registry.close(id, project).await?;
    registry.open(id, project).await?;
    assert_eq!(active().handle().unwrap().current_model(), "two");
    registry.close(id, project).await?;
    let metadata = std::fs::read_to_string(Path::new(&session.path).join("session.json"))?;
    assert!(!metadata.contains("secret-test-only") && !metadata.contains("8082"));
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(feature = "web-api")]
#[tokio::test]
async fn provider_http_isolation_and_repeated_rebuilds() -> anyhow::Result<()> {
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use serde_json::Value;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut urls = vec![];
    let mut servers = vec![];
    for i in 0..2 {
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        urls.push(format!("http://{}/mock/v1", socket.local_addr()?));
        let tx = tx.clone();
        let app=Router::new().route("/mock/v1/chat/completions",post(move|headers:HeaderMap,Json(body):Json<Value>|async move{
            tx.send((i,headers.get("authorization").map(|v|v.to_str().unwrap().to_owned()),body["model"].clone())).unwrap();
            ([("content-type","text/event-stream")],"data: {\"choices\":[{\"delta\":{\"content\":\"pong\"}}]}\n\ndata: {\"choices\":[{\"finish_reason\":\"stop\",\"delta\":{}}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n")
        }));
        servers.push(tokio::spawn(async move {
            axum::serve(socket, app).await.unwrap()
        }));
    }
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
    let retrieval = format!("http://{}/tools", socket.local_addr()?);
    let app = Router::new().route(
        "/tools/search",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                tx.send((
                    2,
                    Some(headers["authorization"].to_str().unwrap().to_string()),
                    body["query"].clone(),
                ))
                .unwrap();
                Json(serde_json::json!({"results":[]}))
            },
        ),
    );
    servers.push(tokio::spawn(async move {
        axum::serve(socket, app).await.unwrap()
    }));
    let root = unique_temp_dir("provider-http");
    let cwd = root.join("project");
    std::fs::create_dir_all(&cwd)?;
    let doc = mink_config::parse_config_file(&format!(
        r#"
[provider]
default="a"
[providers.a]
base_url="{a}"
model="demo"
api_key="test-a"
[web.retrieval]
base_url="{retrieval}/"
api_key="test-r"
[providers.a.web]
client=true
[providers.b.web]
client=true
[providers.a.model_aliases]
demo="one"
[providers.b]
base_url="{b}"
model="demo"
auth="none"
image_input="on"
[providers.b.context]
max_context="128K"
context_reserve_tokens=16000
[providers.b.model_aliases]
demo="two"
[providers.c]
base_url="{a}"
model="demo"
api_key="test-c"
"#,
        a = urls[0],
        b = urls[1]
    ))?;
    let registry =
        Arc::new(Registry::new(root.clone(), "flash".into(), 1).with_provider_document(doc));
    let summary = registry.create("route", &cwd).await?;
    let id = &summary.id;
    let project = Some(summary.project_key.as_str());
    registry.open(id, project).await?;
    let current = || registry.active_runtime(id, project).unwrap().unwrap();
    let dir = Path::new(&summary.path);
    let history = || fs::read(dir.join("conversation.jsonl")).unwrap_or_default();
    for (target, port, auth, model) in [
        ("a", 0, Some("Bearer test-a"), "one"),
        ("b", 1, None, "two"),
        ("a", 0, Some("Bearer test-a"), "one"),
        ("c", 0, Some("Bearer test-c"), "demo"),
    ] {
        if current().handle().unwrap().provider_name() != Some(target) {
            let before = history();
            registry
                .switch_provider(id, project, target, None, &current().generation())
                .await
                .unwrap();
            assert_eq!(before, history());
        }
        assert!(rx.try_recv().is_err(), "switch issued a request");
        let handle = current().handle().unwrap();
        if target == "b" {
            assert_eq!(handle.context_window(), 128_000)
        }
        let outcome = handle.run_turn("ping").await?;
        assert_eq!(outcome.text, "pong", "{outcome:?}");
        let request = rx.try_recv()?;
        assert_eq!(request, (port, auth.map(str::to_owned), Value::from(model)));
        assert_eq!(handle.effective_web().client, target != "c");
        let result = handle.run_turn("/web-search isolated").await?;
        if target != "c" {
            assert!(result.text.contains("results"), "{result:?}");
            assert_eq!(
                rx.try_recv()?,
                (2, Some("Bearer test-r".into()), Value::from("isolated"))
            );
        } else {
            assert!(rx.try_recv().is_err());
        }
        assert!(!String::from_utf8_lossy(&history()).contains("Bearer test-r"));
    }
    let before = history();
    let cycles = if std::env::var_os("MINK_TEST_PROVIDER_STRESS").is_some() {
        100
    } else {
        2
    };
    let sample = |cycle| {
        if cycles == 100 {
            let tasks = tokio::runtime::Handle::current()
                .metrics()
                .num_alive_tasks();
            let descriptors = std::fs::read_dir("/dev/fd").map(|f| f.count()).ok();
            let rss = std::process::Command::new("ps")
                .args(["-o", "rss=", "-p", &std::process::id().to_string()])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|out| {
                    String::from_utf8(out.stdout)
                        .ok()?
                        .trim()
                        .parse::<usize>()
                        .ok()
                });
            eprintln!("cycles={cycle} tasks={tasks} fds={descriptors:?} rss_kib={rss:?}");
        }
    };
    sample(0);
    for cycle in 1..=cycles {
        for name in ["b", "a"] {
            let old = current();
            let weak = Arc::downgrade(&old);
            registry
                .switch_provider(id, project, name, None, &old.generation())
                .await
                .unwrap();
            drop(old);
            assert!(weak.upgrade().is_none());
        }
        if cycle % 25 == 0 {
            tokio::task::yield_now().await;
            sample(cycle);
        }
    }
    assert_eq!(history(), before);
    assert!(rx.try_recv().is_err());
    registry.close(id, project).await?;
    for _ in 0..2 {
        registry.open(id, project).await?;
        assert_eq!(current().handle().unwrap().provider_name(), Some("a"));
        registry.close(id, project).await?;
        let report = mink::runtime::SessionReader::new(dir.to_owned()).integrity_check()?;
        assert!(report.findings.is_empty(), "{report:?}");
        assert_eq!(history(), before);
    }
    for task in servers {
        task.abort();
    }
    fs::remove_dir_all(root)?;
    Ok(())
}

/// Each child terminates without unwinding, including while it still owns
/// the lease. The parent never shares a runtime or a cache with the child.
#[tokio::test]
async fn provider_process_exit_recovery() -> anyhow::Result<()> {
    let registry = |root: PathBuf| {
        let doc = mink_config::parse_config_file(
            r#"
[provider]
default="a"
[providers.a]
base_url="http://localhost:1"
model="one"
auth="none"
[providers.b]
base_url="http://localhost:2"
model="two"
auth="none"
"#,
        )
        .unwrap();
        Arc::new(Registry::new(root, "flash".into(), 1).with_provider_document(doc))
    };
    if let Some(root) = std::env::var_os("MINK_PROVIDER_CHILD_ROOT") {
        let root = PathBuf::from(root);
        let r = registry(root.clone());
        let s = r.create("provider-child", &root.join("cwd")).await?;
        r.open(&s.id, None).await?;
        let old = r.active_runtime(&s.id, None)?.unwrap();
        fs::write(root.join("identity"), &s.id)?;
        let result = r
            .switch_provider(&s.id, None, "b", None, &old.generation())
            .await;
        if std::env::var("MINK_PROVIDER_EXIT_AT").unwrap() == "fail" {
            assert!(result.is_err());
            assert_eq!(
                r.active_runtime(&s.id, None)?
                    .unwrap()
                    .handle()
                    .unwrap()
                    .provider_name(),
                Some("a")
            );
            std::process::exit(71)
        }
        panic!("missed exit point");
    }
    for point in [
        "admission",
        "shutdown",
        "handoff",
        "init",
        "before_commit",
        "after_commit",
        "publish",
        "rollback",
        "fail",
    ] {
        let root = unique_temp_dir(point);
        fs::create_dir_all(root.join("cwd"))?;
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "session::registry::tests::provider_process_exit_recovery",
            ])
            .env("MINK_PROVIDER_CHILD_ROOT", &root)
            .env("MINK_PROVIDER_EXIT_AT", point)
            .status()?;
        assert_eq!(status.code(), Some(71), "{point}");
        let r = registry(root.clone());
        let id = fs::read_to_string(root.join("identity"))?;
        for _ in 0..2 {
            r.open(&id, None).await?;
            let handle = r.active_runtime(&id, None)?.unwrap().handle().unwrap();
            let expected = if matches!(point, "after_commit" | "publish") {
                "b"
            } else {
                "a"
            };
            assert_eq!(handle.provider_name(), Some(expected), "{point}");
            let dir = handle.session_info().session_dir();
            r.close(&id, None).await?;
            let report = mink::runtime::SessionReader::new(dir).integrity_check()?;
            assert!(report.findings.is_empty(), "{point}: {report:?}");
        }
        fs::remove_dir_all(root)?;
    }
    Ok(())
}
