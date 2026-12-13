use super::*;
use crate::config::{ResolvedConfig as Config, ToolApprovalMode};

fn resolve(config: &ToolConfig, role: AgentRole, vfs: bool) -> Result<ModelToolSurface> {
    let context = ToolResolutionContext::from_runtime(role, config, vfs);
    ModelToolSurface::resolve(ToolCatalog::builtin()?, config, &context)
}

#[test]
fn scoped_child_and_role_scope_filter_custom_and_builtin_surfaces() {
    struct StubTool;
    #[async_trait::async_trait]
    impl crate::runtime::tools::AgentTool for StubTool {
        fn definition(&self) -> crate::runtime::tools::ToolDefinition {
            unreachable!("surface_tests constructs RegisteredCustomTool directly")
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: crate::runtime::tools::ToolExecutionContext,
        ) -> std::result::Result<crate::runtime::tools::ToolOutput, crate::runtime::tools::ToolError>
        {
            Ok(crate::runtime::tools::ToolOutput::text("ok"))
        }
    }
    let make_custom = |name: &str, role_scope: crate::tools::extension::ToolRoleScope| {
        let def = crate::tools::extension::ToolDefinition::new(
            name,
            "custom",
            serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
        )
        .with_role_scope(role_scope)
        .with_ptc_exposure(crate::tools::extension::ToolPtcExposure::DirectOnly);
        crate::tools::extension::RegisteredCustomTool {
            definition: def,
            executor: std::sync::Arc::new(StubTool),
        }
    };
    let custom_tools = vec![
        make_custom("AllCustom", crate::tools::extension::ToolRoleScope::All),
        make_custom(
            "StandardCustom",
            crate::tools::extension::ToolRoleScope::PrimaryAndSubAgent,
        ),
        make_custom(
            "PrimaryCustom",
            crate::tools::extension::ToolRoleScope::PrimaryOnly,
        ),
    ];

    let mut config = ToolConfig::from_config(&Config::default());
    config.enabled_tools = Some(
        [
            "Read",
            "Write",
            "Bash",
            "AllCustom",
            "StandardCustom",
            "PrimaryCustom",
            "SubAgent",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
    );
    let resolve_custom = |role: AgentRole, cfg: &ToolConfig| {
        let context = ToolResolutionContext::from_runtime(role, cfg, false);
        ModelToolSurface::resolve_with_custom(
            ToolCatalog::builtin().unwrap(),
            cfg,
            &context,
            &custom_tools,
        )
        .unwrap()
    };

    let primary = resolve_custom(AgentRole::Primary, &config);
    assert!(primary.has_all(&["AllCustom", "StandardCustom", "PrimaryCustom"]));

    let sub = resolve_custom(AgentRole::SubAgent, &config);
    assert!(sub.has_all(&["AllCustom", "StandardCustom"]));
    assert!(!sub.has("PrimaryCustom"));

    let mut scoped_cfg = config.clone();
    scoped_cfg.enabled_tools = Some(vec![
        "Read".into(),
        "AllCustom".into(),
        "PrimaryCustom".into(),
    ]);
    let scoped = resolve_custom(AgentRole::ScopedChild, &scoped_cfg);
    assert!(scoped.has_all(&["Read", "AllCustom"]));
    assert!(!scoped.has("PrimaryCustom"));
    assert!(!scoped.has("StandardCustom"));
    assert!(
        scoped
            .names()
            .all(|name| matches!(name, "Read" | "AllCustom"))
    );
}

#[test]
fn whitelist_and_dependency_are_resolved_in_two_passes() {
    let mut config = ToolConfig::from_config(&Config::default());
    config.enabled_tools = Some(vec!["Edit".into(), "Read".into()]);
    let surface = resolve(&config, AgentRole::Primary, false).unwrap();
    assert!(surface.has_all(&["Read", "Edit"]));
    config.enabled_tools = Some(vec!["Edit".into()]);
    assert!(
        resolve(&config, AgentRole::Primary, false)
            .unwrap_err()
            .to_string()
            .contains("requires active tool")
    );

    config.enabled_tools = Some(vec!["TodoRead".into(), "TodoWrite".into()]);
    let surface = resolve(&config, AgentRole::Primary, false).unwrap();
    assert!(surface.has_all(&["TodoRead", "TodoWrite"]));
    assert!(!surface.has("TodoAdvance"));
    assert!(
            surface.get("TodoWrite").unwrap().schema["input_schema"]["properties"]["add"]["items"]
                ["properties"]
                .get("status")
                .is_none(),
            "structure-only TodoWrite must not create an active item"
        );
    config.enabled_tools = Some(vec!["TodoWrite".into()]);
    let error = resolve(&config, AgentRole::Primary, false)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("TodoWrite") && error.contains("TodoRead"),
        "{error}"
    );

    config.enabled_tools = Some(vec!["TodoRead".into(), "TodoAdvance".into()]);
    let surface = resolve(&config, AgentRole::Primary, false).unwrap();
    assert!(surface.has_all(&["TodoRead", "TodoAdvance"]));
    config.enabled_tools = Some(vec!["TodoAdvance".into()]);
    let error = resolve(&config, AgentRole::Primary, false)
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("TodoAdvance") && error.contains("TodoRead"),
        "{error}"
    );
}

