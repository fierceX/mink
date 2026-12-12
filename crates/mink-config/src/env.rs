use crate::*;
use anyhow::anyhow;
use std::path::PathBuf;
/// Resolve default `MINK_HOME` root from `MINK_HOME`, falling back to `HOME` or `.`.
pub fn default_home() -> PathBuf {
    PathBuf::from(
        std::env::var("MINK_HOME")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| String::from(".")),
    )
}

fn parse_bool_value(name: &str, value: &str) -> Result<bool> {
    parse_bool_env(value).map_err(|_| anyhow!("{name} requires true or false"))
}

/// Parse a boolean environment variable (`1/true/yes/on` vs `0/false/no/off`).
pub fn parse_bool_env(value: &str) -> std::result::Result<bool, &'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err("expected true or false"),
    }
}

/// Error-handling mode for parsing environment configuration layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvParseMode {
    /// Fail on invalid structured env values (CLI / `sdk-bin` startup), while
    /// warning on soft numeric/JSON overrides (`*_MAX_*`, `LOG_EVENTS`, `MINK_LIMITS`).
    Strict,
    /// Log a warning and ignore any malformed value without aborting startup.
    Lenient { warning_prefix: &'static str },
}

/// Canonical parsed representation of all supported `mink` environment overrides.
#[derive(Clone, Default, PartialEq)]
pub struct EnvConfigLayer<I = bool> {
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub image_input: Option<I>,
    pub vision_models: Option<Vec<String>>,
    pub signal_policy: Option<SignalPolicy>,
    pub log_events: Option<bool>,
    pub tool_result_max_bytes: Option<usize>,
    pub file_write_max_bytes: Option<usize>,
    pub max_search_files: Option<usize>,
    pub max_search_results: Option<usize>,
    pub edit_mode: Option<EditMode>,
    pub edit_fuzzy_match: Option<bool>,
    pub edit_fuzzy_threshold: Option<f64>,
    pub edit_enforce_seen_lines: Option<bool>,
    pub ptc_mode: Option<PtcMode>,
    pub ptc_backend: Option<PtcBackendKind>,
    pub context_strategy: Option<ContextStrategy>,
    pub sandbox_python_wasm_path: Option<String>,
    pub sandbox_python_stdlib_dir: Option<String>,
    pub enabled_tools: Option<Vec<String>>,
    pub sandbox_limits: Option<SandboxConfig>,
}

