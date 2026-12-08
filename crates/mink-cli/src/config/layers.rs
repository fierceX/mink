use super::*;
use mink::config_file::layers::{ConfigOverrideMask, ResolvedRuntimeConfig};

pub(crate) fn default_home() -> std::path::PathBuf {
    mink::config_file::layers::default_home()
}

pub(crate) fn to_resolved(cfg: &CliConfig) -> ResolvedRuntimeConfig {
    ResolvedRuntimeConfig {
        provider: cfg.provider.clone(),
        generation: cfg.generation.clone(),
        context: cfg.context.clone(),
        tools: cfg.tools.clone(),
        output_format: cfg.output_format,
        verbose: cfg.verbose,
        skills: cfg.skills.clone(),
        session_id: cfg.session_id.clone(),
        log_events: cfg.log_events,
        sandbox: cfg.sandbox.clone(),
        sandbox_python: cfg.sandbox_python.clone(),
        mission_file: cfg.mission_file.clone(),
        mission_content: cfg.mission_content.clone(),
        image_input: cfg.image_input.clone(),
        vision_models: cfg.vision_models.clone(),
        image_limits: cfg.image_limits.clone(),
        signal_policy: cfg.signal_policy,
        llm_recovery: cfg.llm_recovery,
        ptc: cfg.ptc.clone(),
        web: cfg.web,
    }
}

fn from_resolved(cfg: &mut CliConfig, resolved: ResolvedRuntimeConfig) {
    cfg.provider = resolved.provider;
    cfg.generation = resolved.generation;
    cfg.context = resolved.context;
    cfg.tools = resolved.tools;
    cfg.output_format = resolved.output_format;
    cfg.verbose = resolved.verbose;
    cfg.skills = resolved.skills;
    cfg.session_id = resolved.session_id;
    cfg.log_events = resolved.log_events;
    cfg.sandbox = resolved.sandbox;
    cfg.sandbox_python = resolved.sandbox_python;
    cfg.mission_file = resolved.mission_file;
    cfg.mission_content = resolved.mission_content;
    cfg.image_input = resolved.image_input;
    cfg.vision_models = resolved.vision_models;
    cfg.image_limits = resolved.image_limits;
    cfg.signal_policy = resolved.signal_policy;
    cfg.llm_recovery = resolved.llm_recovery;
    cfg.ptc = resolved.ptc;
    cfg.web = resolved.web;
}

pub(crate) fn to_override_mask(overrides: &CliOverrides) -> ConfigOverrideMask {
    ConfigOverrideMask {
        model: overrides.model,
        api_key: overrides.api_key,
        base_url: overrides.base_url,
        output_format: overrides.output_format,
        enabled_tools: overrides.enabled_tools,
        skills: overrides.skills,
        edit_mode: overrides.edit_mode,
        edit_fuzzy_match: overrides.edit_fuzzy_match,
        edit_fuzzy_threshold: overrides.edit_fuzzy_threshold,
        edit_enforce_seen_lines: overrides.edit_enforce_seen_lines,
        ptc_mode: overrides.ptc_mode,
    }
}

pub fn apply_config_file(cfg: &mut CliConfig) -> Result<()> {
    let defaults = CliConfig::default();
    apply_env_defaults(cfg, &defaults)?;
    // SDK 协议模式：所有配置已通过 --config TOML 传入，跳过文件 I/O
    if cfg.agent_jsonl {
        let cli_cfg = cfg.cli_config.take();
        apply_config_sources(cfg, &defaults, None, None, cli_cfg.as_ref());
        apply_sandbox_config(cfg, None, None, cli_cfg.as_ref());
        cfg.cli_config = cli_cfg;
        return Ok(());
    }
    // Priority: CLI > project .minkrc > user ~/.minkrc > env > default.
    // CLI is inferred by comparing the already-parsed config to defaults.
    let cwd = std::env::current_dir().unwrap_or_default();
    let home = default_home();

    let user_cfg = read_config_file(&home.join(".minkrc"))?;
    let project_cfg = read_config_file(&cwd.join(".minkrc"))?;
    let cli_cfg = cfg.cli_config.take();
    apply_config_sources(
        cfg,
        &defaults,
        user_cfg.as_ref(),
        project_cfg.as_ref(),
        cli_cfg.as_ref(),
    );
    apply_sandbox_config(
        cfg,
        user_cfg.as_ref(),
        project_cfg.as_ref(),
        cli_cfg.as_ref(),
    );
    cfg.cli_config = cli_cfg;
    Ok(())
}

