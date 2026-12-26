use crate::safety;
use anyhow::{Result, bail};
use regex::Regex;
use std::path::Path;
use std::process::Stdio;
use std::sync::LazyLock;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

static RE_BASH_READ_MISUSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(cat|head|tail|less|more)\b").expect("regex"));
static RE_BASH_SEARCH_MISUSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(rg|grep|ag|ack)\b").expect("regex"));
static RE_BASH_FIND_MISUSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(find|fd|ls|tree)\b").expect("regex"));
static RE_BASH_RG_FILES_MISUSE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*rg\s+--files\b").expect("regex"));

#[cfg(test)]
pub fn execute(
    command: &str,
    timeout_secs: Option<u64>,
    default_timeout: i32,
) -> Result<(String, Option<i32>)> {
    execute_with_interrupt(command, timeout_secs, default_timeout, None)
}

#[cfg(test)]
pub fn execute_with_interrupt(
    command: &str,
    timeout_secs: Option<u64>,
    default_timeout: i32,
    interrupt: Option<&AtomicBool>,
) -> Result<(String, Option<i32>)> {
    execute_with_termination(command, timeout_secs, default_timeout, interrupt)
        .map(|(out, code, _)| (out, code))
}

/// Test helper exposing the structured termination reason.
#[cfg(test)]
pub fn execute_with_termination(
    command: &str,
    timeout_secs: Option<u64>,
    default_timeout: i32,
    interrupt: Option<&AtomicBool>,
) -> Result<(String, Option<i32>, super::process::ProcessTermination)> {
    execute_with_interrupt_in_dir(
        &DEFAULT_SHELL_BACKEND,
        command,
        timeout_secs,
        default_timeout,
        600,
        interrupt,
        None,
    )
}

fn execute_with_interrupt_in_dir(
    backend: &dyn ShellBackend,
    command: &str,
    timeout_secs: Option<u64>,
    default_timeout: i32,
    max_timeout: i32,
    interrupt: Option<&AtomicBool>,
    cwd: Option<&Path>,
) -> Result<(String, Option<i32>, super::process::ProcessTermination)> {
    if command.trim().is_empty() {
        bail!("Error: no command provided");
    }
    if let Some(reason) = safety::deny_bash_command_reason(command) {
        bail!("Error: command blocked by bash safety policy ({reason})");
    }

    // Explicit model-provided timeouts must honor the configured ceiling;
    // oversized values fail closed instead of running unbounded. The ceiling
    // defaults to the configured `tool_timeout_max` (7200s unless overridden).
    let timeout =
        crate::tools::process::resolve_tool_timeout(timeout_secs, default_timeout, max_timeout)?;

    let outcome = backend.run(ShellRequest {
        command,
        timeout,
        interrupt,
        cwd,
    })?;
    // `run` 已把 stderr 合入 output。退出码由 runner 层统一加
    // "Exit code: N" header（tools.json 契约），此处不再重复追加。
    Ok((outcome.output, outcome.exit_code, outcome.termination))
}

/// Bash 命令的执行后端。
///
/// 默认实现走本机 `bash -lc`；受限平台（例如不允许 `execve` 的鸿蒙）由宿主
/// 注入自己的实现（IEC 执行核），`Bash` 工具的语义与上层逻辑完全不变。
pub trait ShellBackend: Send + Sync {
    fn run(&self, request: ShellRequest<'_>) -> Result<ShellOutcome>;
}

/// 一次 shell 调用的输入。
pub struct ShellRequest<'a> {
    pub command: &'a str,
    pub timeout: Duration,
    pub interrupt: Option<&'a AtomicBool>,
    pub cwd: Option<&'a Path>,
}

/// 一次 shell 调用的结果（输出已合并 stderr，并带超时/中断标注）。
pub struct ShellOutcome {
    pub output: String,
    pub exit_code: Option<i32>,
    pub termination: crate::tools::process::ProcessTermination,
}

/// 默认后端：本机 `bash -lc`；FreeBSD 上 PATH 找不到 bash 时回退 `/usr/local/bin/bash`。
pub struct ProcessShellBackend;

#[cfg(target_os = "freebsd")]
const BASH_PROGRAMS: &[&str] = &["bash", "/usr/local/bin/bash"];
#[cfg(not(target_os = "freebsd"))]
const BASH_PROGRAMS: &[&str] = &["bash"];

fn build_bash_command(
    program: &std::ffi::OsStr,
    command: &str,
    cwd: Option<&Path>,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.arg("-lc")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    crate::tools::process::strip_secret_env_vars(&mut cmd);
    crate::tools::process::configure_child_process_group(&mut cmd);
    cmd
}