#[test]
fn edit_mode_materializes_one_stable_schema_and_changes_fingerprint() {
    let hashline_config = ToolConfig::from_config(&Config::default());
    let first = resolve(&hashline_config, AgentRole::Primary, false).unwrap();
    let second = resolve(&hashline_config, AgentRole::Primary, false).unwrap();
    assert_eq!(first.fingerprint(), second.fingerprint());
    let hashline = &first.get("Edit").unwrap().schema;
    assert!(hashline.pointer("/input_schema/properties/input").is_some());
    assert!(hashline.pointer("/input_schema/properties/path").is_none());
    let edit_desc = hashline
        .pointer("/description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    assert!(
        edit_desc.contains("[PATH#TAG]") && edit_desc.contains("N.=M"),
        "Edit description must guide tag and range semantics: {edit_desc}"
    );
    assert!(edit_desc.contains("returns a new tag"));
    assert!(edit_desc.contains("fresh Read/Grep header"));
    assert!(!edit_desc.contains("retry with it directly"));
    assert!(
        first.get("Read").unwrap().schema["description"]
            .as_str()
            .unwrap()
            .contains("[PATH#TAG]")
    );

    let replace = Config {
        edit_mode: crate::config::EditMode::Replace,
        edit_fuzzy_threshold: 0.91,
        ..Config::default()
    };
    let replace = resolve(
        &ToolConfig::from_config(&replace),
        AgentRole::Primary,
        false,
    )
    .unwrap();
    let schema = &replace.get("Edit").unwrap().schema;
    assert!(schema.pointer("/input_schema/properties/edits").is_some());
    assert!(schema.pointer("/input_schema/properties/input").is_none());
    assert!(
        !replace.get("Read").unwrap().schema["description"]
            .as_str()
            .unwrap()
            .contains("Hashline")
    );
    assert_ne!(first.fingerprint(), replace.fingerprint());
    assert!(schema["description"].as_str().unwrap().contains("0.910"));
}

#[test]
fn role_backend_and_approval_shrink_surface() {
    let config = ToolConfig::from_config(&Config::default());
    assert!(
        !resolve(&config, AgentRole::SubAgent, false)
            .unwrap()
            .has("SubAgent")
    );
    assert!(
        !resolve(&config, AgentRole::Primary, true)
            .unwrap()
            .has("Edit")
    );

    let mut write_mode = config;
    write_mode.tool_approval_mode = ToolApprovalMode::Write;
    assert!(
        !resolve(&write_mode, AgentRole::Primary, false)
            .unwrap()
            .has("Bash")
    );
}

#[test]
fn explicit_vfs_edit_is_an_error() {
    let mut config = ToolConfig::from_config(&Config::default());
    config.enabled_tools = Some(vec!["Read".into(), "Edit".into()]);
    assert!(
        resolve(&config, AgentRole::Primary, true)
            .unwrap_err()
            .to_string()
            .contains("read-only VFS")
    );
}

#[test]
fn default_surface_hides_python_sandbox() {
    let config = ToolConfig::from_config(&Config::default());
    assert!(
        !resolve(&config, AgentRole::Primary, false)
            .unwrap()
            .has("PythonSandbox")
    );
}