impl<I> std::fmt::Debug for EnvConfigLayer<I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnvConfigLayer { .. }")
    }
}
pub trait ImageSetting: Default {
    fn parse_image_input(value: &str) -> Result<Self>;
}
impl ImageSetting for bool {
    fn parse_image_input(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" => Ok(true),
            "off" | "false" | "0" => Ok(false),
            _ => bail!("invalid image_input: expected on or off"),
        }
    }
}
impl<I: ImageSetting> EnvConfigLayer<I> {
    /// Read and parse environment overrides from [`std::env::var`].
    pub fn from_env(mode: EnvParseMode) -> Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok(), mode)
    }

    /// Parse environment overrides from a caller-provided lookup function.
    pub fn from_lookup<F>(mut lookup: F, mode: EnvParseMode) -> Result<Self>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let mut layer = Self {
            model: non_empty_env(&mut lookup, "MODEL"),
            api_key: non_empty_env(&mut lookup, "DEEPSEEK_API_KEY"),
            base_url: non_empty_env(&mut lookup, "DEEPSEEK_BASE_URL"),
            ..Self::default()
        };

        if let Some(value) = lookup("MINK_IMAGE_INPUT") {
            layer.image_input = parse_strict_or_warn(
                mode,
                "MINK_IMAGE_INPUT",
                &value,
                I::parse_image_input(&value),
            )?;
        }
        if let Some(value) = lookup("MINK_VISION_MODELS") {
            layer.vision_models = Some(split_csv(&value));
        }
        if let Some(value) = lookup("MINK_SIGNAL_POLICY") {
            layer.signal_policy = parse_strict_or_warn(
                mode,
                "MINK_SIGNAL_POLICY",
                &value,
                SignalPolicy::parse(&value),
            )?;
        }
        if let Some(value) = lookup("LOG_EVENTS") {
            layer.log_events = parse_soft_or_warn(
                mode,
                "LOG_EVENTS",
                &value,
                parse_bool_value("LOG_EVENTS", &value),
            );
        }
        layer.tool_result_max_bytes = parse_usize_env(&mut lookup, mode, "TOOL_RESULT_MAX_BYTES");
        layer.file_write_max_bytes = parse_usize_env(&mut lookup, mode, "FILE_WRITE_MAX_BYTES");
        layer.max_search_files = parse_usize_env(&mut lookup, mode, "MAX_SEARCH_FILES");
        layer.max_search_results = parse_usize_env(&mut lookup, mode, "MAX_SEARCH_RESULTS");

        if let Some(value) = lookup("MINK_EDIT_MODE") {
            layer.edit_mode =
                parse_strict_or_warn(mode, "MINK_EDIT_MODE", &value, EditMode::parse(&value))?;
        }
        if let Some(value) = lookup("MINK_EDIT_FUZZY_MATCH") {
            layer.edit_fuzzy_match = parse_strict_or_warn(
                mode,
                "MINK_EDIT_FUZZY_MATCH",
                &value,
                parse_bool_value("MINK_EDIT_FUZZY_MATCH", &value),
            )?;
        }
        if let Some(value) = lookup("MINK_EDIT_FUZZY_THRESHOLD") {
            layer.edit_fuzzy_threshold = parse_strict_or_warn(
                mode,
                "MINK_EDIT_FUZZY_THRESHOLD",
                &value,
                value.parse::<f64>().map_err(|_| {
                    anyhow!("MINK_EDIT_FUZZY_THRESHOLD requires a number in 0.0..=1.0")
                }),
            )?;
        }
        if let Some(value) = lookup("MINK_EDIT_ENFORCE_SEEN_LINES") {
            layer.edit_enforce_seen_lines = parse_strict_or_warn(
                mode,
                "MINK_EDIT_ENFORCE_SEEN_LINES",
                &value,
                parse_bool_value("MINK_EDIT_ENFORCE_SEEN_LINES", &value),
            )?;
        }
        if let Some(value) = lookup("MINK_PTC_MODE") {
            layer.ptc_mode =
                parse_strict_or_warn(mode, "MINK_PTC_MODE", &value, PtcMode::parse(&value))?;
        }
        if let Some(value) = lookup("MINK_PTC_BACKEND") {
            layer.ptc_backend = parse_strict_or_warn(
                mode,
                "MINK_PTC_BACKEND",
                &value,
                PtcBackendKind::parse(&value),
            )?;
        }
        if let Some(value) = lookup("MINK_CONTEXT_STRATEGY") {
            layer.context_strategy = parse_strict_or_warn(
                mode,
                "MINK_CONTEXT_STRATEGY",
                &value,
                ContextStrategy::parse(&value),
            )?;
        }
        layer.sandbox_python_wasm_path = non_empty_env(&mut lookup, "MINK_SANDBOX_PYTHON_WASM");
        layer.sandbox_python_stdlib_dir = non_empty_env(&mut lookup, "MINK_SANDBOX_PYTHON_STDLIB");
        if let Some(value) = lookup("MINK_ENABLED_TOOLS") {
            let tools = split_csv(&value);
            if !tools.is_empty() {
                layer.enabled_tools = Some(tools);
            }
        }
        if let Some(json) = lookup("MINK_LIMITS") {
            layer.sandbox_limits = parse_sandbox_limits(&json, warning_prefix(mode));
        }

        Ok(layer)
    }
}

fn warning_prefix(mode: EnvParseMode) -> &'static str {
    match mode {
        EnvParseMode::Strict => "[mink]",
        EnvParseMode::Lenient { warning_prefix } => warning_prefix,
    }
}

pub fn non_empty_env<F: FnMut(&str) -> Option<String>>(
    lookup: &mut F,
    name: &str,
) -> Option<String> {
    lookup(name).filter(|value| !value.trim().is_empty())
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_strict_or_warn<T>(
    mode: EnvParseMode,
    name: &str,
    raw: &str,
    parsed: Result<T>,
) -> Result<Option<T>> {
    match parsed {
        Ok(value) => Ok(Some(value)),
        Err(error) => match mode {
            EnvParseMode::Strict => Err(error),
            EnvParseMode::Lenient { warning_prefix } => {
                eprintln!("{warning_prefix} Warning: ignoring {name}={raw:?}: {error}");
                Ok(None)
            }
        },
    }
}

fn parse_soft_or_warn<T>(
    mode: EnvParseMode,
    name: &str,
    raw: &str,
    parsed: Result<T>,
) -> Option<T> {
    match parsed {
        Ok(value) => Some(value),
        Err(error) => {
            eprintln!(
                "{} Warning: ignoring {name}={raw:?}: {error}",
                warning_prefix(mode)
            );
            None
        }
    }
}

fn parse_usize_env<F: FnMut(&str) -> Option<String>>(
    lookup: &mut F,
    mode: EnvParseMode,
    name: &str,
) -> Option<usize> {
    let raw = lookup(name)?;
    parse_soft_or_warn(
        mode,
        name,
        &raw,
        raw.parse::<usize>().map_err(|e| anyhow!("{e}")),
    )
}

pub fn parse_sandbox_limits(json: &str, prefix: &str) -> Option<SandboxConfig> {
    match serde_json::from_str::<SandboxConfig>(json) {
        Ok(sb) if sb.enabled => Some(sb),
        Ok(_) => None,
        Err(error) => {
            eprintln!("{prefix} Warning: ignoring invalid MINK_LIMITS: {error}");
            None
        }
    }
}
