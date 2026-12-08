use super::*;
use mink::config_file::layers::{EnvConfigLayer, EnvParseMode};

/// Server environment overrides (documented server precedence: env wins).
/// Delegates env parsing to `mink::config_file::layers::EnvConfigLayer`.
pub(crate) fn apply_env_overrides(cfg: &mut AgentConfig) {
    let env = match EnvConfigLayer::from_env(EnvParseMode::Lenient {
        warning_prefix: "[mink-server]",
    }) {
        Ok(env) => env,
        Err(error) => {
            eprintln!("[mink-server] Warning: failed to read environment overrides: {error}");
            return;
        }
    };
    apply_env_layer(cfg, &env);
}

pub(crate) fn apply_env_layer(cfg: &mut AgentConfig, env: &EnvConfigLayer) {
    if let Some(ref model) = env.model {
        cfg.model = Some(model.clone());
    }
    if let Some(ref key) = env.api_key {
        cfg.api_key = Some(key.clone());
    }
    if let Some(ref url) = env.base_url {
        cfg.base_url = Some(url.clone());
    }
    if let Some(ref capability) = env.image_input {
        cfg.image_input = Some(capability.clone());
    }
    if let Some(ref models) = env.vision_models {
        cfg.vision_models = Some(models.clone());
    }
    if let Some(policy) = env.signal_policy {
        cfg.signal_policy = Some(policy);
    }
    if let Some(enabled) = env.log_events {
        cfg.log_events = Some(enabled);
    }
    if let Some(n) = env.tool_result_max_bytes {
        cfg.tool_result_max_bytes = Some(n);
    }
    if let Some(n) = env.file_write_max_bytes {
        cfg.file_write_max_bytes = Some(n);
    }
    if let Some(n) = env.max_search_files {
        cfg.max_search_files = Some(n);
    }
    if let Some(n) = env.max_search_results {
        cfg.max_search_results = Some(n);
    }
    if let Some(mode) = env.edit_mode {
        cfg.edit_mode = Some(mode);
    }
    if let Some(enabled) = env.edit_fuzzy_match {
        cfg.edit_fuzzy_match = Some(enabled);
    }
    if let Some(threshold) = env.edit_fuzzy_threshold {
        cfg.edit_fuzzy_threshold = Some(threshold);
    }
    if let Some(enabled) = env.edit_enforce_seen_lines {
        cfg.edit_enforce_seen_lines = Some(enabled);
    }
    if let Some(mode) = env.ptc_mode {
        cfg.ptc.mode = Some(mode.as_str().to_string());
    }
    if let Some(backend) = env.ptc_backend {
        cfg.ptc.backend = Some(backend.as_str().to_string());
    }
    if let Some(strategy) = env.context_strategy {
        cfg.context_strategy = Some(strategy);
    }
    // 嵌入式宿主（移动端）用环境变量覆盖 PTC 后端与沙箱资产位置：`.minkrc`
    // 里的路径是桌面用的，设备上由宿主决定实际位置。
    if let Some(ref wasm_path) = env.sandbox_python_wasm_path {
        cfg.sandbox_python.wasm_path = Some(wasm_path.clone());
    }
    if let Some(ref stdlib_dir) = env.sandbox_python_stdlib_dir {
        cfg.sandbox_python.stdlib_dir = Some(stdlib_dir.clone());
    }
    // 嵌入式宿主用它在没有原生 shell / 原生 Python 的平台上限定工具面。
    if let Some(ref tools) = env.enabled_tools {
        cfg.enabled_tools = Some(tools.clone());
    }
    if let Some(ref sb) = env.sandbox_limits {
        cfg.sandbox.enabled = Some(sb.enabled);
        cfg.sandbox.backend = Some(sb.backend.clone());
        cfg.sandbox.read_dirs = Some(sb.read_dirs.clone());
        cfg.sandbox.write_dirs = Some(sb.write_dirs.clone());
        cfg.sandbox.allow_network = Some(sb.allow_network);
        cfg.sandbox.max_memory_mb = Some(sb.max_memory_mb);
        cfg.sandbox.max_pids = Some(sb.max_pids);
        cfg.sandbox.timeout_secs = Some(sb.timeout_secs);
    }
}
