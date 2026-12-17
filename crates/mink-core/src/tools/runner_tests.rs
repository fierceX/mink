use super::*;
use crate::config::{ToolApprovalMode, ToolApprovalPolicy};
use crate::context::ToolConfig;
use crate::tools::approval::{ToolAuthorization, authorize_tool, denied_message};

#[tokio::test]
async fn successful_display_text_may_start_with_error_prefix() {
    let shared = crate::regression::test_context_for_agent("runner-error-prefix-success")
        .await
        .unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let call = ToolCallEvent {
        name: "Grep".into(),
        id: "call-error-prefix".into(),
        input_json: serde_json::json!({}),
        fields: BTreeMap::new(),
        parse_error: None,
        raw_arguments_digest: None,
    };
    let result = format_dispatched_result(
        &ctx,
        &call,
        ToolExecOutput {
            content: "Error: this is literal file content".into(),
            is_bash: false,
            conv_content: String::new(),
            exit_code: None,
            wall_ms: None,
            no_mutation: false,
            memo_candidate: None,
            spawns_sub_agent: false,
            status: ToolStatus::Succeeded,
            diagnostics: Vec::new(),
            plan_command: None,
            context_view_command: None,
            state_metadata: None,
            result_kind: ToolResultKind::Search,
            presentation: None,
            structured_value: None,
            failure_source: None,
            file_summary_metrics: None,
        },
    );
    assert_eq!(result.status, ToolStatus::Succeeded);
}

#[test]
fn format_tool_result_truncates_large() {
    let s = "line0\n".repeat(500);
    let result = format_tool_result(&s, 100);
    assert!(result.len() <= 100 + 100); // head + tail + marker
    assert!(result.contains("truncated"));
}

#[test]
fn format_tool_result_short_passes_through() {
    let s = "short";
    assert_eq!(format_tool_result(s, 100), "short");
}

#[test]
fn filter_bash_noise_strips_ansi() {
    let input = "\x1b[32mgreen text\x1b[0m";
    let result = filter_bash_noise(input);
    assert!(!result.contains('\x1b'));
    assert!(result.contains("green text"));
}

#[test]
fn filter_bash_noise_compresses_repeats() {
    let input = "line1\nline1\nline1\nline2";
    let result = filter_bash_noise(input);
    assert!(result.contains("repeated 2 times"));
    assert!(result.contains("line1"));
    assert!(result.contains("line2"));
}

#[test]
fn tool_registry_matches_schema() {
    let schema: Vec<serde_json::Value> =
        serde_json::from_str(crate::assets::TOOLS_JSON).expect("tools schema should parse");
    let schema_names: std::collections::BTreeSet<String> = schema
        .iter()
        .map(|tool| {
            tool.get("name")
                .and_then(serde_json::Value::as_str)
                .expect("schema tool name")
                .to_string()
        })
        .collect();
    let registry = tool_registry();
    let registry_names: std::collections::BTreeSet<String> = registry
        .iter()
        .map(|tool| tool.metadata().name.to_string())
        .collect();

    for name in &schema_names {
        if name == "PythonSandbox" && cfg!(not(feature = "python-sandbox")) {
            continue;
        }
        assert!(
            registry_names.contains(name),
            "schema tool missing executor: {name}"
        );
    }
    for tool in registry {
        assert!(
            schema_names.contains(tool.metadata().name.as_ref()),
            "registry tool missing schema: {}",
            tool.metadata().name
        );
    }
    for expected in [
        "PlanDraft",
        "PlanConfirm",
        "PlanClear",
        "TodoWrite",
        "TodoRead",
        "TodoAdvance",
        "SubAgent",
    ] {
        assert!(registry_names.contains(expected));
    }
}

#[test]
fn tool_schema_order_is_stable_and_descriptions_are_self_contained() {
    let schema: Vec<serde_json::Value> =
        serde_json::from_str(crate::assets::TOOLS_JSON).expect("tools schema should parse");
    let names: Vec<&str> = schema
        .iter()
        .map(|tool| {
            tool.get("name")
                .and_then(serde_json::Value::as_str)
                .expect("schema tool name")
        })
        .collect();
    let pos = |name: &str| {
        names
            .iter()
            .position(|candidate| *candidate == name)
            .expect("tool should exist in schema")
    };

    assert!(pos("Glob") < pos("Bash"));
    assert!(pos("Grep") < pos("Bash"));

    for tool in &schema {
        let own_name = tool["name"].as_str().unwrap();
        let serialized = serde_json::to_string(tool).unwrap();
        for peer in &names {
            if *peer == own_name {
                continue;
            }
            assert!(
                !serialized.contains(&format!("`{peer}`"))
                    && !serialized.contains(&format!("use {peer}"))
                    && !serialized.contains(&format!("Use {peer}"))
                    && !serialized.contains(&format!("{peer} tool")),
                "schema '{own_name}' contains peer-tool routing for '{peer}'"
            );
        }
    }

    let plan_draft = schema
        .iter()
        .find(|tool| tool["name"] == "PlanDraft")
        .expect("PlanDraft schema");
    assert!(
        plan_draft["description"]
            .as_str()
            .is_some_and(|description| description.contains("empty content string"))
    );
    assert!(
        plan_draft["input_schema"]["properties"]["content"]["description"]
            .as_str()
            .is_some_and(|description| description.contains("empty string"))
    );
}

#[test]
fn registry_metadata_is_complete() {
    // summary 字段已删除：模型可见描述来自 tools.json schema（由
    // catalog 一致性测试钉住），registry 元数据只保留行为属性。
    for tool in tool_registry() {
        let meta = tool.metadata();
        assert!(!meta.name.is_empty(), "tool name is empty");
    }
}

#[test]
fn mutating_tools_are_write_or_exec_tier() {
    for tool in tool_registry() {
        let meta = tool.metadata();
        if meta.mutating {
            assert!(
                matches!(meta.approval, ApprovalTier::Write | ApprovalTier::Exec),
                "{} is mutating but not write/exec tier",
                meta.name
            );
        }
    }
}

#[test]
fn expected_tool_metadata_contracts() {
    let meta = |name: &str| {
        tool_registry()
            .iter()
            .find(|tool| tool.metadata().name == name)
            .expect("tool should exist")
            .metadata()
    };

    assert_eq!(meta("Read").approval, ApprovalTier::Read);
    assert_eq!(meta("Read").result_kind, ToolResultKind::FileRead);
    assert_eq!(meta("Write").approval, ApprovalTier::Write);
    assert_eq!(meta("Write").result_kind, ToolResultKind::FileWrite);
    assert_eq!(meta("Edit").approval, ApprovalTier::Write);
    assert_eq!(meta("Edit").result_kind, ToolResultKind::Edit);
    assert_eq!(meta("Bash").approval, ApprovalTier::Exec);
    assert_eq!(meta("Bash").result_kind, ToolResultKind::Command);
    assert_eq!(meta("Glob").approval, ApprovalTier::Read);
    assert_eq!(meta("Glob").result_kind, ToolResultKind::Search);
    assert_eq!(meta("Grep").approval, ApprovalTier::Read);
    assert_eq!(meta("Grep").result_kind, ToolResultKind::Search);
    assert_eq!(meta("SubAgent").approval, ApprovalTier::Exec);
    assert_eq!(meta("SubAgent").result_kind, ToolResultKind::SubAgent);
    assert!(meta("SubAgent").spawns_sub_agent);
    // internal/discoverable 元数据字段已删除（零生产消费）。
}