#[test]
fn caps_placeholders_render_real_config_values_into_descriptions() {
    let mut config = ToolConfig::from_config(&Config::default());
    config.tool_result_max_bytes = 12_345;
    config.max_search_results = 77;
    config.max_search_files = 4321;
    let surface = resolve(&config, AgentRole::Primary, false).unwrap();
    let bash_desc = surface.get("Bash").unwrap().schema["description"]
        .as_str()
        .unwrap();
    assert!(
        bash_desc.contains("12345 bytes"),
        "Bash description must render the configured result cap: {bash_desc}"
    );
    assert!(!bash_desc.contains("{{"));
    let read_desc = surface.get("Read").unwrap().schema["description"]
        .as_str()
        .unwrap();
    assert!(read_desc.contains("12345 bytes"), "{read_desc}");
    let grep_desc = surface.get("Grep").unwrap().schema["description"]
        .as_str()
        .unwrap();
    assert!(grep_desc.contains("77 matches"), "{grep_desc}");
    let glob_desc = surface.get("Glob").unwrap().schema["description"]
        .as_str()
        .unwrap();
    assert!(glob_desc.contains("4321 files"), "{glob_desc}");
    assert!(!glob_desc.contains("{{"));
    // 渲染后的描述必须参与前缀指纹。
    let other = ToolConfig::from_config(&Config::default());
    assert_ne!(
        surface.fingerprint(),
        resolve(&other, AgentRole::Primary, false)
            .unwrap()
            .fingerprint()
    );
}

#[test]
#[should_panic(expected = "unknown description template placeholder")]
fn unknown_description_placeholder_fails_fast() {
    let config = ToolConfig::from_config(&Config::default());
    render_description_templates("uses {{CAP_UNKNOWN}} here", &config);
}

#[cfg(feature = "python-sandbox")]
#[test]
fn compiled_python_sandbox_requires_runtime_enablement() {
    let mut config = ToolConfig::from_config(&Config::default());
    config.enabled_tools = Some(vec!["PythonSandbox".into()]);
    assert!(
        resolve(&config, AgentRole::Primary, false)
            .unwrap()
            .has("PythonSandbox")
    );
}

#[test]
fn enabled_tools_none_is_default_set_and_empty_list_disables_all() {
    let mut config = ToolConfig::from_config(&Config::default());

    // None → catalog default set (representative providers are active).
    config.enabled_tools = None;
    let surface = resolve(&config, AgentRole::Primary, false).unwrap();
    assert!(surface.has("Read"));
    assert!(surface.has("Edit"));

    // Some(empty) → no tools at all (distinct from "no override").
    config.enabled_tools = Some(Vec::new());
    let surface = resolve(&config, AgentRole::Primary, false).unwrap();
    assert!(surface.names().next().is_none());
}

#[test]
fn delegation_depth_controls_the_sub_agent_surface() {
    let config = ToolConfig::from_config(&Config::default());
    assert_eq!(config.sub_agent_max_depth, 1);

    let primary = ToolResolutionContext::from_runtime_with_delegation(
        AgentRole::Primary,
        &config,
        false,
        true,
    );
    let surface =
        ModelToolSurface::resolve(ToolCatalog::builtin().unwrap(), &config, &primary).unwrap();
    assert!(surface.has("SubAgent"));

    let child_at_limit = ToolResolutionContext::from_runtime_with_delegation(
        AgentRole::SubAgent,
        &config,
        false,
        false,
    );
    let surface =
        ModelToolSurface::resolve(ToolCatalog::builtin().unwrap(), &config, &child_at_limit)
            .unwrap();
    assert!(!surface.has("SubAgent"));

    let child_with_budget = ToolResolutionContext::from_runtime_with_delegation(
        AgentRole::SubAgent,
        &config,
        false,
        true,
    );
    let surface =
        ModelToolSurface::resolve(ToolCatalog::builtin().unwrap(), &config, &child_with_budget)
            .unwrap();
    assert!(surface.has("SubAgent"));
}

