use crate::llm::client::TokenParamKind;
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::path::PathBuf;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Human,
    StreamJson,
}

/// Runtime-selected wire protocol and matching engine for the `Edit` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EditMode {
    #[default]
    Hashline,
    Replace,
}

impl EditMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "hashline" => Ok(Self::Hashline),
            "replace" => Ok(Self::Replace),
            _ => bail!("invalid edit_mode {value:?}; expected 'hashline' or 'replace'"),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hashline => "hashline",
            Self::Replace => "replace",
        }
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SignalPolicy {
    Off,
    Evidence,
    StateOps,
    Restart,
    #[default]
    Full,
}

impl SignalPolicy {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "evidence" => Ok(Self::Evidence),
            "state_ops" | "state-ops" => Ok(Self::StateOps),
            "restart" => Ok(Self::Restart),
            "full" => Ok(Self::Full),
            _ => bail!(
                "invalid signal policy {value:?}; expected off, evidence, state_ops, restart, or full"
            ),
        }
    }

    pub fn enabled(self) -> bool {
        self != Self::Off
    }

    pub fn allows_state_ops(self) -> bool {
        self >= Self::StateOps
    }

    pub fn allows_restart(self) -> bool {
        self >= Self::Restart
    }

    pub fn allows_handover(self) -> bool {
        self >= Self::Full
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModel {
    pub requested: String,
    pub actual: String,
    pub label: String,
    pub alias: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ModelResolver {
    aliases: BTreeMap<String, String>,
}

impl ModelResolver {
    pub fn new(custom_aliases: &BTreeMap<String, String>) -> Self {
        let mut aliases = BTreeMap::from([
            ("flash".to_string(), "deepseek-v4-flash".to_string()),
            ("pro".to_string(), "deepseek-v4-pro".to_string()),
        ]);
        for (alias, model) in custom_aliases {
            let alias = alias.trim();
            let model = model.trim();
            if !alias.is_empty() && !model.is_empty() {
                aliases.insert(alias.to_string(), model.to_string());
            }
        }
        Self { aliases }
    }

    /// The alias table this resolver answers from: defaults plus the configured
    /// custom aliases. Control surfaces list exactly what the runtime honours.
    pub fn aliases(&self) -> &BTreeMap<String, String> {
        &self.aliases
    }

    pub fn resolve(&self, model: &str) -> ResolvedModel {
        let requested = model.trim();
        let requested = if requested.is_empty() {
            "flash"
        } else {
            requested
        };
        if let Some(actual) = self.aliases.get(requested) {
            return ResolvedModel {
                requested: requested.to_string(),
                actual: actual.clone(),
                label: requested.to_string(),
                alias: Some(requested.to_string()),
            };
        }
        ResolvedModel {
            requested: requested.to_string(),
            actual: requested.to_string(),
            label: requested.to_string(),
            alias: None,
        }
    }
}

/// Bounded LLM recovery policy.
///
/// The format window bounds how many self-correction rounds a turn may spend
/// on model-output format errors; the request retry budget bounds repeated
/// physical attempts of one logical request. Both are plain configuration —
/// there is deliberately no pluggable strategy layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LlmRecoveryPolicy {
    /// Sliding window of completed rounds used to bound format errors.
    pub format_window_size: usize,
    /// Format errors tolerated inside the window before the turn ends.
    pub format_max_errors: usize,
    /// Retry calls allowed beyond the first attempt of one logical request.
    pub request_max_retries: u32,
    /// Optional total deadline for one logical request (all attempts and
    /// waits). `None` keeps the pre-existing per-attempt timeouts only.
    pub request_timeout_secs: Option<u64>,
}

impl Default for LlmRecoveryPolicy {
    fn default() -> Self {
        Self {
            format_window_size: 10,
            format_max_errors: 3,
            request_max_retries: 3,
            request_timeout_secs: None,
        }
    }
}

pub(crate) fn validate_timeout(name: &str, seconds: u64) -> Result<()> {
    if std::time::Instant::now()
        .checked_add(std::time::Duration::from_secs(seconds))
        .is_none()
    {
        bail!("{name} exceeds the platform clock range");
    }
    Ok(())
}

impl LlmRecoveryPolicy {
    pub(crate) fn request_deadline(&self) -> Option<std::time::Instant> {
        let now = std::time::Instant::now();
        // A platform clock near its upper bound must expire, never panic or
        // silently disable an explicitly configured deadline.
        self.request_timeout_secs.map(|s| {
            now.checked_add(std::time::Duration::from_secs(s))
                .unwrap_or(now)
        })
    }
    pub fn validate(&self) -> Result<()> {
        if !(1..=1024).contains(&self.format_window_size) {
            bail!("format_window_size must be between 1 and 1024");
        }
        if self.format_max_errors >= self.format_window_size {
            bail!("format_max_errors must be less than format_window_size");
        }
        if self.request_max_retries > 16 {
            bail!("request_max_retries must be at most 16");
        }
        if let Some(seconds) = self.request_timeout_secs {
            validate_timeout("request_timeout_secs", seconds)?;
        }
        if self.request_timeout_secs == Some(0) {
            bail!("request_timeout_secs must be greater than 0 when set");
        }
        Ok(())
    }
}

/// Context management strategy for model-visible projection vs automatic compaction.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextStrategy {
    #[default]
    AutoOnly,
    ForkCurator,
}

