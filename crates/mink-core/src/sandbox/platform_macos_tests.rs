use super::*;

#[test]
fn sandbox_profile_allows_dev_null_writes() {
    let config = SandboxConfig {
        write_dirs: Vec::new(),
        ..SandboxConfig::default()
    };
    let profile = build_sb_profile(
        &config,
        Path::new("/bin/echo"),
        Path::new("/tmp/mink-work"),
        true,
        None,
    );
    assert!(
        profile.contains(r#"(allow file-write* (literal "/dev/null"))"#),
        "{profile}"
    );
}

#[test]
fn resolve_dir_removes_curdir_segments_for_relative_paths() {
    let cwd = Path::new("/tmp/mink-work");

    let resolved = resolve_dir("./qa_cache/./session", cwd);

    assert_eq!(resolved, "/tmp/mink-work/qa_cache/session");
    assert!(!resolved.contains("/./"));
}

#[test]
fn resolve_dir_removes_curdir_segments_for_absolute_paths() {
    let cwd = Path::new("/tmp/mink-work");

    let resolved = resolve_dir("/tmp/./qa_cache/./session", cwd);

    assert_eq!(resolved, "/tmp/qa_cache/session");
    assert!(!resolved.contains("/./"));
}

#[test]
fn resolve_dir_preserves_parent_segments() {
    let cwd = Path::new("/tmp/mink-work/current");

    let resolved = resolve_dir("../qa_cache/./session", cwd);

    assert_eq!(resolved, "/tmp/mink-work/current/../qa_cache/session");
}

#[test]
fn sandbox_profile_normalizes_write_dir_subpaths() {
    let config = SandboxConfig {
        write_dirs: vec!["./qa_cache/./session".into(), "/tmp/./absolute".into()],
        ..SandboxConfig::default()
    };
    let cwd = Path::new("/tmp/mink-work");

    let profile = build_sb_profile(&config, Path::new("/bin/echo"), cwd, true, None);

    assert!(profile.contains(r#"(allow file-write* (subpath "/tmp/mink-work/qa_cache/session"))"#));
    assert!(profile.contains(r#"(allow file-write* (subpath "/tmp/absolute"))"#));
    assert!(!profile.contains("/./"));
}

#[test]
fn sandbox_profile_includes_canonical_write_dir_variant() {
    // `/tmp` is a symlink to `/private/tmp` on macOS; sandbox-exec matches the
    // canonical path, so the resolved variant must be present as well.
    let config = SandboxConfig {
        write_dirs: vec!["/tmp/bench-workspace".into()],
        ..SandboxConfig::default()
    };
    let cwd = Path::new("/tmp/mink-work");

    let profile = build_sb_profile(&config, Path::new("/bin/echo"), cwd, true, None);

    let canonical = std::fs::canonicalize("/tmp")
        .map(|path| path.join("bench-workspace"))
        .unwrap_or_else(|_| PathBuf::from("/private/tmp/bench-workspace"));
    assert!(
        profile.contains(&format!(
            "(allow file-write* (subpath \"{}\"))",
            canonical.display()
        )),
        "{profile}"
    );
}

#[test]
fn sandbox_profile_includes_canonical_temp_dir_variant() {
    let config = SandboxConfig {
        write_dirs: vec!["/tmp/workspace".into()],
        ..SandboxConfig::default()
    };
    let profile = build_sb_profile(
        &config,
        Path::new("/bin/echo"),
        Path::new("/tmp/mink-work"),
        true,
        None,
    );

    if let Ok(canonical) = std::fs::canonicalize(std::env::temp_dir()) {
        assert!(
            profile.contains(&format!(
                "(allow file-write* (subpath \"{}\"))",
                canonical.display()
            )),
            "{profile}"
        );
    }
}

#[test]
fn sandbox_profile_allows_custom_mink_home_root() {
    let config = SandboxConfig {
        write_dirs: vec!["/tmp/workspace".into()],
        ..SandboxConfig::default()
    };
    let cwd = Path::new("/tmp/mink-work");

    let profile = build_sb_profile_with_env(
        &config,
        cwd,
        "/Users/alice",
        Some("/srv/mink-home/./tenant-a"),
        true,
        None,
    );

    assert!(
        profile.contains(r#"(allow file-write* (subpath "/srv/mink-home/tenant-a"))"#),
        "{profile}"
    );
    assert!(
        !profile.contains(r#"(allow file-write* (subpath "/Users/alice"))"#),
        "{profile}"
    );
}

#[test]
fn sandbox_profile_keeps_home_scope_narrow_when_mink_home_is_home() {
    let config = SandboxConfig {
        write_dirs: vec!["/tmp/workspace".into()],
        ..SandboxConfig::default()
    };
    let cwd = Path::new("/tmp/mink-work");

    let profile = build_sb_profile_with_env(
        &config,
        cwd,
        "/Users/alice",
        Some("/Users/alice"),
        true,
        None,
    );

    assert!(
        profile.contains(r#"(allow file-write* (subpath "/Users/alice/.mink"))"#),
        "{profile}"
    );
    assert!(
        !profile.contains(r#"(allow file-write* (subpath "/Users/alice"))"#),
        "{profile}"
    );
}

#[test]
fn sandbox_profile_resolves_relative_mink_home_from_cwd() {
    let config = SandboxConfig {
        write_dirs: vec!["/tmp/workspace".into()],
        ..SandboxConfig::default()
    };
    let cwd = Path::new("/tmp/mink-work");

    let profile = build_sb_profile_with_env(
        &config,
        cwd,
        "/Users/alice",
        Some("./service-home"),
        true,
        None,
    );

    assert!(
        profile.contains(r#"(allow file-write* (subpath "/tmp/mink-work/service-home"))"#),
        "{profile}"
    );
    assert!(!profile.contains("/./"));
}

#[test]
fn sandbox_profile_denies_writes_even_when_write_dirs_is_empty() {
    let config = SandboxConfig {
        enabled: true,
        write_dirs: Vec::new(),
        allow_network: true,
        ..SandboxConfig::default()
    };
    let profile = build_sb_profile_with_env(
        &config,
        Path::new("/tmp/work"),
        "/Users/alice",
        None,
        true,
        None,
    );
    assert!(
        profile.contains(r#"(deny file-write* (subpath "/"))"#),
        "empty write_dirs must still deny global writes: {profile}"
    );
    assert!(
        !profile.contains("(deny network*)"),
        "allow_network=true must not deny network: {profile}"
    );
}

#[test]
fn sandbox_profile_denies_network_when_disallowed() {
    let config = SandboxConfig {
        enabled: true,
        allow_network: false,
        ..SandboxConfig::default()
    };
    let profile = build_sb_profile_with_env(
        &config,
        Path::new("/tmp/work"),
        "/Users/alice",
        None,
        true,
        None,
    );
    assert!(
        profile.contains("(deny network*)"),
        "allow_network=false must emit (deny network*): {profile}"
    );
}

#[test]
fn sandbox_profile_escapes_quotes_and_backslashes_in_paths() {
    let config = SandboxConfig {
        enabled: true,
        write_dirs: vec![r#"/tmp/weird"dir\sub"#.into()],
        ..SandboxConfig::default()
    };
    let profile = build_sb_profile_with_env(
        &config,
        Path::new("/tmp/work"),
        "/Users/alice",
        None,
        true,
        None,
    );
    assert!(
        profile.contains(r#"(allow file-write* (subpath "/tmp/weird\"dir\\sub"))"#),
        "SBPL special characters must be escaped: {profile}"
    );
}

#[test]
fn child_sandbox_profile_omits_session_storage_writes() {
    let config = SandboxConfig {
        enabled: true,
        write_dirs: vec!["/tmp/workspace".into()],
        ..SandboxConfig::default()
    };
    let cwd = Path::new("/tmp/mink-work");
    let profile = build_sb_profile_with_env(
        &config,
        cwd,
        "/Users/alice",
        Some("/srv/mink-home"),
        false,
        None,
    );
    assert!(
        profile.contains(r#"(allow file-write* (subpath "/tmp/workspace"))"#),
        "{profile}"
    );
    assert!(
        !profile.contains("/srv/mink-home"),
        "child PTC sandbox must not allow writing MINK_HOME: {profile}"
    );
    assert!(
        !profile.contains("/tmp/mink-work/.mink"),
        "child PTC sandbox must not allow writing .mink: {profile}"
    );
}

#[test]
fn sandbox_path_variants_canonicalize_multilevel_nonexistent_paths_and_collapse_parent() {
    let variants =
        sandbox_path_variants(Path::new("/tmp/nonexistent-lvl1/sub/../nonexistent-lvl2"));
    let canonical_tmp = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
    let expected = canonical_tmp
        .join("nonexistent-lvl1")
        .join("nonexistent-lvl2");
    assert!(
        variants
            .iter()
            .any(|v| v == &expected.display().to_string()),
        "expected canonical multi-level variant {} in {variants:?}",
        expected.display()
    );
}

#[test]
fn sandbox_profile_allows_bridge_uds_and_denies_bridge_dir_writes() {
    let config = SandboxConfig {
        enabled: true,
        allow_network: false,
        ..SandboxConfig::default()
    };
    let bridge_dir = Path::new("/tmp/mb-test-deadbeef");
    let bridge_sock = bridge_dir.join("s");
    let profile = build_sb_profile_with_env(
        &config,
        Path::new("/tmp/work"),
        "/Users/alice",
        None,
        true,
        Some((bridge_dir, &bridge_sock)),
    );
    let deny_tmp_pos = profile
        .find(r#"(allow file-write* (subpath "/tmp"))"#)
        .unwrap();
    let deny_bridge_pos = profile
        .find(r#"(deny file-write* (subpath "/tmp/mb-test-deadbeef"))"#)
        .expect("bridge dir write must be denied");
    assert!(
        deny_bridge_pos > deny_tmp_pos,
        "bridge dir deny must come after /tmp allow: {profile}"
    );
    let deny_net_pos = profile.find("(deny network*)").unwrap();
    let allow_uds_pos = profile
        .find(r#"(allow network-outbound (remote unix-socket (path-literal "/tmp/mb-test-deadbeef/s")))"#)
        .expect("bridge socket outbound must be allowed");
    assert!(
        allow_uds_pos > deny_net_pos,
        "bridge UDS allow must come after (deny network*): {profile}"
    );
    let canonical_tmp = std::fs::canonicalize("/tmp").unwrap_or_else(|_| PathBuf::from("/tmp"));
    let canonical_sock = canonical_tmp.join("mb-test-deadbeef").join("s");
    assert!(
        profile.contains(&format!(
            r#"(allow network-outbound (remote unix-socket (path-literal "{}")))"#,
            canonical_sock.display()
        )),
        "canonical bridge UDS path must be allowed: {profile}"
    );
}

#[test]
fn sandbox_profile_omits_bridge_rules_when_network_allowed() {
    let config = SandboxConfig {
        enabled: true,
        allow_network: true,
        ..SandboxConfig::default()
    };
    let bridge_dir = Path::new("/tmp/mb-test-allowed");
    let bridge_sock = bridge_dir.join("s");
    let profile = build_sb_profile_with_env(
        &config,
        Path::new("/tmp/work"),
        "/Users/alice",
        None,
        true,
        Some((bridge_dir, &bridge_sock)),
    );
    assert!(!profile.contains("mb-test-allowed"), "{profile}");
}