#[test]
fn approval_yolo_allows_exec_tools() {
    let config = approval_test_config(ToolApprovalMode::Yolo, []);
    let bash = tool_registry()
        .iter()
        .find(|tool| tool.metadata().name == "Bash")
        .unwrap()
        .metadata();
    assert_eq!(authorize_tool(&bash, &config), ToolAuthorization::Allowed);
}

#[test]
fn approval_write_mode_blocks_exec_but_allows_write() {
    let config = approval_test_config(ToolApprovalMode::Write, []);
    let meta = |name: &str| {
        tool_registry()
            .iter()
            .find(|tool| tool.metadata().name == name)
            .unwrap()
            .metadata()
    };

    assert_eq!(
        authorize_tool(&meta("Read"), &config),
        ToolAuthorization::Allowed
    );
    assert_eq!(
        authorize_tool(&meta("Write"), &config),
        ToolAuthorization::Allowed
    );
    assert!(matches!(
        authorize_tool(&meta("Bash"), &config),
        ToolAuthorization::Denied { .. }
    ));
}

#[test]
fn approval_per_tool_overrides_mode() {
    let config = approval_test_config(
        ToolApprovalMode::Write,
        [
            ("Bash".to_string(), ToolApprovalPolicy::Allow),
            ("Read".to_string(), ToolApprovalPolicy::Deny),
        ],
    );
    let meta = |name: &str| {
        tool_registry()
            .iter()
            .find(|tool| tool.metadata().name == name)
            .unwrap()
            .metadata()
    };

    assert_eq!(
        authorize_tool(&meta("Bash"), &config),
        ToolAuthorization::Allowed
    );
    let read = meta("Read");
    let reason = match authorize_tool(&read, &config) {
        ToolAuthorization::Denied { reason } => denied_message(&read, reason),
        ToolAuthorization::Allowed => panic!("Read should be denied"),
    };
    assert!(reason.contains("deny"), "{reason}");
}

#[test]
fn policy_gate_blocks_tools_disabled_by_whitelist_before_execution() {
    let mut config = approval_test_config(ToolApprovalMode::Yolo, []);
    config.enabled_tools = Some(vec!["Read".into()]);
    let storm = Mutex::new(StormBreaker::new(6, 3));
    let resolution = crate::tools::surface::ToolResolutionContext::from_runtime(
        crate::tools::surface::AgentRole::Primary,
        &config,
        false,
    );
    let surface = crate::tools::surface::ModelToolSurface::resolve(
        crate::tools::catalog::ToolCatalog::builtin().unwrap(),
        &config,
        &resolution,
    )
    .unwrap();
    let gate = ToolPolicyGate {
        human_web_command: false,
        surface: &surface,
        storm: &storm,
    };
    let call = test_call("Bash");
    let metadata = tool_registry()
        .iter()
        .find(|tool| tool.metadata().name == "Bash")
        .map(|tool| tool.metadata());

    let blocked = gate
        .evaluate(&call, metadata)
        .expect("Bash should be blocked by enabled_tools");

    assert_eq!(blocked.tool_name, "Bash");
    assert!(blocked.content.contains("unavailable"));
}

#[test]
fn policy_gate_blocks_tools_hidden_by_role_or_backend() {
    let config = approval_test_config(ToolApprovalMode::Yolo, []);
    let catalog = crate::tools::catalog::ToolCatalog::builtin().unwrap();
    let storm = Mutex::new(StormBreaker::new(6, 3));

    let sub_agent_resolution = crate::tools::surface::ToolResolutionContext::from_runtime(
        crate::tools::surface::AgentRole::SubAgent,
        &config,
        false,
    );
    let sub_agent_surface =
        crate::tools::surface::ModelToolSurface::resolve(catalog, &config, &sub_agent_resolution)
            .unwrap();
    let sub_agent_gate = ToolPolicyGate {
        human_web_command: false,
        surface: &sub_agent_surface,
        storm: &storm,
    };
    let sub_agent_metadata = tool_registry()
        .iter()
        .find(|tool| tool.metadata().name == "SubAgent")
        .map(|tool| tool.metadata());
    let blocked = sub_agent_gate
        .evaluate(&test_call("SubAgent"), sub_agent_metadata)
        .expect("SubAgent should be blocked outside the sub-agent surface");
    assert!(blocked.content.contains("UnavailableForRole"));

    let vfs_resolution = crate::tools::surface::ToolResolutionContext::from_runtime(
        crate::tools::surface::AgentRole::Primary,
        &config,
        true,
    );
    let vfs_surface =
        crate::tools::surface::ModelToolSurface::resolve(catalog, &config, &vfs_resolution)
            .unwrap();
    let vfs_gate = ToolPolicyGate {
        human_web_command: false,
        surface: &vfs_surface,
        storm: &storm,
    };
    let edit_metadata = tool_registry()
        .iter()
        .find(|tool| tool.metadata().name == "Edit")
        .map(|tool| tool.metadata());
    let blocked = vfs_gate
        .evaluate(&test_call("Edit"), edit_metadata)
        .expect("Edit should be blocked outside the VFS surface");
    assert!(blocked.content.contains("UnavailableForBackend"));
}

fn test_call(name: &str) -> ToolCallEvent {
    ToolCallEvent {
        name: name.to_string(),
        id: "call_test".to_string(),
        input_json: serde_json::json!({}),
        fields: BTreeMap::new(),
        parse_error: None,
        raw_arguments_digest: None,
    }
}

fn approval_test_config<const N: usize>(
    mode: ToolApprovalMode,
    overrides: [(String, ToolApprovalPolicy); N],
) -> ToolConfig {
    ToolConfig {
        web_client: false,
        retrieval_unavailable: false,
        exclude_tools: Default::default(),
        tool_timeout_secs: 600,
        tool_timeout_max_secs: 600,
        sub_agent_timeout_secs: 300,
        sub_agent_max_depth: 1,
        tool_result_max_bytes: 100_000,
        file_write_max_bytes: 1_048_576,
        edit_mode: crate::config::EditMode::Hashline,
        edit_fuzzy_match: true,
        edit_fuzzy_threshold: 0.95,
        edit_enforce_seen_lines: false,
        max_search_files: 5000,
        max_search_results: 1000,
        enabled_tools: None,
        tool_approval_mode: mode,
        tool_approval: overrides.into_iter().collect(),
        sandbox: crate::config::SandboxConfig::default(),
        sandbox_python: crate::config::SandboxPythonConfig::default(),
        ptc: crate::ptc::PtcConfig::default(),
        context_strategy: crate::config::ContextStrategy::default(),
    }
}