impl ContextStrategy {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto_only" | "auto-only" => Ok(Self::AutoOnly),
            "fork_curator" | "fork-curator" => Ok(Self::ForkCurator),
            other => {
                bail!("invalid context strategy {other:?}; expected 'auto_only' or 'fork_curator'")
            }
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AutoOnly => "auto_only",
            Self::ForkCurator => "fork_curator",
        }
    }
}

/// CPython WASI 沙箱工具的运行时配置（从 .minkrc 的 `[sandbox_python]` 加载）。
#[derive(Debug, Clone)]
pub struct SandboxPythonConfig {
    pub wasm_path: String,
    pub stdlib_dir: String,
    pub timeout: u64,
    pub max_memory_mb: usize,
    pub read_dirs: Vec<String>,
    pub write_dirs: Vec<String>,
    pub package_dirs: Vec<String>,
}

impl Default for SandboxPythonConfig {
    fn default() -> Self {
        Self {
            wasm_path: "cpython-wasi/python.wasm".into(),
            stdlib_dir: "cpython-wasi".into(),
            timeout: 30,
            max_memory_mb: 256,
            read_dirs: Vec::new(),
            write_dirs: Vec::new(),
            package_dirs: Vec::new(),
        }
    }
}

/// Detection-weight ladder for edit-loop signals.
///
/// Kept alongside the other signal parameters so every heuristic weight has
/// one validated home instead of being a bare literal in the collector.
#[derive(Debug, Clone)]
pub(crate) struct EditLoopWeights {
    pub five_edits: f64,
    pub six_edits: f64,
    pub excess_edits: f64,
}

impl Default for EditLoopWeights {
    fn default() -> Self {
        Self {
            five_edits: 0.6,
            six_edits: 0.8,
            excess_edits: 0.9,
        }
    }
}

/// Fixed runtime constants for the signal algorithm.
#[derive(Debug, Clone)]
pub(crate) struct SignalConfig {
    /// B >= remind_threshold 时无响应。
    pub remind_threshold: f64,
    /// B < warn_threshold 时升级为 Warning 级响应。
    pub warn_threshold: f64,
    /// B < abort_threshold 时中止（用户接管/降级重启）。
    pub abort_threshold: f64,
    /// Beta 先验 alpha（成功证据）。
    pub alpha_prior: f64,
    /// Beta 先验 beta（失败证据）。
    pub beta_prior: f64,
    /// 滑动窗口大小。
    pub window_size: usize,
    /// 工具调用历史窗口；回滚窗口与该值保持同一来源。
    pub seq_window: usize,
    /// 每用户输入结束时对信念的衰减因子（0 = 完全重置，1 = 不衰减）。
    pub decay_per_input: f64,
    /// 轨迹证据注入的字符预算。
    pub evidence_max_chars: usize,
    /// 证据新鲜度去重窗口：最近 N 次注入哈希内不重复注入。
    pub evidence_dedup_window: usize,
    /// 恢复守卫连续拦截上限；达到后绕过守卫并强制证据注入。
    pub guard_max_blocks: usize,
    /// 注入后的冷却轮数。
    pub cooldown_turns: usize,
    /// Edit-loop 检测权重阶梯。
    pub edit_loop_weights: EditLoopWeights,
    /// Fresh recovery agent 的最大内部轮数。
    pub replan_max_turns: i32,
    /// Fresh recovery agent 的最大输出长度。
    pub replan_token_budget: i32,
}

