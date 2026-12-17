use crate::context::ToolConfig;
use crate::tools::approval::{ToolAuthorization, ToolAuthorizationDeniedReason, authorize_tool};
use crate::tools::catalog::{ToolBuildAvailability, ToolCatalog, ToolDefaultActivation};
use crate::tools::metadata::ToolMetadata;
use anyhow::{Result, bail, ensure};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRole {
    Primary,
    SubAgent,
    ScopedChild,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesystemBackend {
    Local,
    ReadOnlyVfs,
}

#[derive(Debug, Clone, Copy)]
pub struct ToolResolutionContext {
    role: AgentRole,
    filesystem_backend: FilesystemBackend,
    edit_mode: crate::config::EditMode,
    /// Whether this agent may start another delegation at its current depth.
    delegation_allowed: bool,
    ptc_mode: crate::ptc::PtcMode,
    context_strategy: crate::config::ContextStrategy,
}

impl ToolResolutionContext {
    pub fn from_runtime(role: AgentRole, config: &ToolConfig, read_only_fs_present: bool) -> Self {
        Self::from_runtime_with_delegation(
            role,
            config,
            read_only_fs_present,
            role == AgentRole::Primary,
        )
    }

    /// Resolve a surface with an explicit delegation budget derived from the
    /// current agent depth and the configured maximum.
    pub fn from_runtime_with_delegation(
        role: AgentRole,
        config: &ToolConfig,
        read_only_fs_present: bool,
        delegation_allowed: bool,
    ) -> Self {
        Self {
            role,
            filesystem_backend: if read_only_fs_present {
                FilesystemBackend::ReadOnlyVfs
            } else {
                FilesystemBackend::Local
            },
            edit_mode: config.edit_mode,
            delegation_allowed,
            ptc_mode: if role == AgentRole::ScopedChild {
                crate::ptc::PtcMode::Off
            } else {
                config.ptc.mode
            },
            context_strategy: if role == AgentRole::ScopedChild {
                crate::config::ContextStrategy::AutoOnly
            } else {
                config.context_strategy
            },
        }
    }

    pub fn role(&self) -> AgentRole {
        self.role
    }

    pub fn filesystem_backend(&self) -> FilesystemBackend {
        self.filesystem_backend
    }

    pub fn edit_mode(&self) -> crate::config::EditMode {
        self.edit_mode
    }

    pub fn delegation_allowed(&self) -> bool {
        self.delegation_allowed
    }

    pub fn ptc_mode(&self) -> crate::ptc::PtcMode {
        self.ptc_mode
    }

    pub fn context_strategy(&self) -> crate::config::ContextStrategy {
        self.context_strategy
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolHiddenReason {
    ExcludedByProvider,
    RetrievalUnavailable,
    NotWhitelisted,
    ExplicitOptInRequired,
    DeniedByApproval,
    ApprovalPromptUnavailable,
    UnavailableForRole,
    UnavailableForBackend,
    FeatureUnavailable,
}

#[derive(Debug, Clone)]
pub struct ModelTool {
    pub metadata: ToolMetadata,
    pub schema: serde_json::Value,
    pub(crate) ptc_exposure: crate::tools::extension::ToolPtcExposure,
}

#[derive(Debug, Clone)]
pub struct ModelToolSurface {
    ordered: Vec<ModelTool>,
    by_name: BTreeMap<String, usize>,
    programmatic_ordered: Vec<ModelTool>,
    programmatic_by_name: BTreeMap<String, usize>,
    ptc_mode: crate::ptc::PtcMode,
    hidden: BTreeMap<String, ToolHiddenReason>,
    fingerprint: String,
}

fn is_programmatic_eligible(name: &str) -> bool {
    !matches!(
        name,
        "RunCode"
            | "Python"
            | "PythonSandbox"
            | "TodoRead"
            | "TodoWrite"
            | "TodoAdvance"
            | "PlanDraft"
            | "PlanConfirm"
            | "PlanClear"
            | "SubAgent"
            | "SelectProjection"
    )
}

struct ToolHardDependencySpec {
    tool: &'static str,
    requires: &'static [&'static str],
}

const TOOL_HARD_DEPENDENCIES: &[ToolHardDependencySpec] = &[
    ToolHardDependencySpec {
        tool: "Edit",
        requires: &["Read"],
    },
    ToolHardDependencySpec {
        tool: "TodoWrite",
        requires: &["TodoRead"],
    },
    ToolHardDependencySpec {
        tool: "TodoAdvance",
        requires: &["TodoRead"],
    },
];

impl ModelToolSurface {
    pub(crate) fn resolve_with_custom(
        catalog: &ToolCatalog,
        config: &ToolConfig,
        context: &ToolResolutionContext,
        custom_tools: &[crate::tools::extension::RegisteredCustomTool],
    ) -> Result<Self> {
        let custom_names = custom_tools
            .iter()
            .map(|tool| tool.definition.name.clone())
            .collect::<BTreeSet<_>>();
        let disable_all_tools = config.enabled_tools.as_ref().is_some_and(Vec::is_empty);
        if context.role == AgentRole::Primary {
            for name in &config.exclude_tools {
                ensure!(
                    catalog.get(name).is_some() || custom_names.contains(name),
                    "unknown excluded tool '{name}'"
                );
            }
        }
        let mut builtin_config = config.clone();
        if let Some(names) = &mut builtin_config.enabled_tools {
            names.retain(|name| !custom_names.contains(name));
        }
        builtin_config
            .tool_approval
            .retain(|name, _| !custom_names.contains(name));
        let (mut all_tools, mut hidden) =
            Self::resolve_unpartitioned(catalog, &builtin_config, context, disable_all_tools)?;
        let whitelist = config.enabled_tools.as_ref();
        for tool in custom_tools {
            let definition = &tool.definition;
            if config.exclude_tools.contains(&definition.name) {
                hidden.insert(
                    definition.name.clone(),
                    ToolHiddenReason::ExcludedByProvider,
                );
                continue;
            }
            let role_allowed = match definition.role_scope {
                crate::tools::extension::ToolRoleScope::PrimaryOnly => {
                    context.role == AgentRole::Primary
                }
                crate::tools::extension::ToolRoleScope::PrimaryAndSubAgent => {
                    context.role != AgentRole::ScopedChild
                }
                crate::tools::extension::ToolRoleScope::All => true,
            };
            if !role_allowed {
                hidden.insert(
                    definition.name.clone(),
                    ToolHiddenReason::UnavailableForRole,
                );
                continue;
            }
            if whitelist
                .as_ref()
                .is_some_and(|names| !names.contains(&definition.name))
            {
                continue;
            }
            if whitelist.is_none()
                && definition.activation == crate::tools::extension::ToolActivation::ExplicitOnly
            {
                continue;
            }
            let metadata = ToolMetadata {
                name: std::borrow::Cow::Owned(definition.name.clone()),
                approval: definition.approval,
                result_kind: definition.result_kind,
                mutating: definition.mutating,
                storm_exempt: definition.storm_exempt,
                spawns_sub_agent: false,
                explicit_only: definition.activation
                    == crate::tools::extension::ToolActivation::ExplicitOnly,
            };
            match authorize_tool(&metadata, config) {
                ToolAuthorization::Allowed => {}
                ToolAuthorization::Denied {
                    reason: ToolAuthorizationDeniedReason::ExplicitDeny,
                } => {
                    hidden.insert(definition.name.clone(), ToolHiddenReason::DeniedByApproval);
                    continue;
                }
                ToolAuthorization::Denied {
                    reason: ToolAuthorizationDeniedReason::PromptUnavailable,
                } => {
                    hidden.insert(
                        definition.name.clone(),
                        ToolHiddenReason::ApprovalPromptUnavailable,
                    );
                    continue;
                }
            }
            let schema = serde_json::json!({"name": definition.name, "description": definition.summary, "input_schema": definition.input_schema});
            all_tools.push(ModelTool {
                metadata,
                schema,
                ptc_exposure: definition.ptc_exposure,
            });
        }
        // Without RunCode a programmatic-only dependency can be present
        // in the catalog but absent from both callable partitions.
        let surface = Self::finalize(all_tools, hidden, context.ptc_mode);
        for tool in custom_tools {
            let definition = &tool.definition;
            if surface.has_any_reachable(&definition.name) {
                for dependency in &definition.hard_dependencies {
                    ensure!(
                        surface.has_any_reachable(dependency),
                        "tool '{}' requires active tool '{}'",
                        definition.name,
                        dependency
                    );
                }
            }
        }
        Ok(surface)
    }

    pub fn resolve(
        catalog: &ToolCatalog,
        config: &ToolConfig,
        context: &ToolResolutionContext,
    ) -> Result<Self> {
        Self::resolve_with_custom(catalog, config, context, &[])
    }

    fn resolve_unpartitioned(
        catalog: &ToolCatalog,
        config: &ToolConfig,
        context: &ToolResolutionContext,
        disable_all_tools: bool,
    ) -> Result<(Vec<ModelTool>, BTreeMap<String, ToolHiddenReason>)> {
        catalog.validate_configured_names(config)?;
        validate_dependency_graph(catalog)?;
        ensure!(
            context.ptc_mode != crate::ptc::PtcMode::Exclusive
                || !config.exclude_tools.contains("RunCode"),
            "exclusive PTC requires RunCode, which the provider excludes"
        );
        let whitelist = config
            .enabled_tools
            .as_ref()
            .map(|names| names.iter().map(String::as_str).collect::<BTreeSet<_>>());
        let explicitly_selected =
            |name: &str| whitelist.as_ref().is_some_and(|names| names.contains(name));
        let mut candidates = BTreeSet::new();
        let mut hidden = BTreeMap::new();

        for tool in catalog.iter() {
            if config.exclude_tools.contains(&tool.name) {
                hidden.insert(tool.name.clone(), ToolHiddenReason::ExcludedByProvider);
                continue;
            }
            let metadata = match &tool.availability {
                ToolBuildAvailability::Compiled { metadata } => metadata.clone(),
                ToolBuildAvailability::FeatureUnavailable { .. } => {
                    hidden.insert(tool.name.clone(), ToolHiddenReason::FeatureUnavailable);
                    continue;
                }
            };
            if matches!(tool.name.as_str(), "WebSearch" | "WebFetch") && !config.web_client {
                hidden.insert(
                    tool.name.clone(),
                    if config.retrieval_unavailable {
                        ToolHiddenReason::RetrievalUnavailable
                    } else {
                        ToolHiddenReason::ExplicitOptInRequired
                    },
                );
                continue;
            }
            if tool.name == "RunCode" {
                if context.ptc_mode == crate::ptc::PtcMode::Off {
                    if explicitly_selected("RunCode") {
                        bail!("tool 'RunCode' requires PTC mode ('tool' or 'exclusive')");
                    }
                    hidden.insert(tool.name.clone(), ToolHiddenReason::FeatureUnavailable);
                    continue;
                }
                if disable_all_tools {
                    hidden.insert(tool.name.clone(), ToolHiddenReason::NotWhitelisted);
                    continue;
                }
            } else if tool.name == "SelectProjection" {
                if context.context_strategy != crate::config::ContextStrategy::ForkCurator
                    || context.role == AgentRole::ScopedChild
                {
                    if explicitly_selected("SelectProjection") {
                        bail!(
                            "tool 'SelectProjection' requires context_strategy 'fork_curator' and cannot be enabled for this role"
                        );
                    }
                    hidden.insert(tool.name.clone(), ToolHiddenReason::ExplicitOptInRequired);
                    continue;
                }
                if disable_all_tools
                    || whitelist
                        .as_ref()
                        .is_some_and(|names| !names.contains("SelectProjection"))
                {
                    hidden.insert(tool.name.clone(), ToolHiddenReason::NotWhitelisted);
                    continue;
                }
            } else {
                if context.ptc_mode == crate::ptc::PtcMode::Exclusive
                    && matches!(tool.name.as_str(), "Python" | "PythonSandbox")
                {
                    hidden.insert(tool.name.clone(), ToolHiddenReason::UnavailableForRole);
                    continue;
                }
                if whitelist
                    .as_ref()
                    .is_some_and(|names| !names.contains(tool.name.as_str()))
                {
                    hidden.insert(tool.name.clone(), ToolHiddenReason::NotWhitelisted);
                    continue;
                }
                if whitelist.is_none()
                    && tool.default_activation == ToolDefaultActivation::ExplicitOnly
                {
                    hidden.insert(tool.name.clone(), ToolHiddenReason::ExplicitOptInRequired);
                    continue;
                }
            }
            match authorize_tool(&metadata, config) {
                ToolAuthorization::Allowed => {}
                ToolAuthorization::Denied {
                    reason: ToolAuthorizationDeniedReason::ExplicitDeny,
                } => {
                    hidden.insert(tool.name.clone(), ToolHiddenReason::DeniedByApproval);
                    continue;
                }
                ToolAuthorization::Denied {
                    reason: ToolAuthorizationDeniedReason::PromptUnavailable,
                } => {
                    hidden.insert(
                        tool.name.clone(),
                        ToolHiddenReason::ApprovalPromptUnavailable,
                    );
                    continue;
                }
            }
            if metadata.name.as_ref() == "SubAgent" && !context.delegation_allowed {
                hidden.insert(
                    metadata.name.to_string(),
                    ToolHiddenReason::UnavailableForRole,
                );
                continue;
            }
            if context.filesystem_backend == FilesystemBackend::ReadOnlyVfs
                && metadata.name == "Edit"
            {
                if explicitly_selected("Edit") {
                    bail!(
                        "tool 'Edit' is unavailable with the read-only VFS backend because it requires a local editable snapshot provider"
                    );
                }
                hidden.insert(tool.name.clone(), ToolHiddenReason::UnavailableForBackend);
                continue;
            }
            candidates.insert(metadata.name.to_string());
        }

        for dependency in TOOL_HARD_DEPENDENCIES {
            if candidates.contains(dependency.tool) {
                for required in dependency.requires {
                    ensure!(
                        candidates.contains(*required),
                        "tool '{}' requires active tool '{}'",
                        dependency.tool,
                        required
                    );
                }
            }
        }

        let ordered: Vec<ModelTool> = catalog
            .iter_compiled()
            .filter(|(_, metadata)| candidates.contains(metadata.name.as_ref()))
            .map(|(tool, metadata)| {
                let schema = resolved_schema(tool.schema.clone(), metadata.name.as_ref(), config);
                ModelTool {
                    metadata,
                    schema,
                    ptc_exposure: crate::tools::extension::ToolPtcExposure::Default,
                }
            })
            .collect();
        Ok((ordered, hidden))
    }

    fn finalize(
        all_tools: Vec<ModelTool>,
        hidden: BTreeMap<String, ToolHiddenReason>,
        ptc_mode: crate::ptc::PtcMode,
    ) -> Self {
        let has_run_code = all_tools.iter().any(|t| t.metadata.name == "RunCode");
        let (ordered, programmatic_ordered) = match ptc_mode {
            crate::ptc::PtcMode::Off => (all_tools, Vec::new()),
            crate::ptc::PtcMode::Tool => {
                let mut wire = Vec::new();
                let mut programmatic = Vec::new();
                for tool in all_tools {
                    let eligible = is_programmatic_eligible(tool.metadata.name.as_ref());
                    match tool.ptc_exposure {
                        crate::tools::extension::ToolPtcExposure::DirectOnly => {
                            wire.push(tool);
                        }
                        crate::tools::extension::ToolPtcExposure::ProgrammaticOnly => {
                            if eligible {
                                if has_run_code {
                                    programmatic.push(tool);
                                }
                            } else {
                                wire.push(tool);
                            }
                        }
                        crate::tools::extension::ToolPtcExposure::Default => {
                            if eligible && has_run_code {
                                programmatic.push(tool.clone());
                            }
                            wire.push(tool);
                        }
                    }
                }
                (wire, programmatic)
            }
            crate::ptc::PtcMode::Exclusive => {
                let mut wire = Vec::new();
                let mut programmatic = Vec::new();
                for tool in all_tools {
                    let eligible = is_programmatic_eligible(tool.metadata.name.as_ref());
                    let force_direct =
                        tool.ptc_exposure == crate::tools::extension::ToolPtcExposure::DirectOnly;
                    if eligible && !force_direct {
                        if has_run_code {
                            programmatic.push(tool);
                        }
                    } else {
                        wire.push(tool);
                    }
                }
                (wire, programmatic)
            }
        };
        let by_name = ordered
            .iter()
            .enumerate()
            .map(|(index, tool)| (tool.metadata.name.to_string(), index))
            .collect();
        let programmatic_by_name = programmatic_ordered
            .iter()
            .enumerate()
            .map(|(index, tool)| (tool.metadata.name.to_string(), index))
            .collect();
        let fingerprint = if ptc_mode == crate::ptc::PtcMode::Off {
            surface_fingerprint(&ordered)
        } else {
            surface_fingerprint_with_ptc(&ordered, &programmatic_ordered, ptc_mode)
        };
        Self {
            ordered,
            by_name,
            programmatic_ordered,
            programmatic_by_name,
            ptc_mode,
            hidden,
            fingerprint,
        }
    }

    pub fn ptc_mode(&self) -> crate::ptc::PtcMode {
        self.ptc_mode
    }

    pub fn has(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    pub fn has_wire(&self, name: &str) -> bool {
        self.by_name.contains_key(name)
    }

    pub fn has_programmatic(&self, name: &str) -> bool {
        self.programmatic_by_name.contains_key(name)
    }

    pub fn has_any_reachable(&self, name: &str) -> bool {
        self.has(name) || self.has_programmatic(name)
    }

    pub fn has_all(&self, names: &[&str]) -> bool {
        names.iter().all(|name| self.has(name))
    }

    pub fn get(&self, name: &str) -> Option<&ModelTool> {
        self.by_name.get(name).map(|index| &self.ordered[*index])
    }

    pub fn programmatic_get(&self, name: &str) -> Option<&ModelTool> {
        self.programmatic_by_name
            .get(name)
            .map(|index| &self.programmatic_ordered[*index])
    }

    pub fn wire_tools(&self) -> &[ModelTool] {
        &self.ordered
    }

    pub fn programmatic_tools(&self) -> &[ModelTool] {
        &self.programmatic_ordered
    }

    pub fn programmatic_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.programmatic_ordered
            .iter()
            .map(|tool| tool.metadata.name.as_ref())
    }

    pub fn schemas(&self) -> Vec<serde_json::Value> {
        self.ordered
            .iter()
            .map(|tool| tool.schema.clone())
            .collect()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> + '_ {
        self.ordered.iter().map(|tool| tool.metadata.name.as_ref())
    }

    pub fn hidden(&self) -> &BTreeMap<String, ToolHiddenReason> {
        &self.hidden
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// Statically augment the Read tool description for image-capable sessions
/// (v7 §3.4). Unsupported sessions return the schemas unchanged, preserving
/// the byte-for-byte text-only behavior. The advertised format list is
/// generated from the model's `allowed_mime` set (review fix).
pub fn augment_read_schema_for_image(
    tools: Vec<serde_json::Value>,
    capabilities: &crate::capabilities::model_capabilities::SessionModelCapabilities,
) -> Vec<serde_json::Value> {
    let Some(limits) = capabilities.image_input.limits() else {
        return tools;
    };
    let mut tools = tools;
    for tool in tools.iter_mut() {
        if tool.get("name").and_then(serde_json::Value::as_str) != Some("Read") {
            continue;
        }
        if let Some(description) = tool
            .get_mut("description")
            .and_then(|value| value.as_str())
            .map(str::to_string)
        {
            let mut description = description;
            let formats = limits
                .allowed_mime
                .iter()
                .map(|format| match format {
                    crate::tools::image::ImageFormat::Png => "PNG",
                    crate::tools::image::ImageFormat::Jpeg => "JPEG",
                    crate::tools::image::ImageFormat::Gif => "GIF",
                    crate::tools::image::ImageFormat::Webp => "WebP",
                })
                .collect::<Vec<_>>()
                .join("/");
            description.push_str("\n\nRead can capture supported raster images (");
            description.push_str(&formats);
            description.push_str(") and attach them to the next model request. ");
            description.push_str(&format!(
                "Image capture limits: {} images and {} bytes per request.",
                limits.max_images_per_request, limits.max_image_bytes_per_request
            ));
            tool["description"] = serde_json::Value::String(description);
        }
    }
    tools
}

#[cfg(test)]
mod image_augment_tests {
    use super::*;
    use crate::capabilities::model_capabilities::{
        ImageInputCapability, OpenAiChatImageUrlLimits, SessionModelCapabilities,
    };

    fn capabilities(image: ImageInputCapability) -> SessionModelCapabilities {
        let mut caps = SessionModelCapabilities {
            version: 1,
            initial_model: "m".into(),
            image_input: image,
            capability_fingerprint: String::new(),
            max_context_tokens: None,
            environment_fingerprint: None,
        };
        caps.capability_fingerprint = caps.image_input.fingerprint();
        caps
    }

    fn read_schema(description: &str) -> serde_json::Value {
        serde_json::json!({"name": "Read", "description": description, "input_schema": {}})
    }

    #[test]
    fn unsupported_session_leaves_schemas_unchanged() {
        let tools = vec![read_schema("Read one path.")];
        let out = augment_read_schema_for_image(
            tools.clone(),
            &capabilities(ImageInputCapability::Unsupported),
        );
        assert_eq!(out, tools);
    }

    #[test]
    fn image_capable_session_augments_read_description() {
        let tools = vec![read_schema("Read one path.")];
        let out = augment_read_schema_for_image(
            tools,
            &capabilities(ImageInputCapability::OpenAiChatImageUrl(
                OpenAiChatImageUrlLimits::default(),
            )),
        );
        let description = out[0]["description"].as_str().unwrap();
        assert!(
            description.contains("capture supported raster images"),
            "{description}"
        );
        // Format list is generated from allowed_mime; per-request cap was
        // raised to 64MB so a single 20MB image is always admissible.
        assert!(description.contains("(PNG/JPEG/GIF/WebP)"), "{description}");
        assert!(
            description.contains("Image capture limits: 600 images and 16777216 bytes"),
            "{description}"
        );
    }
}

/// 将真实配置值注入工具描述中的 caps 占位符。
/// 占位符白名单见下；tools.json 与运行时描述字符串中的未知 {{...}} 一律
/// fail-fast（提示词纪律，tests/prompt_discipline.rs 同步执行）。
pub(crate) fn render_description_templates(desc: &str, config: &ToolConfig) -> String {
    let rendered = desc
        .replace(
            "{{CAP_TOOL_RESULT_MAX_BYTES}}",
            &config.tool_result_max_bytes.to_string(),
        )
        .replace(
            "{{CAP_MAX_SEARCH_RESULTS}}",
            &config.max_search_results.to_string(),
        )
        .replace(
            "{{CAP_MAX_SEARCH_FILES}}",
            &config.max_search_files.to_string(),
        );
    if let Some(start) = rendered.find("{{") {
        let rest = &rendered[start..];
        let end = rest
            .find("}}")
            .map(|i| start + i + 2)
            .unwrap_or(rendered.len());
        panic!(
            "unknown description template placeholder in tool description: {}; whitelist: {{CAP_TOOL_RESULT_MAX_BYTES}}, {{CAP_MAX_SEARCH_RESULTS}}, {{CAP_MAX_SEARCH_FILES}}",
            &rendered[start..end]
        );
    }
    rendered
}

fn resolved_schema(
    mut schema: serde_json::Value,
    name: &str,
    config: &ToolConfig,
) -> serde_json::Value {
    // 渲染必须在 surface_fingerprint 计算之前完成，
    // 保证"模型看到的描述"与"参与前缀指纹的描述"字节一致。
    if name == "Edit" {
        let mut schema = edit_schema(config);
        if let Some(desc) = schema
            .get("description")
            .and_then(serde_json::Value::as_str)
        {
            let rendered = render_description_templates(desc, config);
            schema["description"] = serde_json::Value::String(rendered);
        }
        return schema;
    }
    // 将结果标记协议追加到工具描述，让模型正确读取现有输出。
    let description = match (name, config.edit_mode) {
        ("Read", crate::config::EditMode::Hashline) => Some(
            "Read a local path or registered resource. Editable local non-raw output uses [PATH#TAG] plus numbered lines and marks its actual range as seen; raw output omits the header and does not create a snapshot or advance seen-lines. Resource/VFS reads stay read-only and never mint tags. Output over {{CAP_TOOL_RESULT_MAX_BYTES}} bytes is rejected with an Error asking for a narrower line range; line numbers anchor later Edit or Read ranges.",
        ),
        ("Read", crate::config::EditMode::Replace) => Some(
            "Read a local path or registered resource using ordinary numbered output. Resource/VFS reads remain read-only. Output over {{CAP_TOOL_RESULT_MAX_BYTES}} bytes is rejected with an Error asking for a narrower line range; line numbers anchor later Edit or Read ranges.",
        ),
        ("Grep", crate::config::EditMode::Hashline) => Some(
            "Search local content or registered resources. Editable local results are grouped per file under [PATH#TAG], and only complete displayed match/context lines become seen. Read-only results retain ordinary search formatting. Results truncate at {{CAP_MAX_SEARCH_RESULTS}} matches or the output cap and end with a \"... truncated\" notice; use a narrower glob to converge.",
        ),
        ("Grep", crate::config::EditMode::Replace) => Some(
            "Search local content or registered resources using ordinary ripgrep-style path:line output. Results truncate at {{CAP_MAX_SEARCH_RESULTS}} matches or the output cap and end with a \"... truncated\" notice; use a narrower glob to converge.",
        ),
        ("Write", crate::config::EditMode::Hashline) => Some(
            "Create or fully overwrite a local file. A successful editable-size write records a new Hashline version and returns its [PATH#TAG] header without discarding older history. Failures return an Error line stating the reason (missing path, size limit, or write error).",
        ),
        ("Write", crate::config::EditMode::Replace) => Some(
            "Create or fully overwrite a local file while preserving the configured write-size and result-display protections. Failures return an Error line stating the reason (missing path, size limit, or write error).",
        ),
        _ => None,
    };
    if let Some(description) = description {
        schema["description"] = serde_json::Value::String(description.into());
    }
    if let Some(desc) = schema
        .get("description")
        .and_then(serde_json::Value::as_str)
    {
        let rendered = render_description_templates(desc, config);
        schema["description"] = serde_json::Value::String(rendered);
    }
    schema
}

fn edit_schema(config: &ToolConfig) -> serde_json::Value {
    match config.edit_mode {
        crate::config::EditMode::Hashline => serde_json::json!({
            "name": "Edit",
            "description": format!("Apply Hashline sections to existing local files. Each section starts with [PATH#TAG], where TAG comes from a current-session Read/Grep/Write or successful Edit response. PUT N.=M replaces original snapshot lines, gap PUT inserts, CUT deletes/captures, bodyless @register PUT pastes, REM removes, and MV moves. Literal body lines start with + and are final file content. Every successful content change returns a new tag for the next Edit. Unknown or ambiguous stale tags require a fresh Read/Grep header. Seen-line enforcement is {}. Failures return an Error line with structured diagnostics (stale tag, ambiguous anchors, or permission reasons) and never apply partial sections. Legacy path/patch inputs and syntactic-block locators are unsupported.", if config.edit_enforce_seen_lines { "enabled" } else { "disabled" }),
            "input_schema": {
                "type": "object",
                "properties": {
                    "input": {
                        "type": "string",
                        "description": "Hashline patch containing one or more [PATH#TAG] sections. Example: [src/lib.rs#A1B2]\nPUT 10.=11:\n+new line"
                    }
                },
                "required": ["input"],
                "additionalProperties": false
            }
        }),
        crate::config::EditMode::Replace => serde_json::json!({
            "name": "Edit",
            "description": format!(
                "Replace content in one existing local file using ordered old_text/new_text edits. Matching is unique by default; all=true replaces every occurrence. Fuzzy matching is {} at threshold {:.3}. Failures return an Error line with structured diagnostics (ambiguous matches, missing file, or size limits) and never apply partial edits.",
                if config.edit_fuzzy_match { "enabled" } else { "disabled" },
                config.edit_fuzzy_threshold
            ),
            "input_schema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to an existing file" },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": { "type": "string" },
                                "new_text": { "type": "string" },
                                "all": { "type": "boolean", "default": false }
                            },
                            "required": ["old_text", "new_text"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["path", "edits"],
                "additionalProperties": false
            }
        }),
    }
}

fn validate_dependency_graph(catalog: &ToolCatalog) -> Result<()> {
    let mut graph = BTreeMap::new();
    for dependency in TOOL_HARD_DEPENDENCIES {
        ensure!(
            catalog.get(dependency.tool).is_some(),
            "hard dependency references unknown tool '{}'",
            dependency.tool
        );
        ensure!(
            !dependency.requires.contains(&dependency.tool),
            "tool '{}' depends on itself",
            dependency.tool
        );
        for required in dependency.requires {
            ensure!(
                catalog.get(required).is_some(),
                "hard dependency for '{}' references unknown tool '{}'",
                dependency.tool,
                required
            );
        }
        graph.insert(dependency.tool, dependency.requires);
    }
    if let Some(node) = super::first_dependency_cycle(graph.keys().copied(), |node| {
        graph.get(node).copied().unwrap_or_default().to_vec()
    }) {
        bail!("cycle in tool hard dependencies at '{node}'");
    }
    Ok(())
}

fn surface_fingerprint(tools: &[ModelTool]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"mink-tool-surface-v1\0");
    for tool in tools {
        hasher.update(tool.metadata.name.as_bytes());
        hasher.update(b"\0");
        hasher.update(serde_json::to_vec(&tool.schema).unwrap_or_default());
        hasher.update(b"\0");
    }
    crate::capabilities::fingerprint::hex_lower(hasher.finalize())
}

fn surface_fingerprint_with_ptc(
    wire: &[ModelTool],
    programmatic: &[ModelTool],
    mode: crate::ptc::PtcMode,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"mink-tool-surface-ptc-v1\0");
    hasher.update(mode.as_str().as_bytes());
    hasher.update(b"\0wire\0");
    for tool in wire {
        hasher.update(tool.metadata.name.as_bytes());
        hasher.update(b"\0");
        hasher.update(serde_json::to_vec(&tool.schema).unwrap_or_default());
        hasher.update(b"\0");
    }
    hasher.update(b"programmatic\0");
    for tool in programmatic {
        hasher.update(tool.metadata.name.as_bytes());
        hasher.update(b"\0");
        hasher.update(serde_json::to_vec(&tool.schema).unwrap_or_default());
        hasher.update(b"\0");
    }
    crate::capabilities::fingerprint::hex_lower(hasher.finalize())
}

#[cfg(test)]
#[path = "surface_tests.rs"]
mod tests;