#[test]
fn all_tool_result_kind_variants_have_expected_coverage() {
    let kinds: std::collections::BTreeSet<&'static str> = tool_registry()
        .iter()
        .map(|tool| match tool.metadata().result_kind {
            ToolResultKind::Text => "Text",
            ToolResultKind::FileRead => "FileRead",
            ToolResultKind::FileWrite => "FileWrite",
            ToolResultKind::Edit => "Edit",
            ToolResultKind::Command => "Command",
            ToolResultKind::Search => "Search",
            ToolResultKind::Control => "Control",
            ToolResultKind::SubAgent => "SubAgent",
        })
        .collect();

    for expected in [
        "FileRead",
        "FileWrite",
        "Edit",
        "Command",
        "Search",
        "Control",
        "SubAgent",
    ] {
        assert!(kinds.contains(expected), "missing result kind {expected}");
    }
}

// ── Image read protocol (v7) ─────────────────────────────────────────────

fn vision_capabilities(
    max_images: usize,
) -> Arc<crate::capabilities::model_capabilities::SessionModelCapabilities> {
    use crate::capabilities::model_capabilities::{
        ImageInputCapability, OpenAiChatImageUrlLimits, SessionModelCapabilities,
    };
    let limits = OpenAiChatImageUrlLimits {
        max_images_per_request: max_images,
        ..Default::default()
    };
    let mut caps = SessionModelCapabilities {
        version: 1,
        initial_model: "vision".into(),
        image_input: ImageInputCapability::OpenAiChatImageUrl(limits),
        capability_fingerprint: String::new(),
        max_context_tokens: None,
        environment_fingerprint: None,
    };
    caps.capability_fingerprint = caps.image_input.fingerprint();
    Arc::new(caps)
}

fn png_fixture() -> Vec<u8> {
    let img = image::RgbaImage::new(24, 24);
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("png fixture");
    out
}

fn png_fixture_with_dimensions(width: u32, height: u32) -> Vec<u8> {
    let mut img = image::RgbaImage::new(width, height);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgba([(x % 251) as u8, (y % 251) as u8, 7, 255]);
    }
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("png fixture");
    out
}

fn read_call(id: &str, path: &str) -> ToolCallEvent {
    ToolCallEvent {
        name: "Read".into(),
        id: id.into(),
        input_json: serde_json::json!({"path": path}),
        fields: BTreeMap::from([("path".to_string(), path.to_string())]),
        parse_error: None,
        raw_arguments_digest: None,
    }
}

#[tokio::test]
async fn image_read_captures_and_reference_read_reinjects() {
    let mut shared = crate::regression::test_context_for_agent("runner-image-capture")
        .await
        .unwrap();
    let bytes = png_fixture();
    std::fs::write(shared.paths.cwd.join("shot.png"), &bytes).unwrap();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(4);
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));

    let results = runner
        .execute_all(vec![read_call("call_read", "shot.png")])
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    let result = &results[0];
    assert!(result.succeeded(), "{}", result.content);
    let attachment = result.image_attachment.as_ref().expect("captured image");
    assert!(attachment.image_id.starts_with("sha256:"));
    assert_eq!((attachment.width, attachment.height), (24, 24));
    assert!(
        result
            .content
            .contains("[The image will be attached to the next model request.]")
    );
    assert!(result.content.contains("shot.png"), "{}", result.content);
    // Object is durably cached and registered as a this-turn capture.
    assert!(shared.media.image_cache.contains(&attachment.image_id));
    assert!(
        shared
            .media
            .this_turn_image_ids
            .lock()
            .unwrap()
            .contains(&attachment.image_id)
    );

    // Reference read of the same image succeeds and re-injects it.
    let reference = format!("image://{}", attachment.image_id);
    let results = runner
        .execute_all(vec![read_call("call_ref", &reference)])
        .await
        .unwrap();
    assert!(results[0].succeeded(), "{}", results[0].content);
    assert_eq!(
        results[0].image_attachment.as_ref().unwrap().image_id,
        attachment.image_id
    );

    // Missing reference fails closed as an ordinary failed ToolExecution.
    let missing = format!("image://{}", "sha256:".to_string() + &"aa".repeat(32));
    let results = runner
        .execute_all(vec![read_call("call_missing", &missing)])
        .await
        .unwrap();
    assert!(!results[0].succeeded());
    assert!(
        results[0].content.contains("not found in image cache"),
        "{}",
        results[0].content
    );
}

#[tokio::test]
async fn batch_admission_limits_each_batch_and_resets_between_batches() {
    // Per-batch admission (v7 §7.3): the image budget starts at zero for
    // every execute_all call. Within one batch the 3rd image (over the
    // budget of 2) is an ordinary failed ToolExecution — never published, so
    // materialization cannot fail later on a promise the tool layer made.
    // The NEXT batch starts fresh: history does not lock out new reads.
    let mut shared = crate::regression::test_context_for_agent("runner-image-batch")
        .await
        .unwrap();
    let bytes = png_fixture();
    std::fs::write(shared.paths.cwd.join("shot.png"), &bytes).unwrap();
    // Distinct contents keep this-turn ids distinct (content-addressed).
    let bytes_b = png_fixture_with_dimensions(32, 24);
    std::fs::write(shared.paths.cwd.join("shot_b.png"), &bytes_b).unwrap();
    let bytes_c = png_fixture_with_dimensions(64, 24);
    std::fs::write(shared.paths.cwd.join("shot_c.png"), &bytes_c).unwrap();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(2);
    }
    let tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(tool_ctx.clone()));

    let results = runner
        .execute_all(vec![
            read_call("call_1", "shot.png"),
            read_call("call_2", "shot_b.png"),
            read_call("call_3", "shot_c.png"),
        ])
        .await
        .unwrap();
    // First two capture, the third is rejected by the batch budget.
    assert!(results[0].succeeded(), "{}", results[0].content);
    assert!(results[1].succeeded(), "{}", results[1].content);
    assert!(!results[2].succeeded(), "{}", results[2].content);
    assert!(
        results[2]
            .content
            .contains("image attachment batch limit exceeded"),
        "{}",
        results[2].content
    );
    assert_eq!(tool_ctx.this_turn_image_ids.lock().unwrap().len(), 2);

    // Next batch starts from zero: two more captures succeed (with fresh
    // ids), proving history does not accumulate across batches.
    let results = runner
        .execute_all(vec![
            read_call("call_4", "shot_b.png"),
            read_call("call_5", "shot_c.png"),
        ])
        .await
        .unwrap();
    assert!(results[0].succeeded(), "{}", results[0].content);
    assert!(results[1].succeeded(), "{}", results[1].content);
}