impl Default for SignalConfig {
    fn default() -> Self {
        Self {
            remind_threshold: 0.70,
            warn_threshold: 0.50,
            abort_threshold: 0.30,
            alpha_prior: 3.0,
            beta_prior: 1.0,
            window_size: 16,
            seq_window: 6,
            decay_per_input: 0.6,
            evidence_max_chars: 4_000,
            evidence_dedup_window: 6,
            guard_max_blocks: 3,
            cooldown_turns: 3,
            edit_loop_weights: EditLoopWeights::default(),
            replan_max_turns: 12,
            replan_token_budget: 24_000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub web: WebOptions,
    pub model: String,
    pub model_aliases: BTreeMap<String, String>,
    pub openai_reasoning_effort: Option<String>,
    pub openai_include_usage: bool,
    pub openai_token_param: TokenParamKind,
    pub openai_tool_choice: Option<serde_json::Value>,
    pub openai_extra_body: BTreeMap<String, serde_json::Value>,
    /// provider HTTP 请求总超时（秒）：单次物理请求（含响应体读取）超过该值会被
    /// 传输层中断并归入可重试故障；`0` 表示不设总超时，此时长流式生成只受
    /// `llm_first_event_timeout_secs` / `llm_idle_timeout_secs` 兜底。
    /// 默认 [`DEFAULT_PROVIDER_HTTP_TIMEOUT_SECS`]；这是传输层配置，不属于
    /// `llm_recovery` 恢复策略。
    pub provider_http_timeout_secs: u64,
    pub max_tokens: i32,
    pub tool_timeout_secs: i32,
    /// 单次 Bash/Python/自定义工具调用的超时上限（显式 `timeout` 与全局
    /// `tool_timeout_secs` 都不得超过该值）。默认 7200 秒。
    pub tool_timeout_max_secs: i32,
    /// 子代理执行超时（秒），默认 30 分钟。
    pub sub_agent_timeout_secs: i32,
    /// Maximum delegation depth for sub-agents. `0` disables delegation;
    /// the default `1` preserves the historical single-level behavior.
    pub sub_agent_max_depth: u32,
    pub llm_first_event_timeout_secs: i32,
    pub llm_idle_timeout_secs: i32,
    pub llm_wait_heartbeat_secs: i32,
    pub tool_result_max_bytes: usize,
    pub file_write_max_bytes: usize,
    pub edit_mode: EditMode,
    pub edit_fuzzy_match: bool,
    pub edit_fuzzy_threshold: f64,
    pub edit_enforce_seen_lines: bool,
    pub max_search_files: usize,
    pub max_search_results: usize,
    pub output_format: OutputFormat,
    pub verbose: bool,
    pub api_key: String,
    pub base_url: String,
    pub prompt: String,
    pub max_turns: i32,
    pub max_context_tokens: usize,
    pub context_compact_pct: u8,
    pub context_reserve_tokens: usize,
    pub context_compact_tail_tokens: usize,
    pub context_compact_max_output_tokens: i32,
    pub context_compact_input_reduction: bool,
    pub context_strategy: ContextStrategy,
    pub skills: Vec<String>,
    pub interactive: bool,
    pub session_id: String,
    pub continue_session: bool,
    pub log_events: bool,
    /// 沙箱配置（从 .minkrc 加载）
    pub sandbox: SandboxConfig,
    /// CPython WASI 沙箱工具配置
    pub sandbox_python: SandboxPythonConfig,
    /// Programmatic Tool Calling (PTC) 配置
    pub ptc: crate::ptc::PtcConfig,
    /// 自定义系统提示词文件（MISSION.md）
    pub mission_file: Option<PathBuf>,
    /// 内联 mission 内容（通过 SDK 协议传入，不写临时文件）
    pub mission_content: Option<String>,
    /// 工具选择：`None` 使用默认工具集；`Some(vec![])` 不启用任何工具。
    pub enabled_tools: Option<Vec<String>>,
    /// Tool approval mode.
    pub tool_approval_mode: ToolApprovalMode,
    /// Per-tool approval overrides keyed by tool name.
    pub tool_approval: BTreeMap<String, ToolApprovalPolicy>,
    pub signal_policy: SignalPolicy,
    /// Bounded format-error window and request-retry budget.
    pub llm_recovery: LlmRecoveryPolicy,
    pub(crate) signal: SignalConfig,
    /// Explicit image-input capability override. Priority: explicit config
    /// over backend declaration, then Unsupported (v7 §3.1). `None` defers
    /// to the backend. MVP: not configurable via CLI/.minkrc; SDK embedding
    /// may set it programmatically.
    pub image_input: Option<crate::capabilities::model_capabilities::ImageInputCapability>,
    /// User-facing image limit overrides (`[provider.image]` in .minkrc /
    /// `AgentOptions::with_image_limits`). Applied on top of the resolved
    /// capability; never enables an `Unsupported` session.
    pub image_limits: Option<crate::capabilities::model_capabilities::ImageLimitsOverrides>,
    /// Model ids that the default OpenAI-compatible backend declares as
    /// image-capable. The built-in vision catalog entry is included by
    /// default so the stock CLI works against vision models without extra
    /// configuration; unknown models stay text-only (fail closed).
    pub vision_models: Vec<String>,
}
/// Built-in model ids that declare image input (v7 §3.1). Single source for
/// `ResolvedConfig::default` and CLI router wiring.
pub fn vision_model_defaults() -> Vec<String> {
    vec!["deepseek-v4-flash-vision-exp".to_string()]
}

/// Independent opt-ins for client retrieval and DeepSeek conversation tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebOptions {
    pub client: bool,
    pub native_search: bool,
    pub native_read_url: bool,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebOptionOverrides {
    pub client: Option<bool>,
    pub native_search: Option<bool>,
    pub native_read_url: Option<bool>,
}

impl WebOptionOverrides {
    pub fn apply(&self, options: &mut WebOptions) {
        options.client = self.client.unwrap_or(options.client);
        options.native_search = self.native_search.unwrap_or(options.native_search);
        options.native_read_url = self.native_read_url.unwrap_or(options.native_read_url);
    }
}

impl Default for ResolvedConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            model_aliases: BTreeMap::new(),
            openai_reasoning_effort: Some("max".to_string()),
            openai_include_usage: true,
            openai_token_param: TokenParamKind::MaxTokens,
            openai_tool_choice: None,
            openai_extra_body: BTreeMap::new(),
            provider_http_timeout_secs: DEFAULT_PROVIDER_HTTP_TIMEOUT_SECS,
            max_tokens: 81920,
            tool_timeout_secs: 7_200,
            tool_timeout_max_secs: 7_200,
            sub_agent_timeout_secs: 1_800,
            sub_agent_max_depth: 1,
            llm_first_event_timeout_secs: 60,
            llm_idle_timeout_secs: 90,
            llm_wait_heartbeat_secs: 30,
            tool_result_max_bytes: 100_000,
            file_write_max_bytes: 1_048_576,
            edit_mode: EditMode::Hashline,
            edit_fuzzy_match: true,
            edit_fuzzy_threshold: 0.95,
            edit_enforce_seen_lines: false,
            max_search_files: 5000,
            max_search_results: 1000,
            output_format: OutputFormat::Human,
            verbose: false,
            api_key: String::new(),
            base_url: String::new(),
            prompt: String::new(),
            max_turns: 200,
            max_context_tokens: 1_000_000,
            context_compact_pct: 94,
            context_reserve_tokens: 64_000,
            context_compact_tail_tokens: 256_000,
            context_compact_max_output_tokens: 8_192,
            context_compact_input_reduction: false,
            context_strategy: ContextStrategy::default(),
            skills: Vec::new(),
            interactive: false,
            session_id: String::new(),
            continue_session: false,
            log_events: true,
            sandbox: SandboxConfig::default(),
            sandbox_python: SandboxPythonConfig::default(),
            ptc: crate::ptc::PtcConfig::default(),
            web: WebOptions::default(),
            mission_file: None,
            mission_content: None,
            enabled_tools: None,
            tool_approval_mode: ToolApprovalMode::Yolo,
            tool_approval: BTreeMap::new(),
            signal_policy: SignalPolicy::Full,
            llm_recovery: LlmRecoveryPolicy::default(),
            signal: SignalConfig::default(),
            image_input: None,
            image_limits: None,
            vision_models: vision_model_defaults(),
        }
    }
}

