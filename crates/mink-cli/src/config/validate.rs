use super::*;

pub fn validate_runtime_config(cfg: &CliConfig) -> Result<()> {
    if let Some(raw) = &cfg.tui_theme_raw {
        TuiThemeMode::parse(raw)?;
    }
    let resolved = super::layers::to_resolved(cfg);
    mink::config_file::layers::validate_runtime_config(&resolved)
}