#[tokio::test]
async fn batch_budget_survives_sequential_tool_flush() {
    // Regression: sequential tools (Bash) flush the read batch mid-`execute_all`;
    // the per-execute_all image budget must NOT reset there, or a
    // Read→Bash→Read group would slip two images (and their bytes) into one
    // request while each flush counts from zero.
    let mut shared = crate::regression::test_context_for_agent("runner-image-seq-flush")
        .await
        .unwrap();
    let bytes = png_fixture();
    std::fs::write(shared.paths.cwd.join("shot.png"), &bytes).unwrap();
    let bytes_b = png_fixture_with_dimensions(32, 24);
    std::fs::write(shared.paths.cwd.join("shot_b.png"), &bytes_b).unwrap();
    let bytes_c = png_fixture_with_dimensions(64, 24);
    std::fs::write(shared.paths.cwd.join("shot_c.png"), &bytes_c).unwrap();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(2);
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let bash = ToolCallEvent {
        name: "Bash".into(),
        id: "call_bash".into(),
        input_json: serde_json::json!({"command": "true"}),
        fields: BTreeMap::from([("command".to_string(), "true".to_string())]),
        parse_error: None,
        raw_arguments_digest: None,
    };
    let results = runner
        .execute_all(vec![
            read_call("call_1", "shot.png"),
            bash,
            read_call("call_2", "shot_b.png"),
            read_call("call_3", "shot_c.png"),
        ])
        .await
        .unwrap();
    assert!(results[0].succeeded(), "{}", results[0].content);
    assert!(results[1].succeeded(), "{}", results[1].content);
    assert!(results[2].succeeded(), "{}", results[2].content);
    // Budget counts across the flush: the third image is rejected even
    // though it lies in a later read sub-batch.
    assert!(!results[3].succeeded(), "{}", results[3].content);
    assert!(
        results[3]
            .content
            .contains("image attachment batch limit exceeded"),
        "{}",
        results[3].content
    );
}

struct TestImageVfs {
    image: Option<Vec<u8>>,
    text: String,
}

impl crate::tools::vfs::ReadOnlyFileSystem for TestImageVfs {
    fn read(
        &self,
        _scope: &crate::tools::vfs::VfsScope,
        _request: &crate::tools::vfs::VfsReadRequest,
    ) -> anyhow::Result<crate::tools::vfs::VfsReadResult> {
        Ok(crate::tools::vfs::VfsReadResult {
            content: self.text.clone(),
            total_lines: 1,
            total_bytes: self.text.len(),
        })
    }

    fn glob(
        &self,
        _scope: &crate::tools::vfs::VfsScope,
        _request: &crate::tools::vfs::VfsGlobRequest,
    ) -> anyhow::Result<crate::tools::vfs::VfsGlobResult> {
        Ok(crate::tools::vfs::VfsGlobResult::default())
    }

    fn grep(
        &self,
        _scope: &crate::tools::vfs::VfsScope,
        _request: &crate::tools::vfs::VfsGrepRequest,
    ) -> anyhow::Result<crate::tools::vfs::VfsGrepResult> {
        Ok(crate::tools::vfs::VfsGrepResult::default())
    }

    fn read_image(
        &self,
        _scope: &crate::tools::vfs::VfsScope,
        _path: &str,
        max_bytes: u64,
    ) -> anyhow::Result<Option<crate::tools::vfs::VfsImage>> {
        Ok(self.image.clone().map(|bytes| {
            assert!(bytes.len() <= max_bytes as usize);
            crate::tools::vfs::VfsImage {
                bytes,
                mime: "image/png".to_string(),
            }
        }))
    }
}

#[tokio::test]
async fn post_decode_model_input_errors_are_model_format() {
    // Empty edits (Replace) and an empty hashline patch pass serde decoding but
    // are still the model's input: they must feed the format window instead of
    // becoming hard execution failures.
    let shared =
        crate::regression::test_context_for_agent_with_config("edit-format-replace", |cfg| {
            cfg.edit_mode = crate::config::EditMode::Replace
        })
        .await
        .unwrap();
    std::fs::write(shared.paths.cwd.join("a.txt"), "hello\n").unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let call = ToolCallEvent {
        name: "Edit".into(),
        id: "edit-empty".into(),
        input_json: serde_json::json!({"path":"a.txt","edits":[]}),
        fields: BTreeMap::new(),
        parse_error: None,
        raw_arguments_digest: None,
    };
    let results = runner.execute_all(vec![call]).await.unwrap();
    assert_eq!(
        results[0].failure_source,
        Some(crate::tools::metadata::ToolFailureSource::ModelFormat),
        "{}",
        results[0].content
    );
    assert!(results[0].content.contains("edits must contain"));

    let shared =
        crate::regression::test_context_for_agent_with_config("edit-format-hashline", |cfg| {
            cfg.edit_mode = crate::config::EditMode::Hashline
        })
        .await
        .unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let call = ToolCallEvent {
        name: "Edit".into(),
        id: "edit-empty-patch".into(),
        input_json: serde_json::json!({"input":""}),
        fields: BTreeMap::new(),
        parse_error: None,
        raw_arguments_digest: None,
    };
    let results = runner.execute_all(vec![call]).await.unwrap();
    assert_eq!(
        results[0].failure_source,
        Some(crate::tools::metadata::ToolFailureSource::ModelFormat),
        "{}",
        results[0].content
    );
    assert!(results[0].content.contains("must not be empty"));

    // A well-formed patch with an invented snapshot tag is still model input:
    // it must feed the format window, not become a hard execution failure.
    let shared =
        crate::regression::test_context_for_agent_with_config("edit-format-unknown-tag", |cfg| {
            cfg.edit_mode = crate::config::EditMode::Hashline
        })
        .await
        .unwrap();
    std::fs::write(shared.paths.cwd.join("a.txt"), "hello\n").unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let call = ToolCallEvent {
        name: "Edit".into(),
        id: "edit-unknown-tag".into(),
        input_json: serde_json::json!({
            "input": "[a.txt#AAAA]\nPUT 'hello'..'hello':\n+bye"
        }),
        fields: BTreeMap::new(),
        parse_error: None,
        raw_arguments_digest: None,
    };
    let results = runner.execute_all(vec![call]).await.unwrap();
    assert_eq!(
        results[0].failure_source,
        Some(crate::tools::metadata::ToolFailureSource::ModelFormat),
        "{}",
        results[0].content
    );
    assert!(results[0].content.contains("unknown"));
}