fn spawn_bash_with(
    programs: &[&str],
    command: &str,
    cwd: Option<&Path>,
) -> Result<std::process::Child> {
    let mut last_not_found = None;
    for program in programs {
        match build_bash_command(std::ffi::OsStr::new(program), command, cwd).spawn() {
            Ok(child) => return Ok(child),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                last_not_found = Some(error);
            }
            Err(error) => return Err(error.into()),
        }
    }
    #[cfg(target_os = "freebsd")]
    {
        bail!(
            "Error: bash not found in PATH or /usr/local/bin/bash; install it with `pkg install bash` (last error: {})",
            last_not_found.expect("at least one bash candidate")
        );
    }
    #[cfg(not(target_os = "freebsd"))]
    {
        Err(last_not_found.expect("at least one bash candidate").into())
    }
}

fn spawn_bash(command: &str, cwd: Option<&Path>) -> Result<std::process::Child> {
    spawn_bash_with(BASH_PROGRAMS, command, cwd)
}

impl ShellBackend for ProcessShellBackend {
    fn run(&self, request: ShellRequest<'_>) -> Result<ShellOutcome> {
        let ShellRequest {
            command,
            timeout,
            interrupt,
            cwd,
        } = request;
        let mut child = spawn_bash(command, cwd)?;

        let stdout_buf = crate::tools::process::ProcessOutputBuffer::default();
        let stderr_buf = crate::tools::process::ProcessOutputBuffer::default();
        let mut readers = Vec::new();

        if let Some(stdout) = child.stdout.take() {
            readers.push(crate::tools::process::spawn_output_reader(
                stdout,
                stdout_buf.clone(),
            ));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(crate::tools::process::spawn_output_reader(
                stderr,
                stderr_buf.clone(),
            ));
        }

        let completion = crate::tools::process::wait_child_with_output(
            &mut child,
            readers,
            timeout,
            interrupt,
            "failed to wait on child process",
        )?;

        let mut out = stdout_buf.to_string_lossy("stdout");
        let stderr_out = stderr_buf.to_string_lossy("stderr");
        if !stderr_out.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&stderr_out);
        }

        if completion.timed_out {
            out.push_str(&format!(
                "\n[... truncated, command timed out after {} seconds ...]",
                timeout.as_secs()
            ));
        } else if completion.interrupted {
            // Only the runtime interrupt path adds this label: a program that
            // exits with 130 itself is an ordinary non-zero exit, not an
            // interruption of the command by mink.
            out.push_str("\n[... command interrupted ...]");
        }
        if completion.tree_cleanup == crate::tools::process::ProcessTreeCleanup::Unconfirmed {
            out.push_str(
                "\n[... process group cleanup unconfirmed; descendants may still be running ...]",
            );
        }

        Ok(ShellOutcome {
            output: out,
            exit_code: completion.exit_code,
            termination: completion.termination(),
        })
    }
}

/// 默认后端的共享实例：`BashTool` 在宿主未注入时用它。
static DEFAULT_SHELL_BACKEND: ProcessShellBackend = ProcessShellBackend;

pub struct BashTool;

impl super::runner::ToolExec for BashTool {
    fn metadata(&self) -> super::metadata::ToolMetadata {
        super::metadata::ToolMetadata::new(
            "Bash",
            super::metadata::ApprovalTier::Exec,
            super::metadata::ToolResultKind::Command,
        )
        .mutating()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &crate::context::ToolContext,
    ) -> anyhow::Result<super::runner::ToolOutcome> {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Args {
            command: String,
            #[serde(default)]
            timeout: Option<u64>,
        }
        let args: Args = crate::tools::args::decode_args(input)?;
        // misuse 检测是引导而非门禁：命令照常执行，提示附在结果尾部，
        // 模型可在后续调用改用专用 provider，而不丢失当前这一轮。
        let hint = bash_misuse_guidance(&args.command, &ctx.tool_surface, &ctx.tool_capabilities)
            .map(|guidance| guidance.content);
        Self::execute_with_context(&args.command, args.timeout, ctx, hint)
    }
}