pub(super) fn apply_tui_theme_value(cfg: &mut CliConfig, raw: &str) {
    cfg.tui_theme_raw = Some(raw.to_string());
    if let Ok(mode) = TuiThemeMode::parse(raw) {
        cfg.tui_theme = mode;
    }
}

pub(super) fn apply_env_defaults(cfg: &mut CliConfig, defaults: &CliConfig) -> Result<()> {
    let mut resolved = to_resolved(cfg);
    let overrides = to_override_mask(&cfg.cli_overrides);
    mink::config_file::layers::apply_env_defaults(&mut resolved, &overrides, defaults.log_events)?;
    from_resolved(cfg, resolved);
    if let Ok(value) = std::env::var("MINK_TUI_THEME") {
        apply_tui_theme_value(cfg, &value);
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn apply_size_limit_envs(
    cfg: &mut CliConfig,
    tool_result_max_bytes: Option<usize>,
    file_write_max_bytes: Option<usize>,
    max_search_files: Option<usize>,
    max_search_results: Option<usize>,
) {
    let mut resolved = to_resolved(cfg);
    mink::config_file::layers::apply_size_limit_envs(
        &mut resolved,
        tool_result_max_bytes,
        file_write_max_bytes,
        max_search_files,
        max_search_results,
    );
    from_resolved(cfg, resolved);
}

#[cfg(test)]
pub(super) fn apply_log_events_env_value(cfg: &mut CliConfig, value: &str) {
    let mut resolved = to_resolved(cfg);
    mink::config_file::layers::apply_log_events_env_value(&mut resolved, value);
    from_resolved(cfg, resolved);
}

pub(super) fn read_config_file(path: &std::path::Path) -> Result<Option<MinkConfigFile>> {
    let data = match std::fs::read_to_string(path) {
        Ok(d) => d,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!(
                    "[mink] Warning: failed to read config file {}: {}",
                    path.display(),
                    e
                );
            }
            return if e.kind() == std::io::ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(e.into())
            };
        }
    };
    mink::config_file::parse_config_file(&data)
        .map(Some)
        .map_err(|e| anyhow!("failed to parse config file {}: {e}", path.display()))
}

pub(super) fn apply_config_sources(
    cfg: &mut CliConfig,
    _defaults: &CliConfig,
    user_cfg: Option<&MinkConfigFile>,
    project_cfg: Option<&MinkConfigFile>,
    cli_cfg: Option<&MinkConfigFile>,
) {
    let mut resolved = to_resolved(cfg);
    let overrides = to_override_mask(&cfg.cli_overrides);
    let layers: Vec<&MinkConfigFile> = [user_cfg, project_cfg, cli_cfg]
        .into_iter()
        .flatten()
        .collect();
    mink::config_file::layers::apply_config_sources(&mut resolved, &overrides, &layers);
    from_resolved(cfg, resolved);
    for layer in layers {
        if let Some(theme) = layer.tui.theme.as_deref() {
            apply_tui_theme_value(cfg, theme);
        }
    }
}

pub(super) fn apply_sandbox_config(
    cfg: &mut CliConfig,
    user_cfg: Option<&MinkConfigFile>,
    project_cfg: Option<&MinkConfigFile>,
    cli_cfg: Option<&MinkConfigFile>,
) {
    let mut resolved = to_resolved(cfg);
    let layers: Vec<&MinkConfigFile> = [user_cfg, project_cfg, cli_cfg]
        .into_iter()
        .flatten()
        .collect();
    mink::config_file::layers::apply_sandbox_config(&mut resolved, &layers);
    from_resolved(cfg, resolved);
}

pub fn apply_provider_defaults(cfg: &mut CliConfig) -> Result<()> {
    mink::config_file::layers::apply_provider_defaults(&mut cfg.provider)
}

#[cfg(test)]
pub(crate) fn apply_sdk_request_options(
    cfg: &mut CliConfig,
    request: &mink::sdk_protocol::SdkRequest,
) {
    let mut resolved = to_resolved(cfg);
    let overrides = to_override_mask(&cfg.cli_overrides);
    mink::config_file::layers::apply_sdk_request_options(&mut resolved, &overrides, request);
    from_resolved(cfg, resolved);
}