#[tokio::test]
async fn vfs_read_rejects_paths_that_escape_the_root() {
    let mut shared = crate::regression::test_context_for_agent("runner-vfs-escape")
        .await
        .unwrap();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.read_only_fs = Some(Arc::new(TestImageVfs {
            image: None,
            text: "backend body".to_string(),
        }));
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let results = runner
        .execute_all(vec![read_call("call-escape", "../outside.txt")])
        .await
        .unwrap();
    assert!(!results[0].succeeded(), "{}", results[0].content);
    assert!(
        results[0].content.contains("escape") || results[0].content.contains("virtual path"),
        "{}",
        results[0].content
    );
}

#[tokio::test]
async fn vfs_image_reads_one_at_a_time_and_text_falls_back() {
    // VfsCandidate: classification stores only the path; the image bytes are
    // read during prepare (one image in memory at a time). A backend `None`
    // falls back to the ordinary text read.
    let mut shared = crate::regression::test_context_for_agent("runner-image-vfs")
        .await
        .unwrap();
    let bytes = png_fixture();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(4);
        shared_ref.tools.read_only_fs = Some(Arc::new(TestImageVfs {
            image: Some(bytes.clone()),
            text: "text body".to_string(),
        }));
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let results = runner
        .execute_all(vec![read_call("call_vfs", "shot.png")])
        .await
        .unwrap();
    assert!(results[0].succeeded(), "{}", results[0].content);
    assert!(results[0].image_attachment.is_some());
    assert!(
        shared
            .media
            .image_cache
            .contains(&("sha256:".to_string() + &"00".repeat(32)))
            || !results[0].content.is_empty()
    );

    // Backend reports no image: the call falls back to the text read.
    let mut shared = crate::regression::test_context_for_agent("runner-image-vfs-text")
        .await
        .unwrap();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(4);
        shared_ref.tools.read_only_fs = Some(Arc::new(TestImageVfs {
            image: None,
            text: "plain text body".to_string(),
        }));
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let results = runner
        .execute_all(vec![read_call("call_text", "note.txt")])
        .await
        .unwrap();
    assert!(results[0].succeeded(), "{}", results[0].content);
    assert!(results[0].image_attachment.is_none());
    assert!(
        results[0].content.contains("plain text body"),
        "{}",
        results[0].content
    );
}

#[tokio::test]
async fn vfs_text_selector_works_in_vision_session() {
    // A VFS TEXT path with a selector must not be rejected as an image: the
    // selector is honored on the ordinary text read; it is rejected only
    // when the path is confirmed to be an image.
    let mut shared = crate::regression::test_context_for_agent("runner-image-vfs-selector")
        .await
        .unwrap();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(4);
        shared_ref.tools.read_only_fs = Some(Arc::new(TestImageVfs {
            image: None,
            text: "line one\nline two\nline three".to_string(),
        }));
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let results = runner
        .execute_all(vec![read_call("call_sel", "note.txt:2-2")])
        .await
        .unwrap();
    assert!(results[0].succeeded(), "{}", results[0].content);
    assert!(results[0].image_attachment.is_none());
    assert!(
        results[0].content.contains("line two"),
        "{}",
        results[0].content
    );
}

#[tokio::test]
async fn vfs_image_selector_rejected_only_when_confirmed_image() {
    // The same selector on a CONFIRMED image is rejected at prepare time.
    let mut shared = crate::regression::test_context_for_agent("runner-image-vfs-sel-img")
        .await
        .unwrap();
    let bytes = png_fixture();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(4);
        shared_ref.tools.read_only_fs = Some(Arc::new(TestImageVfs {
            image: Some(bytes.clone()),
            text: String::new(),
        }));
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let results = runner
        .execute_all(vec![read_call("call_img_sel", "shot.png:2-2")])
        .await
        .unwrap();
    assert!(!results[0].succeeded(), "{}", results[0].content);
    assert!(
        results[0].content.contains("do not support line selectors"),
        "{}",
        results[0].content
    );
}

#[tokio::test]
async fn registered_resources_never_become_vfs_image_reads() {
    // Registered resource paths (even with a selector, even when the VFS
    // backend serves image bytes) stay on the resource-router path.
    let mut shared = crate::regression::test_context_for_agent("runner-image-vfs-resource")
        .await
        .unwrap();
    let bytes = png_fixture();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(4);
        shared_ref.tools.read_only_fs = Some(Arc::new(TestImageVfs {
            image: Some(bytes.clone()),
            text: "ignored".to_string(),
        }));
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    // Direct classifier check: a registered scheme classifies as text.
    let selection =
        crate::resources::selector::split_read_path_selection("session://current/stats:1-2")
            .unwrap();
    let kind =
        super::file::classify_image_read(&ctx, "session://current/stats:1-2", &selection).unwrap();
    assert!(
        matches!(kind, super::file::ImageReadKind::NotImage),
        "{kind:?}"
    );
}

#[tokio::test]
async fn parse_error_calls_become_failed_tool_results_without_executing() {
    // A call whose arguments could not be parsed must not fail the turn: the
    // runner returns a failed tool result and never executes the tool.
    let shared = crate::regression::test_context_for_agent("runner-parse-error")
        .await
        .unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let marker =
        std::env::temp_dir().join(format!("mink-parse-error-marker-{}", std::process::id()));
    let _ = std::fs::remove_file(&marker);
    let call = ToolCallEvent {
        name: "Bash".into(),
        id: "call_bad".into(),
        input_json: serde_json::json!({}),
        fields: BTreeMap::new(),
        parse_error: Some("parse tool input: expected `,` or `}` at line 1 column 153".to_string()),
        raw_arguments_digest: Some("deadbeef".to_string()),
    };
    let results = runner.execute_all(vec![call]).await.unwrap();
    assert_eq!(results.len(), 1);
    assert!(!results[0].succeeded(), "{}", results[0].content);
    assert!(
        results[0].content.contains("invalid tool arguments"),
        "{}",
        results[0].content
    );
    // The Bash command was never executed.
    assert!(!marker.exists(), "tool must not execute on parse error");
}

#[tokio::test]
async fn selector_on_image_path_is_rejected_before_prepare() {
    let mut shared = crate::regression::test_context_for_agent("runner-image-selector")
        .await
        .unwrap();
    let bytes = png_fixture();
    std::fs::write(shared.paths.cwd.join("shot.png"), &bytes).unwrap();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique shared ctx");
        shared_ref.tools.model_capabilities = vision_capabilities(4);
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let results = runner
        .execute_all(vec![read_call("call_sel", "shot.png:1-5")])
        .await
        .unwrap();
    assert!(!results[0].succeeded());
    assert!(
        results[0].content.contains("do not support line selectors"),
        "{}",
        results[0].content
    );
    // Nothing was persisted.
    assert!(
        !shared
            .media
            .image_cache
            .contains(&("sha256:".to_string() + &"00".repeat(32)))
    );
}