fn bash_misuse_guidance(
    command: &str,
    surface: &crate::tools::surface::ModelToolSurface,
    capabilities: &crate::tools::semantic_capabilities::ResolvedToolCapabilities,
) -> Option<crate::tools::runtime_guidance::RenderedRuntimeGuidance> {
    use crate::tools::semantic_capabilities::ToolSemanticCapability;
    let capability = bash_misuse_capability(command)?;
    let binding = capabilities.binding(capability)?;
    if binding.primary.tool == "Bash"
        || !binding
            .alternatives
            .iter()
            .any(|provider| provider.tool == "Bash")
    {
        return None;
    }
    let primary = &binding.primary.tool;
    let purpose = match capability {
        ToolSemanticCapability::PathRead => "file reading",
        ToolSemanticCapability::ContentSearch => "content search",
        ToolSemanticCapability::PathDiscovery => "file discovery",
        _ => return None,
    };
    let guidance = crate::tools::runtime_guidance::RenderedRuntimeGuidance {
        content: format!("Hint: prefer {primary} for {purpose}."),
        referenced_tools: [primary.clone()].into_iter().collect(),
    };
    guidance.validate(surface).ok()?;
    Some(guidance)
}

fn bash_misuse_capability(
    command: &str,
) -> Option<crate::tools::semantic_capabilities::ToolSemanticCapability> {
    use crate::tools::semantic_capabilities::ToolSemanticCapability;
    let trimmed = command.trim();
    if RE_BASH_READ_MISUSE.is_match(trimmed) {
        return Some(ToolSemanticCapability::PathRead);
    }
    if RE_BASH_RG_FILES_MISUSE.is_match(trimmed) || RE_BASH_FIND_MISUSE.is_match(trimmed) {
        return Some(ToolSemanticCapability::PathDiscovery);
    }
    if RE_BASH_SEARCH_MISUSE.is_match(trimmed) {
        return Some(ToolSemanticCapability::ContentSearch);
    }
    None
}

pub(crate) fn is_focused_verification_command(command: &str) -> bool {
    let trimmed = command.trim();
    if crate::safety::deny_bash_command_reason(trimmed).is_some()
        || [";", "&&", "||", "\n", ">", "<", "`", "$(", "&"]
            .iter()
            .any(|operator| trimmed.contains(operator))
    {
        return false;
    }
    let words: Vec<&str> = trimmed.split_ascii_whitespace().collect();
    match words.as_slice() {
        ["cargo", action, ..] => matches!(*action, "build" | "check" | "test" | "clippy" | "fmt"),
        ["git", action, ..] => matches!(*action, "status" | "diff" | "show" | "log"),
        ["make", action, ..] => {
            let action = action.to_ascii_lowercase();
            action.contains("test")
                || action.contains("check")
                || action.contains("build")
                || action.contains("lint")
        }
        ["npm" | "pnpm" | "yarn", "test", ..] => true,
        ["npm" | "pnpm" | "yarn", "run", action, ..] => {
            matches!(*action, "test" | "check" | "build" | "lint")
        }
        ["go", "test", ..] => true,
        ["pytest" | "ruff", ..] => true,
        _ => false,
    }
}

impl BashTool {
    fn execute_with_context(
        command: &str,
        timeout: Option<u64>,
        ctx: &crate::context::ToolContext,
        hint: Option<String>,
    ) -> anyhow::Result<super::runner::ToolOutcome> {
        let stop_flag = super::process::ScopedStopFlag::from_ctx(ctx);
        execute_with_interrupt_in_dir(
            ctx.shell_backend
                .as_deref()
                .unwrap_or(&DEFAULT_SHELL_BACKEND),
            command,
            timeout,
            ctx.tool_config.tool_timeout_secs,
            ctx.tool_config.tool_timeout_max_secs,
            Some(stop_flag.as_atomic()),
            Some(&ctx.cwd),
        )
        .map(|(s, code, termination)| {
            // 提示走结果尾部：统一截断保护保留尾部预算，不改变状态与退出码。
            let stdout_text = s.clone();
            let content = match hint {
                Some(hint) if !hint.is_empty() => format!("{s}\n{hint}"),
                _ => s,
            };
            let success = code == Some(0);
            let timed_out = matches!(
                termination,
                crate::tools::process::ProcessTermination::TimedOut
            );
            super::runner::ToolOutcome {
                content,
                conversation_content: String::new(),
                is_bash: true,
                exit_code: code,
                success,
                no_mutation: false,
                memo_candidate: None,
                diagnostics: Vec::new(),
                plan_command: None,
                context_view_command: None,
                state_metadata: None,
                presentation: None,
                structured_value: Some(serde_json::json!({
                    "exit_code": code,
                    "stdout": stdout_text,
                    "stderr": "",
                    "timed_out": timed_out,
                })),
                termination: Some(termination),
                file_summary_metrics: None,
            }
        })
    }
}

#[cfg(test)]
#[path = "bash_tests.rs"]
mod tests;