/// provider HTTP 请求总超时的默认值（秒）。单次物理请求（含流式响应体读取）超过该值
/// 会被传输层中断并归入可重试故障；长文档生成等长流式场景应调大或设 `0`。
pub const DEFAULT_PROVIDER_HTTP_TIMEOUT_SECS: u64 = 7_200;

pub fn api_url(cfg: &ResolvedConfig) -> String {
    let base = if cfg.base_url.is_empty() {
        "https://api.deepseek.com/v1"
    } else {
        cfg.base_url.as_str()
    };
    format!("{}/chat/completions", base.trim_end_matches('/'))
}

pub fn model_resolver(cfg: &ResolvedConfig) -> ModelResolver {
    ModelResolver::new(&cfg.model_aliases)
}

#[cfg(test)]
pub fn validate_runtime_config(cfg: &ResolvedConfig) -> Result<()> {
    validate_runtime_config_with_options(cfg, false)
}

pub(crate) fn validate_runtime_config_with_options(
    cfg: &ResolvedConfig,
    has_custom_ptc_runtime: bool,
) -> Result<()> {
    validate_runtime_limits(
        cfg.edit_fuzzy_threshold,
        cfg.max_tokens,
        cfg.max_turns,
        cfg.context_compact_pct,
        cfg.context_reserve_tokens,
        cfg.context_compact_tail_tokens,
        cfg.context_compact_max_output_tokens,
        cfg.max_context_tokens,
    )?;
    if cfg.tool_timeout_secs <= 0 {
        bail!("tool_timeout_secs must be greater than 0");
    }
    if cfg.tool_timeout_max_secs < 5 {
        bail!("tool_timeout_max_secs must be at least 5 seconds");
    }
    if cfg.sub_agent_timeout_secs <= 0 {
        bail!("sub_agent_timeout_secs must be greater than 0");
    }
    if cfg.sub_agent_max_depth > 3 {
        bail!("sub_agent_max_depth must be between 0 and 3");
    }
    if cfg.llm_first_event_timeout_secs < 0 {
        bail!("llm_first_event_timeout_secs must be zero or greater");
    }
    if cfg.llm_idle_timeout_secs < 0 {
        bail!("llm_idle_timeout_secs must be zero or greater");
    }
    if cfg.llm_wait_heartbeat_secs < 0 {
        bail!("llm_wait_heartbeat_secs must be zero or greater");
    }
    validate_timeout("provider.http_timeout_secs", cfg.provider_http_timeout_secs)?;
    validate_timeout("sandbox.timeout_secs", cfg.sandbox.timeout_secs)?;
    cfg.llm_recovery.validate()?;
    cfg.ptc
        .validate_for_runtime(&cfg.sandbox_python, has_custom_ptc_runtime)?;
    Ok(())
}