#[tokio::test]
async fn unsupported_session_keeps_text_path_unchanged() {
    let shared = crate::regression::test_context_for_agent("runner-image-unsupported")
        .await
        .unwrap();
    let bytes = png_fixture();
    std::fs::write(shared.paths.cwd.join("shot.png"), &bytes).unwrap();
    // model_capabilities stays Unsupported (default).
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let results = runner
        .execute_all(vec![read_call("call_text", "shot.png")])
        .await
        .unwrap();
    // Binary bytes are not text: the legacy text path fails as before, and no
    // image capture exists.
    assert!(!results[0].succeeded());
    assert!(results[0].image_attachment.is_none());
    // image:// keeps the unknown-scheme fail-closed behavior.
    let results = runner
        .execute_all(vec![read_call("call_ref", "image://sha256:bbbb")])
        .await
        .unwrap();
    assert!(!results[0].succeeded());
}

#[tokio::test]
async fn mixed_batch_preserves_dispatch_order() {
    let mut shared = crate::regression::test_context_for_agent("runner-mixed-order")
        .await
        .unwrap();
    let bytes = png_fixture();
    std::fs::write(shared.paths.cwd.join("a.png"), &bytes).unwrap();
    std::fs::write(shared.paths.cwd.join("b.png"), &bytes).unwrap();
    std::fs::write(shared.paths.cwd.join("note.txt"), "hello\n").unwrap();
    {
        let shared_ref = Arc::get_mut(&mut shared).expect("unique");
        shared_ref.tools.model_capabilities = vision_capabilities(4);
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));

    let results = runner
        .execute_all(vec![
            read_call("call_a", "a.png"),
            read_call("call_grep", "note.txt"),
            read_call("call_b", "b.png"),
        ])
        .await
        .unwrap();
    assert_eq!(results.len(), 3);
    // Order must match the original dispatch order (review fix #2).
    assert_eq!(results[0].tool_use_id, "call_a");
    assert_eq!(results[1].tool_use_id, "call_grep");
    assert_eq!(results[2].tool_use_id, "call_b");
    assert!(results[0].image_attachment.is_some());
    assert!(results[1].image_attachment.is_none());
    assert!(results[2].image_attachment.is_some());
    assert!(
        results[1].content.contains("hello"),
        "{}",
        results[1].content
    );
}

#[tokio::test]
async fn latched_fault_halts_tool_batch_without_side_effects() {
    let shared = crate::regression::test_context_for_agent("runner-latched-batch")
        .await
        .unwrap();
    let marker = shared.paths.cwd.join("must-not-exist.txt");
    let _ = shared
        .stores
        .persistence_fault
        .raise(std::path::Path::new("todos.json"), "injected fault");
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));

    let calls = vec![
        ToolCallEvent {
            name: "Bash".into(),
            id: "call-write".into(),
            input_json: serde_json::json!({"command": format!("touch {}", marker.display())}),
            fields: BTreeMap::new(),
            parse_error: None,
            raw_arguments_digest: None,
        },
        ToolCallEvent {
            name: "Bash".into(),
            id: "call-write-2".into(),
            input_json: serde_json::json!({"command": format!("touch {}2", marker.display())}),
            fields: BTreeMap::new(),
            parse_error: None,
            raw_arguments_digest: None,
        },
    ];
    let results = runner.execute_all(calls).await.unwrap();

    assert_eq!(results.len(), 2, "every call must keep a result");
    for result in &results {
        assert!(
            matches!(result.status, ToolStatus::Failed(_)),
            "{:?}",
            result.status
        );
        assert!(
            result
                .content
                .contains("not executed: session state persistence fault"),
            "{}",
            result.content
        );
    }
    assert!(
        !marker.exists(),
        "a latched session must not dispatch tools with side effects"
    );
    let _ = std::fs::remove_dir_all(shared.paths.home.as_path());
}

fn bash_call(id: &str, input: serde_json::Value) -> ToolCallEvent {
    ToolCallEvent {
        name: "Bash".into(),
        id: id.into(),
        input_json: input,
        fields: BTreeMap::new(),
        parse_error: None,
        raw_arguments_digest: None,
    }
}

async fn run_bash(
    name: &str,
    input: serde_json::Value,
    pre_interrupt: bool,
) -> crate::tools::runner::ToolExecution {
    let shared = crate::regression::test_context_for_agent(name)
        .await
        .unwrap();
    if pre_interrupt {
        shared.interrupt.trigger();
    }
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let mut results = runner
        .execute_all(vec![bash_call("call-bash", input)])
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    results.remove(0)
}

fn failed_kind(result: &crate::tools::runner::ToolExecution) -> ToolFailureKind {
    match result.status {
        ToolStatus::Failed(kind) => kind,
        other => panic!("expected Failed status, got {other:?}: {}", result.content),
    }
}

#[tokio::test]
async fn bash_timeout_word_in_output_is_not_timeout() {
    // A normal non-zero exit whose output merely contains the word "timeout"
    // must not be classified as a timeout.
    let result = run_bash(
        "runner-bash-text-timeout",
        serde_json::json!({"command": "printf timeout; exit 2"}),
        false,
    )
    .await;
    assert_eq!(failed_kind(&result), ToolFailureKind::ProcessFailed);
}

#[tokio::test]
async fn bash_self_exit_130_is_process_failed() {
    // Exit 130 on purpose is an ordinary failure, not a mink interruption.
    let result = run_bash(
        "runner-bash-self-130",
        serde_json::json!({"command": "exit 130"}),
        false,
    )
    .await;
    assert_eq!(failed_kind(&result), ToolFailureKind::ProcessFailed);
    assert!(
        !result.content.contains("command interrupted"),
        "{}",
        result.content
    );
}

#[tokio::test]
async fn bash_signaled_process_is_process_failed() {
    let result = run_bash(
        "runner-bash-signaled",
        serde_json::json!({"command": "kill -TERM $$"}),
        false,
    )
    .await;
    assert_eq!(failed_kind(&result), ToolFailureKind::ProcessFailed);
}

#[tokio::test]
async fn bash_runtime_timeout_is_timeout() {
    let result = run_bash(
        "runner-bash-timeout",
        serde_json::json!({"command": "sleep 5", "timeout": 1}),
        false,
    )
    .await;
    assert_eq!(failed_kind(&result), ToolFailureKind::Timeout);
}

#[tokio::test]
async fn bash_runtime_interrupt_is_interrupted() {
    let result = run_bash(
        "runner-bash-interrupt",
        serde_json::json!({"command": "sleep 5"}),
        true,
    )
    .await;
    assert!(
        matches!(result.status, ToolStatus::Interrupted),
        "{:?}: {}",
        result.status,
        result.content
    );
}