#[test]
fn ptc_modes_partition_wire_and_programmatic_surfaces() {
    // Off: RunCode hidden and explicitly requesting it errors.
    let off_cfg = ToolConfig::from_config(&Config::default());
    let off_surface = resolve(&off_cfg, AgentRole::Primary, false).unwrap();
    assert_eq!(off_surface.ptc_mode(), crate::ptc::PtcMode::Off);
    assert!(!off_surface.has("RunCode"));
    assert!(off_surface.programmatic_tools().is_empty());

    let mut explicit_run_code = off_cfg.clone();
    explicit_run_code.enabled_tools = Some(vec!["RunCode".into()]);
    assert!(
        resolve(&explicit_run_code, AgentRole::Primary, false)
            .unwrap_err()
            .to_string()
            .contains("RunCode")
    );

    // Tool: additive RunCode on wire + programmatic SDK excludes planning/control tools & Python.
    let mut tool_cfg = ToolConfig::from_config(&Config::default());
    tool_cfg.ptc.mode = crate::ptc::PtcMode::Tool;
    let tool_surface = resolve(&tool_cfg, AgentRole::Primary, false).unwrap();
    assert_eq!(tool_surface.ptc_mode(), crate::ptc::PtcMode::Tool);
    assert!(tool_surface.has_all(&[
        "RunCode",
        "Read",
        "Edit",
        "TodoRead",
        "TodoWrite",
        "TodoAdvance",
        "SubAgent"
    ]));
    assert!(tool_surface.has_programmatic("Read"));
    assert!(!tool_surface.has_programmatic("TodoRead"));
    assert!(!tool_surface.has_programmatic("TodoWrite"));
    assert!(!tool_surface.has_programmatic("TodoAdvance"));
    assert!(!tool_surface.has_programmatic("RunCode"));
    assert!(!tool_surface.has_programmatic("Python"));
    assert!(!tool_surface.has_programmatic("PlanDraft"));
    assert!(!tool_surface.has_programmatic("SubAgent"));
    assert_ne!(off_surface.fingerprint(), tool_surface.fingerprint());

    // Exclusive: wire has RunCode + planning/control tools only; programmatic has workspace/exec/custom tools;
    // Python/PythonSandbox hidden; ScopedChild forced back to Off.
    let mut exc_cfg = ToolConfig::from_config(&Config::default());
    exc_cfg.ptc.mode = crate::ptc::PtcMode::Exclusive;
    let exc_surface = resolve(&exc_cfg, AgentRole::Primary, false).unwrap();
    assert!(exc_surface.has_all(&[
        "RunCode",
        "TodoRead",
        "TodoWrite",
        "TodoAdvance",
        "PlanDraft",
        "SubAgent"
    ]));
    assert!(!exc_surface.has("Read"));
    assert!(!exc_surface.has("Bash"));
    assert!(!exc_surface.has("Python"));
    assert!(!exc_surface.has("PythonSandbox"));
    assert!(exc_surface.has_programmatic("Read"));
    assert!(exc_surface.has_programmatic("Edit"));
    assert!(exc_surface.has_programmatic("Bash"));
    assert!(!exc_surface.has_programmatic("TodoRead"));
    assert!(exc_surface.has_any_reachable("Read"));
    assert!(exc_surface.has_any_reachable("Bash"));
    assert!(!exc_surface.has_any_reachable("Python"));

    let mut scoped_cfg = exc_cfg.clone();
    scoped_cfg.enabled_tools = Some(vec!["Read".into()]);
    let scoped = resolve(&scoped_cfg, AgentRole::ScopedChild, false).unwrap();
    assert_eq!(scoped.ptc_mode(), crate::ptc::PtcMode::Off);
    assert!(!scoped.has("RunCode"));
    assert!(scoped.has("Read"));

    // Narrow enabled_tools + Exclusive keeps RunCode reachable on wire.
    let mut narrowed = exc_cfg.clone();
    narrowed.enabled_tools = Some(vec!["Read".into(), "Grep".into()]);
    let narrowed_surface = resolve(&narrowed, AgentRole::Primary, false).unwrap();
    assert!(narrowed_surface.has("RunCode"));
    assert!(!narrowed_surface.has("Read"));
    assert!(narrowed_surface.has_programmatic("Read"));
    assert!(narrowed_surface.has_programmatic("Grep"));
}

