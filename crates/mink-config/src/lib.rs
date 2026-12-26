//! Shared vocabulary without an executor or networking dependency.
#[cfg(feature = "config-file")]
mod file;
use anyhow::{Result, bail};
#[cfg(feature = "config-file")]
pub use file::*;

/// Whether an `open(2)` error means `O_NOFOLLOW` rejected a symlink.
///
/// Linux and macOS report `ELOOP`; FreeBSD reports `EMLINK` for the same
/// condition, so callers must accept both to classify the refusal identically.
pub fn is_symlink_open_error(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        matches!(error.raw_os_error(), Some(libc::ELOOP) | Some(libc::EMLINK))
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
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

/// Independent opt-ins for client retrieval and DeepSeek conversation tools.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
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

// ── Sandbox configuration ──────────────────────────────────────────

/// 沙箱限制配置 — 从 `.minkrc` 的 `[sandbox]` 段或环境变量 `MINK_LIMITS` 加载。
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    /// 是否启用沙箱（自举重新执行）
    pub enabled: bool,
    /// 沙箱后端: "auto" | "nsjail" | "bwrap" | "sandbox-exec" | "jail" | "off"
    pub backend: String,
    /// 允许读取的目录白名单（相对于 cwd 或绝对路径）
    pub read_dirs: Vec<String>,
    /// 允许写入的目录白名单
    pub write_dirs: Vec<String>,
    /// 允许沙箱内工具访问网络（为 false 时，Agent 自身 LLM 请求经外层 Host LLM Bridge 转发）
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

use serde::{Deserialize, Serialize};
/// Activation mode for Programmatic Tool Calling (`RunCode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtcMode {
    /// Disabled: byte-for-byte native tool surface, prompts, and schemas.
    #[default]
    Off,
    /// Recommended Hybrid mode: native tools remain directly callable alongside `RunCode`
    /// and a deduplicated `<ptc-sdk>` for loops, filtering, and multi-step orchestration.
    #[serde(alias = "hybrid")]
    Tool,
    /// Strict/embedded domain mode: wire tools expose `RunCode` + planning/control tools
    /// (`Plan*`, `Todo*`, `SubAgent`, and registered control extensions) while workspace/exec tools live inside `RunCode`.
    Exclusive,
}

impl PtcMode {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "false" | "0" => Ok(Self::Off),
            "tool" | "additive" | "hybrid" => Ok(Self::Tool),
            "exclusive" | "on" | "true" | "1" => Ok(Self::Exclusive),
            other => {
                bail!("invalid ptc mode {other:?}; expected 'off', 'tool'/'hybrid', or 'exclusive'")
            }
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Tool => "tool",
            Self::Exclusive => "exclusive",
        }
    }
}

/// Built-in PTC execution backend selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtcBackendKind {
    /// Managed `python3` child process with inherited FD control channel and optional OS sandbox.
    #[default]
    SubprocessPython,
    /// In-process Wasmtime CPython WASI sandbox (`python-sandbox` feature).
    WasiPython,
}

impl PtcBackendKind {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "subprocess_python" | "subprocess-python" | "subprocess" | "python" => {
                Ok(Self::SubprocessPython)
            }
            "wasi_python" | "wasi-python" | "wasi" => Ok(Self::WasiPython),
            other => bail!(
                "invalid ptc backend {other:?}; expected 'subprocess_python' or 'wasi_python'"
            ),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubprocessPython => "subprocess_python",
            Self::WasiPython => "wasi_python",
        }
    }
}

#[cfg(feature = "config-file")]
pub mod env;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderId(String);
impl ProviderId {
    pub fn new(id: &str) -> Result<Self> {
        if id.is_empty()
            || id.len() > 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
            || matches!(id, "list" | "reload")
        {
            bail!("invalid provider name")
        }
        Ok(Self(id.into()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub fn validate_endpoint(raw: &str) -> Result<String> {
    let url = url::Url::parse(raw).map_err(|_| anyhow::anyhow!("invalid provider URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || raw.contains(['\\', '\r', '\n'])
    {
        bail!("provider URL must be HTTP(S) without credentials, query or fragment")
    }
    Ok(url.origin().ascii_serialization())
}

/// Trusted, immutable credentials for the independent DeepSeek tools protocol.
#[derive(Clone)]
pub struct ResolvedRetrieval {
    base_url: String,
    key: String,
}
impl std::fmt::Debug for ResolvedRetrieval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ResolvedRetrieval { .. }")
    }
}
impl ResolvedRetrieval {
    pub fn new(url: &str, key: impl Into<String>) -> Result<Self> {
        validate_endpoint(url)?;
        let key = key.into();
        anyhow::ensure!(
            !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()),
            "invalid retrieval credential"
        );
        Ok(Self {
            base_url: url.trim_end_matches('/').to_owned(),
            key,
        })
    }
    pub fn base_url(&self) -> &str {
        &self.base_url
    }
    pub fn credential(&self) -> &str {
        &self.key
    }
}
impl WebOptionOverrides {
    pub fn restrict(&self, web: &mut WebOptions) {
        web.client &= self.client.unwrap_or(true);
        web.native_search &= self.native_search.unwrap_or(true);
        web.native_read_url &= self.native_read_url.unwrap_or(true);
    }
}

#[cfg(all(test, unix))]
mod symlink_open_error_tests {
    use super::is_symlink_open_error;

    #[test]
    fn recognizes_loop_and_mlink_only() {
        for code in [libc::ELOOP, libc::EMLINK] {
            assert!(is_symlink_open_error(&std::io::Error::from_raw_os_error(
                code
            )));
        }
        assert!(!is_symlink_open_error(&std::io::Error::from_raw_os_error(
            libc::EACCES
        )));
        assert!(!is_symlink_open_error(&std::io::Error::other("other")));
    }
}