/// 与配置来源无关的运行时限值校验（CLI / SDK / 库入口共用的唯一实现）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn validate_runtime_limits(
    edit_fuzzy_threshold: f64,
    max_tokens: i32,
    max_turns: i32,
    context_compact_pct: u8,
    context_reserve_tokens: usize,
    context_compact_tail_tokens: usize,
    context_compact_max_output_tokens: i32,
    max_context_tokens: usize,
) -> Result<()> {
    if !edit_fuzzy_threshold.is_finite() || !(0.0..=1.0).contains(&edit_fuzzy_threshold) {
        bail!("edit_fuzzy_threshold must be a finite number in 0.0..=1.0");
    }
    if max_tokens <= 0 {
        bail!("max_tokens must be greater than 0");
    }
    if max_turns <= 0 {
        bail!("max_turns must be greater than 0");
    }
    if !(1..=100).contains(&context_compact_pct) {
        bail!("context_compact_pct must be between 1 and 100");
    }
    if context_reserve_tokens == 0 {
        bail!("context_reserve_tokens must be greater than 0");
    }
    if context_compact_tail_tokens == 0 {
        bail!("context_compact_tail_tokens must be greater than 0");
    }
    if context_compact_max_output_tokens <= 0 {
        bail!("context_compact_max_output_tokens must be greater than 0");
    }
    // NOTE: signal thresholds/weights are not validated here — SignalConfig is
    // crate-private with no production mutation path (only SignalPolicy is
    // externally settable), so validating the constant defaults was dead code.
    if max_context_tokens == 0 {
        return Ok(());
    }

    let max_context = max_context_tokens;
    if context_reserve_tokens >= max_context {
        bail!(
            "context_reserve_tokens ({}) must be less than max_context ({max_context})",
            context_reserve_tokens
        );
    }
    // 软额度：`context_compact_tail_tokens` 与 `context_compact_max_output_tokens` 是
    // 目标而不是地板——切点选择会按可用空间收紧热尾部，摘要请求的输出 cap 也会按
    // 「输入 + 输出 ≤ 窗口」动态下调（低于最小实用输出时转确定性应急 checkpoint）。
    // 因此这里不再对 S/T 的组合做硬校验：小窗口 + 大软目标仍可初始化，行为由每次
    // 请求的实际预算决定。硬约束只有 `reserve < 窗口`（决定响应预留）。
    let compact_output = usize::try_from(context_compact_max_output_tokens)
        .map_err(|_| anyhow::anyhow!("context_compact_max_output_tokens is too large"))?;
    let _ = (compact_output, context_compact_tail_tokens, max_context);
    Ok(())
}
// ── Sandbox configuration ──────────────────────────────────────────