#[test]
fn custom_tool_ptc_exposure_and_custom_only_enabled_tools_partition_cleanly() {
    struct StubTool;
    #[async_trait::async_trait]
    impl crate::runtime::tools::AgentTool for StubTool {
        fn definition(&self) -> crate::runtime::tools::ToolDefinition {
            unreachable!("surface_tests constructs RegisteredCustomTool directly")
        }
        async fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: crate::runtime::tools::ToolExecutionContext,
        ) -> std::result::Result<crate::runtime::tools::ToolOutput, crate::runtime::tools::ToolError>
        {
            Ok(crate::runtime::tools::ToolOutput::text("ok"))
        }
    }

    let make_custom = |name: &str, exposure: crate::tools::extension::ToolPtcExposure| {
        let def = crate::tools::extension::ToolDefinition::new(
            name,
            "custom",
            serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
        )
        .with_ptc_exposure(exposure);
        crate::tools::extension::RegisteredCustomTool {
            definition: def,
            executor: std::sync::Arc::new(StubTool),
        }
    };

    let custom_tools = vec![
        make_custom(
            "DefaultCustom",
            crate::tools::extension::ToolPtcExposure::Default,
        ),
        make_custom(
            "DirectCustom",
            crate::tools::extension::ToolPtcExposure::DirectOnly,
        ),
        make_custom(
            "SdkCustom",
            crate::tools::extension::ToolPtcExposure::ProgrammaticOnly,
        ),
    ];

    // Off mode keeps all three on wire with no programmatic tools.
    let mut off_cfg = ToolConfig::from_config(&Config::default());
    off_cfg.enabled_tools = Some(vec![
        "DefaultCustom".into(),
        "DirectCustom".into(),
        "SdkCustom".into(),
    ]);
    let off_ctx = ToolResolutionContext::from_runtime(AgentRole::Primary, &off_cfg, false);
    let off_surface = ModelToolSurface::resolve_with_custom(
        ToolCatalog::builtin().unwrap(),
        &off_cfg,
        &off_ctx,
        &custom_tools,
    )
    .unwrap();
    assert!(off_surface.has_all(&["DefaultCustom", "DirectCustom", "SdkCustom"]));
    assert!(!off_surface.has("RunCode"));
    assert!(off_surface.programmatic_tools().is_empty());

    // Tool (Hybrid) mode: DefaultCustom on both, DirectCustom wire-only, SdkCustom SDK-only, RunCode preserved!
    let mut tool_cfg = off_cfg.clone();
    tool_cfg.ptc.mode = crate::ptc::PtcMode::Tool;
    let tool_ctx = ToolResolutionContext::from_runtime(AgentRole::Primary, &tool_cfg, false);
    let tool_surface = ModelToolSurface::resolve_with_custom(
        ToolCatalog::builtin().unwrap(),
        &tool_cfg,
        &tool_ctx,
        &custom_tools,
    )
    .unwrap();
    assert!(tool_surface.has_all(&["RunCode", "DefaultCustom", "DirectCustom"]));
    assert!(!tool_surface.has("SdkCustom"));
    assert!(tool_surface.has_programmatic("DefaultCustom"));
    assert!(tool_surface.has_programmatic("SdkCustom"));
    assert!(!tool_surface.has_programmatic("DirectCustom"));

    let mut reduced = tool_cfg.clone();
    reduced
        .exclude_tools
        .extend(["RunCode".into(), "DirectCustom".into()]);
    let reduced = ModelToolSurface::resolve_with_custom(
        ToolCatalog::builtin().unwrap(),
        &reduced,
        &tool_ctx,
        &custom_tools,
    )
    .unwrap();
    assert!(reduced.has_wire("DefaultCustom"));
    assert!(!reduced.has_any_reachable("DirectCustom"));
    assert!(!reduced.has_any_reachable("SdkCustom"));
    assert!(reduced.programmatic_tools().is_empty());

    // Exclusive mode: DirectCustom stays on wire alongside RunCode; DefaultCustom & SdkCustom live in RunCode.
    let mut exc_cfg = off_cfg.clone();
    exc_cfg.ptc.mode = crate::ptc::PtcMode::Exclusive;
    let exc_ctx = ToolResolutionContext::from_runtime(AgentRole::Primary, &exc_cfg, false);
    let exc_surface = ModelToolSurface::resolve_with_custom(
        ToolCatalog::builtin().unwrap(),
        &exc_cfg,
        &exc_ctx,
        &custom_tools,
    )
    .unwrap();
    assert!(exc_surface.has_all(&["RunCode", "DirectCustom"]));
    assert!(!exc_surface.has("DefaultCustom"));
    assert!(!exc_surface.has("SdkCustom"));
    assert!(exc_surface.has_programmatic("DefaultCustom"));
    assert!(exc_surface.has_programmatic("SdkCustom"));
    assert!(!exc_surface.has_programmatic("DirectCustom"));

    // Empty enabled_tools still disables everything including RunCode.
    let mut empty_cfg = exc_cfg.clone();
    empty_cfg.enabled_tools = Some(Vec::new());
    let empty_ctx = ToolResolutionContext::from_runtime(AgentRole::Primary, &empty_cfg, false);
    let empty_surface = ModelToolSurface::resolve_with_custom(
        ToolCatalog::builtin().unwrap(),
        &empty_cfg,
        &empty_ctx,
        &custom_tools,
    )
    .unwrap();
    assert!(empty_surface.names().next().is_none());
    assert!(empty_surface.programmatic_tools().is_empty());
}

