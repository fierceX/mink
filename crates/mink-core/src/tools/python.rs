use anyhow::{Result, bail};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;

/// Execute a Python script and return (stdout, stderr, exit_code).
/// Test-only convenience wrapper; the tool executes through
/// [`execute_script_with_interrupt_in_dir`].
#[cfg(test)]
pub fn execute_script(
    script: &str,
    timeout_secs: Option<u64>,
) -> Result<(String, String, Option<i32>)> {
    execute_script_with_interrupt(script, timeout_secs, None)
}

#[cfg(test)]
pub fn execute_script_with_interrupt(
    script: &str,
    timeout_secs: Option<u64>,
    interrupt: Option<&AtomicBool>,
) -> Result<(String, String, Option<i32>)> {
    execute_script_with_interrupt_in_dir(
        &DEFAULT_PYTHON_BACKEND,
        script,
        timeout_secs,
        interrupt,
        None,
        30,
        600,
    )
    .map(|(stdout, stderr, code, _)| (stdout, stderr, code))
}

fn execute_script_with_interrupt_in_dir(
    backend: &dyn PythonBackend,
    script: &str,
    timeout_secs: Option<u64>,
    interrupt: Option<&AtomicBool>,
    cwd: Option<&Path>,
    default_timeout: i32,
    max_timeout: i32,
) -> Result<(
    String,
    String,
    Option<i32>,
    crate::tools::process::ProcessTermination,
)> {
    if script.trim().is_empty() {
        bail!("Error: no Python script provided");
    }

    // 安全策略已交给 OS 进程沙箱处理

    let timeout =
        crate::tools::process::resolve_tool_timeout(timeout_secs, default_timeout, max_timeout)?;

    let outcome = backend.run(PythonRequest {
        script,
        timeout,
        interrupt,
        cwd,
    })?;
    Ok((
        outcome.stdout,
        outcome.stderr,
        outcome.exit_code,
        outcome.termination,
    ))
}

/// Python 脚本的执行后端。
///
/// 默认实现启动本机 `python3`；受限平台（无系统 Python、不允许 `execve`）
/// 由宿主注入自己的实现（例如进程内嵌 CPython）。`Python` 工具的名字、
/// 超时与输出整形都不变。
pub trait PythonBackend: Send + Sync {
    fn run(&self, request: PythonRequest<'_>) -> Result<PythonOutcome>;
}

/// 一次 Python 调用的输入。
pub struct PythonRequest<'a> {
    pub script: &'a str,
    pub timeout: std::time::Duration,
    pub interrupt: Option<&'a AtomicBool>,
    pub cwd: Option<&'a Path>,
}

/// 一次 Python 调用的结果。
pub struct PythonOutcome {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
    pub termination: crate::tools::process::ProcessTermination,
}

/// 默认后端：本机 `python3 -B -W ignore -c`。
pub struct ProcessPythonBackend;

impl PythonBackend for ProcessPythonBackend {
    fn run(&self, request: PythonRequest<'_>) -> Result<PythonOutcome> {
        let PythonRequest {
            script,
            timeout,
            interrupt,
            cwd,
        } = request;
        let mut cmd = Command::new("python3");
        cmd.arg("-B") // don't write .pyc
            .arg("-W") // warning control
            .arg("ignore") // suppress warnings
            .arg("-c")
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        crate::tools::process::strip_secret_env_vars(&mut cmd);
        crate::tools::process::configure_child_process_group(&mut cmd);
        let mut child = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("Failed to start python3: {e}"))?;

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

        // Read output with timeout
        let completion = crate::tools::process::wait_child_with_output(
            &mut child,
            readers,
            timeout,
            interrupt,
            "failed to wait for python3",
        )?;
        let mut stdout = stdout_buf.to_string_lossy("stdout");
        let stderr = stderr_buf.to_string_lossy("stderr");

        if completion.timed_out {
            if !stdout.is_empty() {
                stdout.push('\n');
            }
            stdout.push_str(&format!(
                "[... truncated, Python script timed out after {} seconds ...]",
                timeout.as_secs()
            ));
        }
        if completion.interrupted {
            if !stdout.is_empty() {
                stdout.push('\n');
            }
            stdout.push_str("[... Python script interrupted ...]");
        }
        if completion.tree_cleanup == crate::tools::process::ProcessTreeCleanup::Unconfirmed {
            if !stdout.is_empty() {
                stdout.push('\n');
            }
            stdout.push_str(
                "[... process group cleanup unconfirmed; descendants may still be running ...]",
            );
        }

        Ok(PythonOutcome {
            stdout,
            stderr,
            exit_code: completion.exit_code,
            termination: completion.termination(),
        })
    }
}

/// 默认后端的共享实例：`PythonTool` 在宿主未注入时用它。
static DEFAULT_PYTHON_BACKEND: ProcessPythonBackend = ProcessPythonBackend;

pub struct PythonTool;

impl super::runner::ToolExec for PythonTool {
    fn metadata(&self) -> super::metadata::ToolMetadata {
        super::metadata::ToolMetadata::new(
            "Python",
            super::metadata::ApprovalTier::Exec,
            super::metadata::ToolResultKind::Command,
        )
        .storm_exempt()
        // host Python 可执行任意文件写代码：成功后必须 bump mutation
        // epoch，使 read memo 失效（与 Bash/PythonSandbox 一致）。
        .mutating()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &crate::context::ToolContext,
    ) -> anyhow::Result<super::runner::ToolOutcome> {
        let args = super::process::PythonScriptArgs::parse(input)?;
        let script = args.resolve_script(&ctx.cwd)?;

        let stop_flag = super::process::ScopedStopFlag::from_ctx(ctx);
        let (stdout, stderr, exit_code, termination) = execute_script_with_interrupt_in_dir(
            ctx.python_backend
                .as_deref()
                .unwrap_or(&DEFAULT_PYTHON_BACKEND),
            &script,
            args.timeout,
            Some(stop_flag.as_atomic()),
            Some(&ctx.cwd),
            ctx.tool_config.tool_timeout_secs,
            ctx.tool_config.tool_timeout_max_secs,
        )?;

        let mut content = stdout;
        if !stderr.is_empty() {
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&stderr);
        }
        if let Some(code) = exit_code
            && code != 0
        {
            content.push_str(&format!("\n\nPython script exited with code {code}."));
        }

        Ok(super::runner::ToolOutcome {
            content,
            conversation_content: String::new(),
            is_bash: false,
            exit_code,
            success: exit_code == Some(0),
            no_mutation: false,
            memo_candidate: None,
            diagnostics: Vec::new(),
            plan_command: None,
            context_view_command: None,
            state_metadata: None,
            presentation: None,
            structured_value: None,
            termination: Some(termination),
            file_summary_metrics: None,
        })
    }
}

#[cfg(test)]
#[path = "python_tests.rs"]
mod tests;