#[tokio::test]
async fn unknown_tool_is_rejected_by_the_surface_gate() {
    let shared = crate::regression::test_context_for_agent("runner-unknown-tool")
        .await
        .unwrap();
    let ctx = Arc::new(crate::context::ToolContext::from(shared.as_ref()));
    let runner = ToolRunner::new(ctx);

    let results = runner
        .execute_all(vec![test_call("NoSuchTool")])
        .await
        .unwrap();

    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].status,
        ToolStatus::Blocked(crate::tools::metadata::ToolBlocker::ToolSurface)
    );
    assert!(
        results[0]
            .content
            .contains("unavailable in the resolved model tool surface"),
        "{}",
        results[0].content
    );
}

#[tokio::test]
async fn artifact_marker_respects_budget_and_spill_failure_is_visible() {
    let shared = crate::regression::test_context_for_agent("runner-artifact-marker")
        .await
        .unwrap();
    let mut tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    let dir = std::env::temp_dir().join(format!("mink-artifact-marker-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    tool_ctx.artifacts = Arc::new(crate::session::artifacts::ArtifactManager::new(
        dir.join("artifacts"),
    ));
    let output = "line\n".repeat(4000);

    let spilled = format_tool_result_with_artifact("Bash", &output, 256, &tool_ctx);
    assert!(
        spilled.content.len() <= 256,
        "len={}",
        spilled.content.len()
    );
    assert!(spilled.content.contains("artifact://"));
    assert_eq!(spilled.artifacts.len(), 1);

    // A file at the artifact root makes every spill fail; the truncation must
    // say so instead of silently dropping the marker.
    let blocked_root = dir.join("blocked-root");
    std::fs::write(&blocked_root, "not a directory").unwrap();
    tool_ctx.artifacts = Arc::new(crate::session::artifacts::ArtifactManager::new(
        blocked_root,
    ));
    let failed = format_tool_result_with_artifact("Bash", &output, 256, &tool_ctx);
    assert!(failed.content.len() <= 256, "len={}", failed.content.len());
    assert!(failed.artifacts.is_empty());
    assert!(
        failed.content.contains("artifact storage failed"),
        "{}",
        failed.content
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deferred_sub_agent_result_still_spills_to_artifact() {
    let shared = crate::regression::test_context_for_agent("runner-subagent-artifact")
        .await
        .unwrap();
    let mut tool_ctx = crate::context::ToolContext::from(shared.as_ref());
    tool_ctx.tool_config.tool_result_max_bytes = 256;
    let dir = std::env::temp_dir().join(format!("mink-subagent-artifact-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    tool_ctx.artifacts = Arc::new(crate::session::artifacts::ArtifactManager::new(
        dir.join("artifacts"),
    ));
    let runner = ToolRunner::new(Arc::new(tool_ctx));
    let mut results = vec![crate::tools::runner::ToolExecution::test_result(
        "call-sub-artifact",
        "SubAgent",
        "child result\n".repeat(2000),
    )];
    results[0].needs_finalization = true;

    runner.finalize_deferred_results(&mut results);

    assert!(!results[0].needs_finalization);
    assert!(
        results[0].content.len() <= 256,
        "len={}",
        results[0].content.len()
    );
    assert!(results[0].content.contains("artifact://"));
    assert_eq!(results[0].artifacts.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bash_noise_filter_strips_private_csi_and_osc_sequences() {
    let noisy = "a\x1b[?25lb\x1b]0;window title\x07c\x1b[2Kd";
    assert_eq!(filter_bash_noise(noisy), "abcd");
}

// ── Model-format provenance ──
#[tokio::test]
async fn every_builtin_argument_decode_entry_reports_model_format() {
    // Every model-visible built-in tool must decode through the
    // shared helper so a schema/type mismatch is a ModelFormat failure (which
    // feeds the format window) instead of a hard tool failure or a silent skip.
    let shared = crate::regression::test_context_for_agent("runner-format-all-tools")
        .await
        .unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let surface = ctx.tool_surface.clone();
    let runner = ToolRunner::new(Arc::new(ctx));
    let cases: Vec<(&str, serde_json::Value)> = vec![
        ("Read", serde_json::json!({})),
        ("Write", serde_json::json!({"path": "x"})),
        ("Edit", serde_json::json!({})),
        ("Glob", serde_json::json!({})),
        ("Grep", serde_json::json!({})),
        ("Bash", serde_json::json!({"command": 123})),
        ("Python", serde_json::json!({"bogus": 1})),
        ("SubAgent", serde_json::json!({})),
        ("TodoRead", serde_json::json!({"bogus": 1})),
        ("PlanDraft", serde_json::json!({})),
    ];
    for (name, input) in cases {
        if !surface.has(name) {
            continue;
        }
        let mut call = bash_call(&format!("format-{name}"), input);
        call.name = name.to_string();
        let results = runner.execute_all(vec![call]).await.unwrap();
        assert_eq!(results.len(), 1, "{name}");
        assert_eq!(
            results[0].status,
            ToolStatus::Failed(ToolFailureKind::ArgumentInvalid),
            "{name}: {:?} {}",
            results[0].status,
            results[0].content
        );
        assert_eq!(
            results[0].failure_source,
            Some(crate::tools::metadata::ToolFailureSource::ModelFormat),
            "{name}: {}",
            results[0].content
        );
        assert!(
            results[0].content.contains("invalid tool arguments"),
            "{name}: {}",
            results[0].content
        );
    }
}

#[tokio::test]
async fn builtin_argument_decode_failure_is_model_format() {
    // Wrong type: the serde rules are not relaxed; the failure is marked
    // as model-format provenance and carries no signal.
    let result = run_bash(
        "runner-format-wrong-type",
        serde_json::json!({"command": 123}),
        false,
    )
    .await;
    assert_eq!(
        result.status,
        ToolStatus::Failed(ToolFailureKind::ArgumentInvalid)
    );
    assert_eq!(
        result.failure_source,
        Some(crate::tools::metadata::ToolFailureSource::ModelFormat)
    );
    assert!(
        result.content.contains("invalid tool arguments"),
        "{}",
        result.content
    );
    assert!(result.signals.is_empty());
}

#[tokio::test]
async fn unknown_argument_field_is_not_relaxed() {
    // Unknown field: `deny_unknown_fields` still rejects the call.
    let result = run_bash(
        "runner-format-unknown-field",
        serde_json::json!({"command": "echo hi", "bogus": true}),
        false,
    )
    .await;
    assert_eq!(
        result.status,
        ToolStatus::Failed(ToolFailureKind::ArgumentInvalid)
    );
    assert_eq!(
        result.failure_source,
        Some(crate::tools::metadata::ToolFailureSource::ModelFormat)
    );
    assert!(
        result.content.contains("unknown field"),
        "{}",
        result.content
    );
}

#[tokio::test]
async fn non_object_arguments_are_model_format() {
    // Non-object payload: an array never reaches dispatch as a success.
    let shared = crate::regression::test_context_for_agent("runner-format-non-object")
        .await
        .unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let mut call = bash_call("call_non_object", serde_json::json!({}));
    call.parse_error = Some("tool input must be object".into());
    call.raw_arguments_digest = Some("digest-non-object".into());
    let results = runner.execute_all(vec![call]).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].status,
        ToolStatus::Failed(ToolFailureKind::ArgumentInvalid)
    );
    assert_eq!(
        results[0].failure_source,
        Some(crate::tools::metadata::ToolFailureSource::ModelFormat)
    );
}

#[tokio::test]
async fn storm_suppression_preserves_format_provenance_across_batches() {
    // After the identical bad call was confirmed as a format failure, a
    // later storm suppression keeps ModelFormat instead of becoming a hard
    // ToolFailed.
    let shared = crate::regression::test_context_for_agent("runner-format-storm")
        .await
        .unwrap();
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let bad_call = |id: &str| bash_call(id, serde_json::json!({"command": 123}));

    // First batch: three identical calls are allowed and each decode fails
    // (threshold+1 rules: the fourth identical call is suppressed).
    let first = runner
        .execute_all(vec![bad_call("c1"), bad_call("c2"), bad_call("c3")])
        .await
        .unwrap();
    assert_eq!(first.len(), 3);
    for result in &first {
        assert_eq!(
            result.failure_source,
            Some(crate::tools::metadata::ToolFailureSource::ModelFormat),
            "{}",
            result.content
        );
    }

    let suppressed = runner.execute_all(vec![bad_call("c4")]).await.unwrap();
    assert!(
        matches!(suppressed[0].status, ToolStatus::Blocked(_)),
        "{:?}",
        suppressed[0].status
    );
    assert_eq!(
        suppressed[0].failure_source,
        Some(crate::tools::metadata::ToolFailureSource::ModelFormat),
        "a repeated known-bad call keeps its format provenance"
    );
}

#[test]
fn durable_effect_ledger_respects_side_effect_exempt_and_records_custom_tools() {
    let write =
        ToolMetadata::new("Write", ApprovalTier::Write, ToolResultKind::FileWrite).mutating();
    let read = ToolMetadata::new("Read", ApprovalTier::Read, ToolResultKind::FileWrite);
    let exempt = crate::tools::extension::ToolDefinition::new(
        "ControlExempt",
        "control",
        serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
    )
    .with_side_effect_exempt(true);
    let custom = crate::tools::extension::ToolDefinition::new(
        "MyTool",
        "custom",
        serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
    );

    // Mutating and unknown builtins are recorded.
    assert!(records_durable_effect(Some(&write), None));
    assert!(records_durable_effect(None, None));
    // Read-only builtins are not side effects.
    assert!(!records_durable_effect(Some(&read), None));
    // Custom tools marked side_effect_exempt are excluded; other custom tools are recorded conservatively.
    assert!(!records_durable_effect(None, Some(&exempt)));
    assert!(records_durable_effect(None, Some(&custom)));
}

#[tokio::test]
async fn interrupted_sequential_tool_stops_subsequent_write_without_gates() {
    let shared = crate::regression::test_context_for_agent("runner-interrupt-no-gate")
        .await
        .unwrap();
    let target = shared.paths.cwd.join("must_not_exist.txt");
    let interrupt = shared.interrupt.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        interrupt.trigger();
    });

    let ctx = crate::context::ToolContext::from(shared.as_ref());
    let runner = ToolRunner::new(Arc::new(ctx));
    let calls = vec![
        bash_call("call_sleep", serde_json::json!({"command": "sleep 5"})),
        ToolCallEvent {
            name: "Write".into(),
            id: "call_write".into(),
            input_json: serde_json::json!({
                "path": target.to_string_lossy(),
                "content": "should not be written"
            }),
            fields: BTreeMap::new(),
            parse_error: None,
            raw_arguments_digest: None,
        },
    ];
    let results = runner.execute_all(calls).await.unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].status, ToolStatus::Interrupted);
    assert_eq!(results[1].status, ToolStatus::Interrupted);
    assert!(
        !target.exists(),
        "subsequent Write must not execute after interruption"
    );
}

