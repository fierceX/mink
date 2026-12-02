use super::*;

pub fn validate_runtime_config(cfg: &CliConfig) -> Result<()> {
    let resolved = super::layers::to_resolved(cfg);
    mink::config_file::layers::validate_runtime_config(&resolved)
}