/// 沙箱限制配置 — 从 `.minkrc` 的 `[sandbox]` 段或环境变量 `MINK_LIMITS` 加载。
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    /// 是否启用沙箱（自举重新执行）
    pub enabled: bool,
    /// 沙箱后端: "auto" | "nsjail" | "bwrap" | "sandbox-exec" | "off"
    pub backend: String,
    /// 允许读取的目录白名单（相对于 cwd 或绝对路径）
    pub read_dirs: Vec<String>,
    /// 允许写入的目录白名单
    pub write_dirs: Vec<String>,
    /// 允许网络访问（含 LLM API 调用）
    pub allow_network: bool,
    /// 最大内存（MB）
    pub max_memory_mb: u64,
    /// 最大进程数
    pub max_pids: u32,
    /// 超时（秒）
    pub timeout_secs: u64,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            backend: "auto".into(),
            read_dirs: Vec::new(),
            write_dirs: Vec::new(),
            allow_network: true,
            max_memory_mb: 1024,
            max_pids: 64,
            timeout_secs: 7_200,
        }
    }
}

impl SandboxConfig {
    /// 是否实际需要沙箱（enabled 且 backend 不为 "off"）
    pub fn is_active(&self) -> bool {
        self.enabled && self.backend != "off"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolApprovalMode {
    AlwaysAsk,
    Write,
    Yolo,
}

impl ToolApprovalMode {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "always-ask" => Ok(Self::AlwaysAsk),
            "write" => Ok(Self::Write),
            "yolo" => Ok(Self::Yolo),
            _ => bail!("unknown approval mode: {raw}. Use always-ask, write, or yolo"),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolApprovalPolicy {
    Allow,
    Deny,
    Prompt,
}

#[cfg(test)]
mod validation_tests {
    use super::*;

    #[test]
    fn max_turns_must_be_positive() {
        let mut cfg = ResolvedConfig {
            max_turns: 0,
            ..ResolvedConfig::default()
        };
        assert!(
            validate_runtime_config(&cfg)
                .unwrap_err()
                .to_string()
                .contains("max_turns must be greater than 0")
        );
        cfg.max_turns = -3;
        assert!(validate_runtime_config(&cfg).is_err());
    }

    #[test]
    fn soft_compaction_targets_may_exceed_the_window() {
        // 热尾部与摘要输出是软目标：运行时按每次请求的剩余空间收紧（动态 cap），
        // 因此组合超过窗口不再是配置错误——小窗口 + 大软目标必须能初始化。
        let cfg = ResolvedConfig {
            max_context_tokens: 200_000,
            context_reserve_tokens: 190_000,
            max_tokens: 180_000,
            context_compact_tail_tokens: 10_000,
            context_compact_max_output_tokens: 150_000,
            ..ResolvedConfig::default()
        };
        assert!(validate_runtime_config(&cfg).is_ok());

        // 极值也不再需要三项相加比较，不会回绕或 panic。
        let huge = ResolvedConfig {
            max_context_tokens: usize::MAX,
            context_reserve_tokens: 1,
            max_tokens: 1,
            context_compact_tail_tokens: usize::MAX - 2,
            context_compact_max_output_tokens: i32::MAX,
            ..ResolvedConfig::default()
        };
        assert!(validate_runtime_config(&huge).is_ok());

        // 硬约束保留：reserve 必须小于窗口。
        let bad = ResolvedConfig {
            max_context_tokens: 64_000,
            context_reserve_tokens: 64_000,
            ..ResolvedConfig::default()
        };
        let err = validate_runtime_config(&bad).unwrap_err().to_string();
        assert!(err.contains("context_reserve_tokens"), "{err}");
    }

    #[test]
    fn tool_timeout_max_must_be_at_least_five_seconds() {
        let mut cfg = ResolvedConfig {
            tool_timeout_max_secs: 4,
            ..ResolvedConfig::default()
        };
        assert!(
            validate_runtime_config(&cfg)
                .unwrap_err()
                .to_string()
                .contains("tool_timeout_max_secs must be at least 5 seconds")
        );
        cfg.tool_timeout_max_secs = 5;
        assert!(validate_runtime_config(&cfg).is_ok());
    }

    #[test]
    fn long_run_defaults_allow_extended_work() {
        let cfg = ResolvedConfig::default();
        assert_eq!(cfg.max_turns, 200);
        assert_eq!(cfg.sub_agent_timeout_secs, 1_800);
        assert_eq!(cfg.tool_timeout_secs, 7_200);
        assert_eq!(cfg.tool_timeout_max_secs, 7_200);
        assert_eq!(cfg.provider_http_timeout_secs, 7_200);
        assert_eq!(cfg.sandbox.timeout_secs, 7_200);
    }

    #[test]
    fn sub_agent_depth_defaults_to_one_and_is_bounded() {
        let cfg = ResolvedConfig::default();
        assert_eq!(cfg.sub_agent_max_depth, 1);
        assert!(validate_runtime_config(&cfg).is_ok());

        let too_deep = ResolvedConfig {
            sub_agent_max_depth: 4,
            ..ResolvedConfig::default()
        };
        assert!(
            validate_runtime_config(&too_deep)
                .unwrap_err()
                .to_string()
                .contains("sub_agent_max_depth must be between 0 and 3")
        );
        let disabled = ResolvedConfig {
            sub_agent_max_depth: 0,
            ..ResolvedConfig::default()
        };
        assert!(validate_runtime_config(&disabled).is_ok());

        let zero_timeout = ResolvedConfig {
            sub_agent_timeout_secs: 0,
            ..ResolvedConfig::default()
        };
        assert!(
            validate_runtime_config(&zero_timeout)
                .unwrap_err()
                .to_string()
                .contains("sub_agent_timeout_secs must be greater than 0")
        );
    }

    #[test]
    fn llm_recovery_policy_bounds_are_validated() {
        let validate = |policy: LlmRecoveryPolicy| {
            let cfg = ResolvedConfig {
                llm_recovery: policy,
                ..ResolvedConfig::default()
            };
            validate_runtime_config(&cfg)
        };
        assert!(validate(LlmRecoveryPolicy::default()).is_ok());
        assert!(
            validate(LlmRecoveryPolicy {
                format_window_size: 0,
                ..LlmRecoveryPolicy::default()
            })
            .unwrap_err()
            .to_string()
            .contains("format_window_size")
        );
        assert!(
            validate(LlmRecoveryPolicy {
                format_window_size: 1025,
                format_max_errors: 3,
                ..LlmRecoveryPolicy::default()
            })
            .unwrap_err()
            .to_string()
            .contains("format_window_size")
        );
        // K must be strictly less than W; K = 0 is valid (no format budget).
        assert!(
            validate(LlmRecoveryPolicy {
                format_window_size: 4,
                format_max_errors: 4,
                ..LlmRecoveryPolicy::default()
            })
            .is_err()
        );
        assert!(
            validate(LlmRecoveryPolicy {
                format_window_size: 1,
                format_max_errors: 0,
                ..LlmRecoveryPolicy::default()
            })
            .is_ok()
        );
        assert!(
            validate(LlmRecoveryPolicy {
                request_max_retries: 17,
                ..LlmRecoveryPolicy::default()
            })
            .unwrap_err()
            .to_string()
            .contains("request_max_retries")
        );
        assert!(
            validate(LlmRecoveryPolicy {
                request_timeout_secs: Some(0),
                ..LlmRecoveryPolicy::default()
            })
            .is_err()
        );
        assert!(
            validate(LlmRecoveryPolicy {
                request_timeout_secs: Some(30),
                ..LlmRecoveryPolicy::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn zero_max_context_disables_window_checks() {
        let cfg = ResolvedConfig {
            max_context_tokens: 0,
            context_reserve_tokens: usize::MAX,
            ..ResolvedConfig::default()
        };
        assert!(validate_runtime_config(&cfg).is_ok());
    }

    #[test]
    fn reject_unrepresentable_ptc_limits() {
        let mut cfg = ResolvedConfig::default();
        cfg.ptc.max_timeout_secs = u64::MAX;
        assert!(validate_runtime_config(&cfg).is_err());
        cfg.ptc.max_timeout_secs = 3600;
        cfg.ptc.max_parallel_sub_calls = usize::MAX;
        assert!(validate_runtime_config(&cfg).is_err());
    }

    #[test]
    fn reject_unrepresentable_provider_deadline() {
        let cfg = ResolvedConfig {
            provider_http_timeout_secs: u64::MAX,
            ..Default::default()
        };
        assert!(
            validate_runtime_config(&cfg)
                .unwrap_err()
                .to_string()
                .contains("http_timeout_secs")
        );
    }

    #[test]
    fn validate_runtime_config_rejects_invalid_tool_and_llm_timeouts() {
        let bad_tool = ResolvedConfig {
            tool_timeout_secs: 0,
            ..ResolvedConfig::default()
        };
        assert!(
            validate_runtime_config(&bad_tool)
                .unwrap_err()
                .to_string()
                .contains("tool_timeout_secs")
        );

        let disabled_stream_timeouts = ResolvedConfig {
            llm_first_event_timeout_secs: 0,
            llm_idle_timeout_secs: 0,
            ..ResolvedConfig::default()
        };
        assert!(validate_runtime_config(&disabled_stream_timeouts).is_ok());

        let bad_first_event = ResolvedConfig {
            llm_first_event_timeout_secs: -1,
            ..ResolvedConfig::default()
        };
        assert!(
            validate_runtime_config(&bad_first_event)
                .unwrap_err()
                .to_string()
                .contains("llm_first_event_timeout_secs")
        );

        let bad_idle = ResolvedConfig {
            llm_idle_timeout_secs: -1,
            ..ResolvedConfig::default()
        };
        assert!(
            validate_runtime_config(&bad_idle)
                .unwrap_err()
                .to_string()
                .contains("llm_idle_timeout_secs")
        );

        let bad_heartbeat = ResolvedConfig {
            llm_wait_heartbeat_secs: -1,
            ..ResolvedConfig::default()
        };
        assert!(
            validate_runtime_config(&bad_heartbeat)
                .unwrap_err()
                .to_string()
                .contains("llm_wait_heartbeat_secs")
        );
    }
}