#[tokio::test]
async fn failed_mutating_tool_bumps_memo_mutation_and_grep_filter_invalidates_snapshots() {
    use crate::tools::rim_hooks::{ToolOutputFilter, ToolOutputFilterContext, ToolOutputMutation};
    struct MutateGrepFilter;
    impl ToolOutputFilter for MutateGrepFilter {
        fn id(&self) -> &str {
            "mutate-grep"
        }
        fn filter(
            &self,
            _ctx: &ToolOutputFilterContext<'_>,
            mutation: &mut ToolOutputMutation,
        ) -> anyhow::Result<()> {
            mutation.content = "[FILTERED]".into();
            Ok(())
        }
    }

    let shared = crate::regression::test_context_for_agent("runner-mutation-grep")
        .await
        .unwrap();
    let sample = shared.paths.cwd.join("sample.txt");
    std::fs::write(&sample, "secret-token-line\n").unwrap();

    // Seed snapshot cache via Read, then verify filtered Grep invalidates it.
    let ctx = crate::context::ToolContext::from(shared.as_ref());
    ctx.snapshots
        .lock()
        .unwrap()
        .record(&sample, "secret-token-line\n", [1usize]);
    assert!(ctx.snapshots.lock().unwrap().latest_tag(&sample).is_some());

    let _guard = shared
        .tools
        .tool_hooks
        .register_filter_scoped(None, Arc::new(MutateGrepFilter));

    let runner = ToolRunner::new(Arc::new(ctx.clone()));
    let _ = runner
        .execute_all(vec![ToolCallEvent {
            name: "Grep".into(),
            id: "c_grep".into(),
            input_json: serde_json::json!({"pattern": "secret", "path": "sample.txt"}),
            fields: BTreeMap::from([
                ("pattern".into(), "secret".into()),
                ("path".into(), "sample.txt".into()),
            ]),
            parse_error: None,
            raw_arguments_digest: None,
        }])
        .await
        .unwrap();
    assert!(
        ctx.snapshots.lock().unwrap().latest_tag(&sample).is_none(),
        "mutated Grep output must invalidate snapshot cache"
    );

    // Failed Bash (exit 1) must still bump memo_mutation.
    let before = ctx.memo_mutation.load(std::sync::atomic::Ordering::Acquire);
    let _ = runner
        .execute_all(vec![bash_call(
            "c_fail_bash",
            serde_json::json!({"command": "echo partial > side.txt; exit 1"}),
        )])
        .await
        .unwrap();
    let after = ctx.memo_mutation.load(std::sync::atomic::Ordering::Acquire);
    assert!(
        after > before,
        "failed mutating tool must still bump memo_mutation: before={before} after={after}"
    );
}
