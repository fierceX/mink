use super::*;
use crate::session::paths::paths_for;

fn temp_home(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mink-session-meta-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[tokio::test]
async fn metadata_resolves_alias_and_id_prefix() {
    let home = temp_home("resolve");
    let cwd = home.join("workspace");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let paths = paths_for(&home, &cwd, "20260604-120000-abcd");
    tokio::fs::create_dir_all(&paths.session_dir).await.unwrap();
    ensure_metadata(
        &paths,
        &cwd,
        SessionSeed {
            alias: Some("feature-x".into()),
            title: Some("Feature X work".into()),
            first_prompt: Some("implement feature x".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        resolve_session_reference(&home, &cwd, "feature-x")
            .await
            .unwrap(),
        Some("20260604-120000-abcd".into())
    );
    assert_eq!(
        resolve_session_reference(&home, &cwd, "20260604")
            .await
            .unwrap(),
        Some("20260604-120000-abcd".into())
    );
    std::fs::write(
        paths.session_dir.join("session-format.json"),
        r#"{"version":1}"#,
    )
    .unwrap();
    let catalog = crate::runtime::session::SessionCatalog::new(&home, &cwd);
    assert!(catalog.resolve("feature-x").await.is_err());
    assert_eq!(
        catalog
            .resolve_read_only("feature-x")
            .await
            .unwrap()
            .unwrap()
            .path,
        paths.session_dir
    );
    assert!(catalog.list().await.unwrap().is_empty());
    let _ = tokio::fs::remove_dir_all(&home).await;
}

#[tokio::test]
async fn untitled_session_keeps_its_internal_alias_out_of_the_title() {
    let home = temp_home("untitled");
    let cwd = home.join("workspace");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let paths = paths_for(&home, &cwd, "20260604-120000-abcd");
    tokio::fs::create_dir_all(&paths.session_dir).await.unwrap();
    ensure_metadata(
        &paths,
        &cwd,
        SessionSeed {
            alias: Some("draft-abc".into()),
            untitled: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let metadata = read_metadata(&paths.metadata).await.unwrap().unwrap();
    assert_eq!(metadata.title, None);
    assert!(metadata.untitled);

    ensure_metadata(
        &paths,
        &cwd,
        SessionSeed {
            title: Some("fix the reconnect path".into()),
            first_prompt: Some("fix the reconnect path\nmore detail".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let metadata = read_metadata(&paths.metadata).await.unwrap().unwrap();
    assert_eq!(metadata.title.as_deref(), Some("fix the reconnect path"));
    assert!(!metadata.untitled);
    let _ = tokio::fs::remove_dir_all(&home).await;
}

#[tokio::test]
async fn metadata_resolves_sanitized_alias_reference() {
    let home = temp_home("resolve-sanitized");
    let cwd = home.join("workspace");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let paths = paths_for(&home, &cwd, "20260604-120000-abcd");
    tokio::fs::create_dir_all(&paths.session_dir).await.unwrap();
    ensure_metadata(
        &paths,
        &cwd,
        SessionSeed {
            alias: Some("feature-x".into()),
            title: Some("Feature X work".into()),
            first_prompt: Some("implement feature x".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    assert_eq!(
        resolve_session_reference(&home, &cwd, "feature x")
            .await
            .unwrap(),
        Some("20260604-120000-abcd".into())
    );
    let _ = tokio::fs::remove_dir_all(&home).await;
}

#[tokio::test]
async fn malformed_metadata_is_reported_without_overwrite() {
    let home = temp_home("malformed");
    let cwd = home.join("workspace");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let paths = paths_for(&home, &cwd, "20260604-120000-abcd");
    tokio::fs::create_dir_all(&paths.session_dir).await.unwrap();
    super::super::format::initialize(&paths.session_dir).unwrap();
    tokio::fs::write(&paths.metadata, "{not-json")
        .await
        .unwrap();
    tokio::fs::write(&paths.summary, "legacy summary\n")
        .await
        .unwrap();

    let error = list_project_sessions(&home, &cwd).await.unwrap_err();
    assert!(error.to_string().contains("corrupt session metadata"));
    assert_eq!(
        tokio::fs::read_to_string(&paths.metadata).await.unwrap(),
        "{not-json"
    );
    let _ = tokio::fs::remove_dir_all(&home).await;
}

#[tokio::test]
async fn ensure_metadata_rejects_malformed_file_without_overwrite() {
    let home = temp_home("recover");
    let cwd = home.join("workspace");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let paths = paths_for(&home, &cwd, "20260604-120000-abcd");
    tokio::fs::create_dir_all(&paths.session_dir).await.unwrap();
    super::super::format::initialize(&paths.session_dir).unwrap();
    tokio::fs::write(&paths.metadata, "{not-json")
        .await
        .unwrap();

    let error = ensure_metadata(
        &paths,
        &cwd,
        SessionSeed {
            alias: Some("feature-x".into()),
            title: Some("Feature X work".into()),
            first_prompt: None,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("corrupt session metadata"));
    assert_eq!(
        tokio::fs::read_to_string(&paths.metadata).await.unwrap(),
        "{not-json"
    );
    let _ = tokio::fs::remove_dir_all(&home).await;
}

#[test]
fn title_from_prompt_uses_first_non_empty_line() {
    assert_eq!(
        title_from_prompt("\n  fix session naming\nmore").as_deref(),
        Some("fix session naming")
    );
}

#[test]
fn sanitize_alias_rejects_path_like_names() {
    assert_eq!(sanitize_alias("../x"), None);
    assert_eq!(sanitize_alias("."), None);
    assert_eq!(sanitize_alias(".."), None);
    assert_eq!(sanitize_alias(" . "), None);
    assert_eq!(sanitize_alias("feature x").as_deref(), Some("feature-x"));
}

#[test]
fn legacy_subagent_metadata_deserializes_without_new_anchor_fields() {
    let raw = r#"{
        "id": "sub_legacy",
        "created_at": "2026-10-01T00:00:00Z",
        "updated_at": "2026-10-01T00:00:01Z",
        "cwd": "/workspace",
        "parent": "root_1",
        "subagent": {
            "version": 1,
            "origin": "sub_agent",
            "mode": "fresh",
            "label": "legacy",
            "depth": 1
        }
    }"#;
    let parsed: SessionMetadata = serde_json::from_str(raw).unwrap();
    let sub = parsed.subagent.as_ref().unwrap();
    assert_eq!(sub.root_session_id, None);
    assert_eq!(sub.parent_turn_id, None);
    assert_eq!(sub.parent_tool_use_id, None);
    assert_eq!(sub.fork_start_seq, None);
    let roundtrip = serde_json::to_value(&parsed).unwrap();
    assert!(roundtrip["subagent"].get("root_session_id").is_none());
    assert!(roundtrip["subagent"].get("parent_turn_id").is_none());
    assert!(roundtrip["subagent"].get("parent_tool_use_id").is_none());
    assert!(roundtrip["subagent"].get("fork_start_seq").is_none());
}

#[test]
fn failed_initial_metadata_write_never_leaves_orphaned_session_or_format_file() {
    let dir = temp_home("rollback-format");
    std::fs::create_dir_all(&dir).unwrap();
    let metadata_path = dir.join("session.json");
    let format_path = dir.join("session-format.json");
    let mut saw_format_rollback = false;
    for nth in 1..=20 {
        let _ = std::fs::remove_file(&metadata_path);
        let _ = std::fs::remove_file(&format_path);
        let (result, stage) = crate::session::faults::inject(nth, false, || {
            write_owned_metadata_files(&dir, &metadata_path, b"{\"id\":\"s\"}\n", true)
        });
        if stage.is_none() {
            result.unwrap();
            assert!(format_path.is_file());
            assert!(metadata_path.is_file());
            break;
        }
        assert!(result.is_err(), "fault stage {:?} must fail", stage);
        if nth > 5 {
            saw_format_rollback = true;
        }
        assert!(
            !format_path.exists(),
            "fault at nth={nth} ({:?}) left orphaned session-format.json",
            stage
        );
        assert!(
            !metadata_path.exists(),
            "fault at nth={nth} ({:?}) left orphaned session.json",
            stage
        );
    }
    assert!(
        saw_format_rollback,
        "expected to cover session.json failure after format::initialize"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn reserve_publishes_marked_directory_exclusively() {
    let home = temp_home("reserve-publish");
    let cwd = home.join("project");
    let paths = paths_for(&home, &cwd, "fresh");

    reserve_session_directory(&paths.session_dir).unwrap();
    assert!(paths.session_dir.join(INITIALIZING).is_file());

    assert!(reserve_session_directory(&paths.session_dir).is_err());
    assert!(paths.session_dir.join(INITIALIZING).is_file());
    std::fs::remove_dir_all(home).unwrap();
}

#[cfg(target_os = "freebsd")]
#[test]
fn missing_renameat2_symbol_reports_unsupported() {
    assert!(renameat2_symbol(c"mink_missing_renameat2_symbol").is_none());
    let from = std::ffi::CString::new("unused-from").unwrap();
    let to = std::ffi::CString::new("unused-to").unwrap();
    let error = call_freebsd_renameat2(None, &from, &to).unwrap_err();
    let io = error.downcast_ref::<std::io::Error>().unwrap();
    assert_eq!(io.kind(), std::io::ErrorKind::Unsupported);
}

#[cfg(unix)]
#[tokio::test]
async fn locked_publish_fallback_publishes_exclusively_and_rejects_empty_destination() {
    let home = temp_home("reserve-locked-fallback");
    let cwd = home.join("project");
    let fresh = paths_for(&home, &cwd, "fresh");
    let staging1 = fresh
        .base_dir
        .join(format!("{STAGING}10-20261227-123456-11111111"));
    std::fs::create_dir_all(&staging1).unwrap();
    std::fs::File::create_new(staging1.join(INITIALIZING)).unwrap();

    publish_reservation_locked(&staging1, &fresh.session_dir).unwrap();
    assert!(fresh.session_dir.join(INITIALIZING).is_file());
    assert!(fresh.base_dir.join("..mink-publish.lock").is_file());

    // Publishing again to the same destination must fail with AlreadyExists.
    let staging2 = fresh
        .base_dir
        .join(format!("{STAGING}11-20261227-123456-22222222"));
    std::fs::create_dir_all(&staging2).unwrap();
    std::fs::File::create_new(staging2.join(INITIALIZING)).unwrap();
    let err = publish_reservation_locked(&staging2, &fresh.session_dir).unwrap_err();
    let io = err.downcast_ref::<std::io::Error>().unwrap();
    assert_eq!(io.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(staging2.join(INITIALIZING).is_file());

    // An existing empty unmarked directory must also be rejected without overwriting.
    let empty_dst = paths_for(&home, &cwd, "empty");
    std::fs::create_dir_all(&empty_dst.session_dir).unwrap();
    let err = publish_reservation_locked(&staging2, &empty_dst.session_dir).unwrap_err();
    let io = err.downcast_ref::<std::io::Error>().unwrap();
    assert_eq!(io.kind(), std::io::ErrorKind::AlreadyExists);
    assert!(!empty_dst.session_dir.join(INITIALIZING).exists());

    // Clean up empty unmarked directory so listing verifies lock file is ignored.
    std::fs::remove_dir(&empty_dst.session_dir).unwrap();
    assert!(list_project_sessions(&home, &cwd).await.unwrap().is_empty());
    std::fs::remove_dir_all(home).unwrap();
}

#[tokio::test]
async fn unpublished_staging_does_not_mask_unmarked_destination() {
    let home = temp_home("reserve-atomic");
    let cwd = home.join("project");
    let paths = paths_for(&home, &cwd, "existing");
    let staging = paths
        .base_dir
        .join(format!("{STAGING}1-20261218-123456-12345678"));
    std::fs::create_dir_all(&staging).unwrap();
    assert!(list_project_sessions(&home, &cwd).await.unwrap().is_empty());
    std::fs::create_dir(&paths.session_dir).unwrap();
    assert!(reserve_session_directory(&paths.session_dir).is_err());
    assert!(!paths.session_dir.join(INITIALIZING).exists());
    assert!(list_project_sessions(&home, &cwd).await.is_err());
    std::fs::remove_dir_all(home).unwrap();
}