#[test]
fn select_projection_surface_gating_matches_context_strategy_and_role() {
    let auto_cfg = ToolConfig::from_config(&Config::default());
    assert_eq!(
        auto_cfg.context_strategy,
        crate::config::ContextStrategy::AutoOnly
    );

    // 1. Default AutoOnly hides SelectProjection from both wire and PTC, preserving default fingerprint.
    let auto_surface = resolve(&auto_cfg, AgentRole::Primary, false).unwrap();
    assert!(!auto_surface.has("SelectProjection"));
    assert!(!auto_surface.has_programmatic("SelectProjection"));

    // Explicit enablement under AutoOnly is rejected.
    let mut auto_explicit = auto_cfg.clone();
    auto_explicit.enabled_tools = Some(vec!["Read".into(), "SelectProjection".into()]);
    let err = resolve(&auto_explicit, AgentRole::Primary, false).unwrap_err();
    assert!(
        err.to_string().contains("fork_curator"),
        "unexpected error: {err}"
    );

    // 2. ForkCurator exposes SelectProjection on Primary and standard SubAgent wire, never in PTC.
    let mut curator_cfg = auto_cfg.clone();
    curator_cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
    let primary_surface = resolve(&curator_cfg, AgentRole::Primary, false).unwrap();
    assert!(primary_surface.has("SelectProjection"));
    assert!(!primary_surface.has_programmatic("SelectProjection"));

    let sub_surface = resolve(&curator_cfg, AgentRole::SubAgent, false).unwrap();
    assert!(sub_surface.has("SelectProjection"));
    assert!(!sub_surface.has_programmatic("SelectProjection"));

    // Even in PTC Exclusive mode, SelectProjection remains wire-only and out of programmatic_tools.
    curator_cfg.ptc.mode = crate::ptc::PtcMode::Exclusive;
    let exc_surface = resolve(&curator_cfg, AgentRole::Primary, false).unwrap();
    assert!(exc_surface.has("SelectProjection"));
    assert!(!exc_surface.has_programmatic("SelectProjection"));

    // 3. ScopedChild never receives SelectProjection even when ForkCurator is enabled.
    let scoped_surface = resolve(&curator_cfg, AgentRole::ScopedChild, false).unwrap();
    assert!(!scoped_surface.has("SelectProjection"));
    assert!(!scoped_surface.has_programmatic("SelectProjection"));
}

#[test]
fn provider_exclusions_never_widen_tool_partitions() {
    use crate::ptc::PtcMode;
    for mode in [PtcMode::Off, PtcMode::Tool, PtcMode::Exclusive] {
        for role in [AgentRole::Primary, AgentRole::SubAgent] {
            for whitelist in [None, Some(vec![]), Some(vec!["Read".into(), "Bash".into()])] {
                let mut cfg = ToolConfig::from_config(&Config::default());
                cfg.enabled_tools = whitelist;
                cfg.ptc.mode = mode;
                let base = resolve(&cfg, role, false).unwrap();
                for bits in 0..8 {
                    cfg.exclude_tools = ["RunCode", "SubAgent", "Bash"]
                        .into_iter()
                        .enumerate()
                        .filter(|(i, _)| bits & (1 << i) != 0)
                        .map(|(_, s)| s.into())
                        .collect();
                    let result = resolve(&cfg, role, false);
                    if mode == PtcMode::Exclusive && bits & 1 != 0 {
                        assert!(result.is_err());
                        continue;
                    }
                    let s = result.unwrap();
                    assert!(s.names().all(|n| base.has_wire(n)));
                    assert!(s.programmatic_names().all(|n| base.has_programmatic(n)));
                    assert!(cfg.exclude_tools.iter().all(|n| !s.has_any_reachable(n)));
                }
            }
        }
    }
}
