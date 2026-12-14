use super::*;
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    task::JoinHandle,
};
/// Per-stream memory cap. A command that writes more is drained (so it cannot
/// block on a full pipe) and then fails the attempt instead of growing the
/// host heap.
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// A cancelled attempt must return inside the runtime's two second cleanup
/// window: process group termination, stdin drain and stdout/stderr drain all
/// share that budget.
const CANCEL_GRACE: Duration = Duration::from_millis(250);
/// Node spec for [`CommandDriver`]. `program` must name an entry of
/// `CommandDriver::programs`; there is no shell and no string command.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandSpec {
    /// Key of the executable registered on the driver.
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// `None` or `isolated` runs in the attempt directory, anything else is a
    /// path relative to the driver root.
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub env: Map<String, String>,
    /// Write the bound inputs to stdin as a JSON object.
    #[serde(default)]
    pub stdin_inputs: bool,
    /// Port -> `stdout_text`, `stdout_json` or `file:<relative_path>`.
    #[serde(default)]
    pub outputs: Map<String, String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Port {
    StdoutText,
    StdoutJson,
    File(String),
}
fn port(name: &str, spec: &str) -> Result<Port> {
    ensure!(valid(name), "invalid output port {name}");
    Ok(match spec {
        "stdout_text" => Port::StdoutText,
        "stdout_json" => Port::StdoutJson,
        _ => match spec.strip_prefix("file:") {
            Some(rel) => {
                relative(rel)?;
                Port::File(rel.to_owned())
            }
            None => bail!("invalid command output {spec}"),
        },
    })
}
/// Relative paths only: no absolute prefix, no `.`/`..` and no separators
/// hiding in a single component. Symlinks are rejected again at read time.
fn relative(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && Path::new(path)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
        "expected relative path {path}"
    );
    Ok(())
}
struct Prepared {
    spec: CommandSpec,
    program: PathBuf,
    ports: Map<String, Port>,
}
/// Run registered executables as workflow tasks.
///
/// Every executable is a host supplied absolute path plus explicit arguments:
/// nothing is passed through a shell, the child environment is cleared before
/// the `inherit_env` whitelist and `spec.env` are applied, and on Unix each
/// attempt runs in its own process group so cancellation reaps grandchildren.
pub struct CommandDriver {
    pub root: PathBuf,
    /// Non-secret revision covering the registered programs.
    pub revision: String,
    pub programs: Map<String, PathBuf>,
    pub inherit_env: Vec<String>,
    /// Per-stream capture limit; `0` selects [`DEFAULT_MAX_OUTPUT_BYTES`].
    pub max_output_bytes: usize,
}
impl CommandDriver {
    pub fn new(root: impl Into<PathBuf>, revision: impl Into<String>) -> Self {
        Self {
            root: root.into(),
            revision: revision.into(),
            programs: Map::new(),
            inherit_env: Vec::new(),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }
    pub fn with_max_output_bytes(mut self, bytes: usize) -> Self {
        self.max_output_bytes = bytes;
        self
    }
    fn limit(&self) -> usize {
        match self.max_output_bytes {
            0 => DEFAULT_MAX_OUTPUT_BYTES,
            limit => limit,
        }
    }
    fn prepare(&self, value: &V) -> Result<Prepared> {
        let spec: CommandSpec = serde_json::from_value(value.clone())?;
        let program = self
            .programs
            .get(&spec.program)
            .with_context(|| format!("unregistered program {}", spec.program))?
            .clone();
        ensure!(program.is_file(), "program is not a file");
        if let Some(cwd) = &spec.cwd
            && cwd != "isolated"
        {
            confined(&self.root, cwd)?;
        }
        for key in spec.env.keys() {
            ensure!(
                !key.is_empty() && !key.contains(['=', '\0']),
                "invalid environment name"
            );
        }
        let ports = spec
            .outputs
            .iter()
            .map(|(name, spec)| Ok((name.clone(), port(name, spec)?)))
            .collect::<Result<Map<_, _>>>()?;
        Ok(Prepared {
            spec,
            program,
            ports,
        })
    }
    /// A shared working directory keeps files across attempts, so a leftover
    /// target must not be published as this attempt's output. An initial
    /// invocation fails closed; a retry archives the stale file first.
    fn archive_stale(&self, attempt: &Attempt, cwd: &Path, rel: &str) -> Result<()> {
        let path = confined(cwd, rel)?;
        if !path.exists() {
            return Ok(());
        }
        ensure!(
            attempt.retry > 0 && cwd != attempt.dir.as_path() && path.is_file(),
            "required output already exists: {rel}"
        );
        let previous = confined(&attempt.dir, &format!("previous/{rel}"))?;
        ensure!(!previous.exists(), "archive collision");
        fs::create_dir_all(previous.parent().unwrap())?;
        fs::rename(&path, previous)?;
        Ok(())
    }
    fn collect_file(&self, cwd: &Path, dir: &Path, name: &str, rel: &str) -> Result<String> {
        let path = confined(cwd, rel)?;
        ensure!(path.is_file(), "output is not a file {rel}");
        let data = fs::read(&path).with_context(|| format!("missing output {rel}"))?;
        ensure!(!data.is_empty(), "empty output {rel}");
        let stored = format!(".outputs/{}", hash(name));
        let dest = confined(dir, &stored)?;
        fs::create_dir_all(dest.parent().unwrap())?;
        fs::write(dest, data)?;
        Ok(stored)
    }
}
#[async_trait]
impl Driver for CommandDriver {
    fn validate(&self, _: &str, s: &V) -> Result<()> {
        self.prepare(s)?;
        Ok(())
    }
    fn fingerprint(&self, _: &str, s: &V) -> Result<String> {
        let p = self.prepare(s)?;
        Ok(hash(serde_json::to_vec(&(s, &self.revision, &p.program))?))
    }
    async fn execute(&self, _: &str, attempt: Attempt) -> Result<ExecuteResult> {
        let Prepared {
            spec,
            program,
            ports,
        } = self.prepare(&attempt.spec)?;
        let cwd = match spec.cwd.as_deref() {
            None | Some("isolated") => attempt.dir.clone(),
            Some(p) => confined(&self.root, p)?,
        };
        fs::create_dir_all(&cwd)?;
        for port in ports.values() {
            if let Port::File(rel) = port {
                self.archive_stale(&attempt, &cwd, rel)?;
            }
        }
        let inputs = serde_json::to_string(&attempt.inputs)?;
        let dir = attempt.dir.to_string_lossy();
        let mut cmd = Command::new(&program);
        cmd.args(spec.args.iter().map(|a| {
            a.replace("{{inputs}}", &inputs)
                .replace("{{attempt_dir}}", &dir)
        }))
        .current_dir(&cwd)
        .env_clear()
        .stdin(if spec.stdin_inputs {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        for key in &self.inherit_env {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        for (key, value) in &spec.env {
            cmd.env(key, value);
        }
        #[cfg(unix)]
        cmd.process_group(0);
        let limit = self.limit();
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn {}", program.display()))?;
        let writer = match child.stdin.take() {
            Some(mut pipe) => {
                let payload = serde_json::to_vec(&attempt.inputs)?;
                Some(tokio::spawn(async move {
                    // The command may exit before consuming stdin.
                    let _ = pipe.write_all(&payload).await;
                    let _ = pipe.shutdown().await;
                }))
            }
            None => None,
        };
        let stdout = tokio::spawn(read_capped(child.stdout.take().context("stdout")?, limit));
        let stderr = tokio::spawn(read_capped(child.stderr.take().context("stderr")?, limit));
        let finished = tokio::select! {
            biased;
            _ = attempt.cancel.cancelled() => None,
            status = child.wait() => Some(status?),
        };
        let status = match finished {
            Some(status) => status,
            None => terminate(&mut child).await?,
        };
        let cancelled = finished.is_none();
        let (out, err, truncated) = if cancelled {
            let (out, err) = drain(writer, stdout, stderr).await;
            (out, err, None)
        } else {
            if let Some(writer) = writer {
                let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
            }
            let (out, out_truncated) = stdout.await?;
            let out = out?;
            let (err, err_truncated) = stderr.await?;
            let err = err?;
            let truncated = out_truncated
                .then_some("stdout")
                .or(err_truncated.then_some("stderr"));
            (out, err, truncated)
        };
        fs::write(attempt.dir.join("stdout.log"), &out)?;
        fs::write(attempt.dir.join("stderr.log"), &err)?;
        if cancelled {
            bail!("cancelled");
        }
        if let Some(stream) = truncated {
            bail!("{stream} exceeds {} bytes", limit);
        }
        if !status.success() {
            let code = status
                .code()
                .map_or_else(|| "signal".into(), |c| c.to_string());
            bail!(
                "command exited with {code}: {}",
                tail(&String::from_utf8_lossy(&err))
            );
        }
        let mut outputs = Values::new();
        for (name, port) in &ports {
            let value = match port {
                Port::StdoutText => {
                    json!(std::str::from_utf8(&out).context("stdout is not UTF-8")?)
                }
                Port::StdoutJson => serde_json::from_slice::<V>(&out)
                    .with_context(|| format!("invalid JSON on stdout for {name}"))?,
                Port::File(rel) => json!(self.collect_file(&cwd, &attempt.dir, name, rel)?),
            };
            outputs.insert(name.clone(), value);
        }
        Ok(ExecuteResult::outputs(outputs))
    }
}
/// Read at most `limit` bytes, then keep draining the pipe so the child never
/// blocks, and report the truncation to the caller.
async fn read_capped(
    mut pipe: impl AsyncRead + Unpin + Send + 'static,
    limit: usize,
) -> (std::io::Result<Vec<u8>>, bool) {
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 8192];
    let mut truncated = false;
    loop {
        match pipe.read(&mut chunk).await {
            Ok(0) => return (Ok(buf), truncated),
            Ok(n) => {
                if !truncated {
                    let room = limit.saturating_sub(buf.len());
                    if n > room {
                        buf.extend_from_slice(&chunk[..room]);
                        truncated = true;
                    } else {
                        buf.extend_from_slice(&chunk[..n]);
                    }
                }
            }
            Err(e) => return (Err(e), truncated),
        }
    }
}
fn tail(text: &str) -> String {
    let mut chars: Vec<_> = text.chars().rev().take(512).collect();
    chars.reverse();
    chars.into_iter().collect()
}
/// Cancel an attempt: ask the whole process group to stop, then reap it.
async fn terminate(child: &mut Child) -> Result<std::process::ExitStatus> {
    #[cfg(unix)]
    {
        signal_group(child, libc::SIGTERM);
        if tokio::time::timeout(Duration::from_secs(1), child.wait())
            .await
            .is_err()
        {
            signal_group(child, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill().await;
    }
    Ok(child.wait().await?)
}
#[cfg(unix)]
fn signal_group(child: &Child, signal: i32) {
    // A zero or negative pid would address the host's own process group.
    if let Some(Ok(pid)) = child.id().map(i32::try_from)
        && pid > 0
    {
        // The attempt runs in its own group, so the negated pid also reaches
        // grandchildren that ignore the direct child.
        unsafe { libc::kill(-pid, signal) };
    }
}
type Captured = JoinHandle<(std::io::Result<Vec<u8>>, bool)>;
/// Collect whatever a cancelled attempt already produced, inside the runtime's
/// remaining cleanup budget.
async fn drain(
    writer: Option<JoinHandle<()>>,
    stdout: Captured,
    stderr: Captured,
) -> (Vec<u8>, Vec<u8>) {
    let (_, out, err) = tokio::join!(
        async {
            if let Some(writer) = writer {
                let _ = tokio::time::timeout(CANCEL_GRACE, writer).await;
            }
        },
        partial(stdout),
        partial(stderr),
    );
    (out, err)
}
async fn partial(task: Captured) -> Vec<u8> {
    tokio::time::timeout(CANCEL_GRACE, task)
        .await
        .ok()
        .and_then(|r| r.ok())
        .map(|(result, _)| result.unwrap_or_default())
        .unwrap_or_default()
}
