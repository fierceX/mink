//! Sandboxing via OS-native tools.
//!
//! On Linux, tries nsjail first, then bubblewrap.
//! On macOS, uses the built-in sandbox-exec.
//!
//! The core function is [`reexec_in_sandbox`] which replaces the current
//! process image with the same binary running inside a sandbox.
//! It sets `MINK_SANDBOXED=1` to prevent infinite re-exec loops.

use crate::config::SandboxConfig;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
#[cfg(unix)]
use std::process::Command;

pub(crate) mod llm_bridge;
#[cfg(target_os = "freebsd")]
mod platform_freebsd;
#[cfg(target_os = "linux")]
mod platform_linux;
#[cfg(target_os = "macos")]
mod platform_macos;

/// Try to re-execute the current process inside a sandbox.
///
/// On success, this function does NOT return — the process is replaced.
/// On failure (sandbox tool not found, unsupported backend, etc.) the
/// process **exits with code 1**: 沙箱不可用时绝不静默降级运行。
///
/// `exe` is the path to the current binary.
/// `args` are the original command-line arguments (including argv[0]).
pub fn reexec_in_sandbox(config: &SandboxConfig, exe: &Path, args: &[String]) {
    reexec_in_sandbox_with_bridge(config, None, exe, args);
}

/// Re-execute (or supervise when `allow_network = false` and `bridge` is `Some`)
/// the current process inside the configured OS sandbox.
pub fn reexec_in_sandbox_with_bridge(
    config: &SandboxConfig,
    bridge: Option<llm_bridge::LlmBridgeSpec>,
    exe: &Path,
    args: &[String],
) {
    // Prevent infinite re-exec loop
    if std::env::var("MINK_SANDBOXED").is_ok() {
        return;
    }

    if !config.is_active() {
        return;
    }

    register_parent_death_signal();

    let result = if !config.allow_network {
        if let Some(spec) = bridge.filter(|s| !s.upstreams.is_empty()) {
            run_supervised_with_bridge(config, spec, exe, args)
        } else {
            try_reexec(config, exe, args)
        }
    } else {
        try_reexec(config, exe, args)
    };

    // If we get here, sandbox exec failed — hard fail instead of silent fallback
    match result {
        Ok(()) => {
            // exec succeeded and replaced us, so this is unreachable.
            // But if it didn't replace us, it means exec failed silently.
            eprintln!("[mink] Fatal: sandbox exec returned unexpectedly");
        }
        Err(e) => {
            eprintln!("[mink] Fatal: sandbox unavailable ({}), exiting", e);
        }
    }
    std::process::exit(1);
}

fn register_parent_death_signal() {
    // Linux：父进程（宿主 / agent）死亡时让本进程立即收到 SIGKILL，避免沙箱监工
    // （bwrap / nsjail）成为孤儿；与 bwrap 的 `--die-with-parent` 配合可整棵树回收
    // （父死 → 监工死 → 命名空间 PID1 死 → 命名空间内全部进程死）。
    #[cfg(target_os = "linux")]
    unsafe {
        let expected_parent = libc::getppid();
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
            eprintln!(
                "[mink] Fatal: PR_SET_PDEATHSIG failed ({}); refusing to run with unknown parent-death behavior",
                std::io::Error::last_os_error()
            );
            std::process::exit(1);
        }
        let current_parent = libc::getppid();
        if current_parent != expected_parent {
            eprintln!(
                "[mink] Fatal: parent changed while PR_SET_PDEATHSIG was being registered; refusing to continue"
            );
            std::process::exit(1);
        }
    }

    // FreeBSD：与 Linux 语义一致，宿主死亡时立即向本进程投递 SIGKILL，配合
    // mink-jail-exec 的 PROC_PDEATHSIG_CTL(SIGTERM) + kqueue 回收整棵 Jail 进程树。
    #[cfg(target_os = "freebsd")]
    unsafe {
        const PROC_PDEATHSIG_CTL: libc::c_int = 11;
        let expected_parent = libc::getppid();
        let sig = libc::SIGKILL;
        if libc::procctl(
            libc::P_PID,
            0,
            PROC_PDEATHSIG_CTL,
            (&sig as *const libc::c_int).cast_mut().cast(),
        ) != 0
        {
            eprintln!(
                "[mink] Fatal: PROC_PDEATHSIG_CTL failed ({}); refusing to run with unknown parent-death behavior",
                std::io::Error::last_os_error()
            );
            std::process::exit(1);
        }
        let current_parent = libc::getppid();
        if current_parent != expected_parent {
            eprintln!(
                "[mink] Fatal: parent changed while PROC_PDEATHSIG_CTL was being registered; refusing to continue"
            );
            std::process::exit(1);
        }
    }
}

#[cfg(unix)]
fn run_supervised_with_bridge(
    config: &SandboxConfig,
    spec: llm_bridge::LlmBridgeSpec,
    exe: &Path,
    args: &[String],
) -> Result<(), String> {
    use std::os::unix::process::ExitStatusExt;
    use std::sync::atomic::{AtomicI32, Ordering};

    // Start the Host LLM Bridge on a dedicated background thread so the
    // sandbox child is spawned directly from the main thread (preserving
    // Linux `PR_SET_PDEATHSIG` ownership semantics).
    let strip_env_vars = spec.strip_env_vars.clone();
    let managed_provider_env_vars = spec.managed_provider_env_vars.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let bridge_thread = std::thread::Builder::new()
        .name("mink-llm-bridge".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    let _ = ready_tx.send(Err(format!("failed to start bridge runtime: {err}")));
                    return;
                }
            };
            rt.block_on(async move {
                let server = match llm_bridge::LlmBridgeServer::start(&spec) {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("failed to start LLM bridge: {err}")));
                        return;
                    }
                };
                let info = (
                    server.bridge_dir.clone(),
                    server.sock_path.clone(),
                    server.token_file.clone(),
                );
                if ready_tx.send(Ok(info)).is_err() {
                    server.shutdown().await;
                    return;
                }
                let _ = shutdown_rx.await;
                server.shutdown().await;
            });
        })
        .map_err(|err| format!("failed to spawn bridge thread: {err}"))?;

    let (bridge_dir, sock_path, token_file) = match ready_rx.recv() {
        Ok(Ok(info)) => info,
        Ok(Err(err)) => {
            let _ = bridge_thread.join();
            return Err(err);
        }
        Err(_) => {
            let _ = bridge_thread.join();
            return Err("LLM bridge thread exited before becoming ready".into());
        }
    };

    // Strip all secret credential env vars from the child environment.
    // Record names (never values) of stripped provider env vars that were set
    // on the outer host so the inner process's ProviderCatalog knows the outer
    // bridge manages them. Build the sanitized env vector BEFORE constructing
    // sandbox argv so FreeBSD can pass it through a `0600` `--env-file`
    // (because `doas` clears custom env vars).
    let explicit_strip: std::collections::BTreeSet<&str> =
        strip_env_vars.iter().map(String::as_str).collect();
    let explicit_managed: std::collections::BTreeSet<&str> = managed_provider_env_vars
        .iter()
        .map(String::as_str)
        .collect();
    let mut managed_present: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut child_env: Vec<(std::ffi::OsString, std::ffi::OsString)> = Vec::new();
    for (key, val) in std::env::vars_os() {
        let key_str = key.to_str();
        if let Some(ks) = key_str {
            if ks == "MINK_SANDBOXED"
                || ks == llm_bridge::ENV_BRIDGE_SOCK
                || ks == llm_bridge::ENV_BRIDGE_TOKEN_FILE
                || ks == llm_bridge::ENV_BRIDGE_TOKEN
                || ks == llm_bridge::ENV_BRIDGE_MANAGED_ENVS
            {
                continue;
            }
            let is_explicit_strip = explicit_strip.contains(ks);
            let is_explicit_managed = explicit_managed.contains(ks);
            let is_std_cred = llm_bridge::is_standard_credential_env(ks);
            if is_explicit_strip || is_explicit_managed || is_std_cred {
                let non_empty = !val.is_empty();
                // Never mark a retrieval-only variable (explicitly stripped but not
                // listed in managed_provider_env_vars) as bridge-managed.
                let is_retrieval_only = is_explicit_strip && !is_explicit_managed;
                if non_empty && !is_retrieval_only && (is_explicit_managed || is_std_cred) {
                    managed_present.insert(ks.to_owned());
                }
                continue;
            }
        }
        child_env.push((key, val));
    }
    child_env.push(("MINK_SANDBOXED".into(), "1".into()));
    child_env.push((
        llm_bridge::ENV_BRIDGE_SOCK.into(),
        sock_path.clone().into_os_string(),
    ));
    child_env.push((
        llm_bridge::ENV_BRIDGE_TOKEN_FILE.into(),
        token_file.clone().into_os_string(),
    ));
    if !managed_present.is_empty() {
        let joined = managed_present.into_iter().collect::<Vec<_>>().join(",");
        child_env.push((llm_bridge::ENV_BRIDGE_MANAGED_ENVS.into(), joined.into()));
    }

    let cmd_argv = match build_reexec_cmd(
        config,
        exe,
        args,
        Some((&bridge_dir, &sock_path)),
        Some(&child_env),
    ) {
        Ok(cmd) => cmd,
        Err(err) => {
            let _ = shutdown_tx.send(());
            let _ = bridge_thread.join();
            return Err(err);
        }
    };
    let Some((prog, prog_args)) = cmd_argv.split_first() else {
        let _ = shutdown_tx.send(());
        let _ = bridge_thread.join();
        return Err("empty sandbox command".into());
    };

    let mut command = Command::new(prog);
    command.args(prog_args).env_clear().envs(child_env);

    #[cfg(target_os = "linux")]
    unsafe {
        let expected_parent = libc::getpid();
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != expected_parent {
                return Err(std::io::Error::other("supervisor exited before child exec"));
            }
            Ok(())
        });
    }

    static CHILD_PID: AtomicI32 = AtomicI32::new(0);
    static EPERM_EXIT_SIG: AtomicI32 = AtomicI32::new(0);
    extern "C" fn forward_signal(sig: libc::c_int) {
        let pid = CHILD_PID.load(Ordering::Relaxed);
        if pid > 0 {
            // If stdin is a TTY, Ctrl-C (SIGINT) is already delivered by the
            // kernel to the entire foreground process group; avoid double delivery.
            if sig == libc::SIGINT && unsafe { libc::isatty(libc::STDIN_FILENO) } == 1 {
                return;
            }
            let rc = unsafe { libc::kill(pid, sig) };
            // On FreeBSD with `doas`, the direct child runs as euid=0 so
            // non-root `kill()` returns EPERM. Record the signal so exiting
            // triggers `PROC_PDEATHSIG_CTL(SIGTERM)` in `mink-jail-exec`.
            if rc != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) {
                EPERM_EXIT_SIG.store(sig, Ordering::SeqCst);
            }
        }
    }

    let child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            if let Some(pos) = cmd_argv.iter().position(|a| a == "--env-file")
                && let Some(path) = cmd_argv.get(pos + 1)
            {
                let _ = std::fs::remove_file(path);
            }
            let _ = shutdown_tx.send(());
            let _ = bridge_thread.join();
            return Err(format!("spawn({prog}) failed: {err}"));
        }
    };
    CHILD_PID.store(child.id() as libc::c_int, Ordering::SeqCst);
    EPERM_EXIT_SIG.store(0, Ordering::SeqCst);

    unsafe {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = forward_signal as *const () as usize;
            // Omit SA_RESTART so waitpid wakes with EINTR when EPERM_EXIT_SIG is set.
            sa.sa_flags = 0;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }

    let mut raw_status: libc::c_int = 0;
    let wait_res = loop {
        let rc = unsafe { libc::waitpid(child.id() as libc::pid_t, &mut raw_status, 0) };
        if rc >= 0 {
            break Ok(std::process::ExitStatus::from_raw(raw_status));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            let sig = EPERM_EXIT_SIG.load(Ordering::SeqCst);
            if sig != 0 {
                CHILD_PID.store(0, Ordering::SeqCst);
                let _ = shutdown_tx.send(());
                let _ = bridge_thread.join();
                std::process::exit(128 + sig);
            }
            continue;
        }
        break Err(err);
    };
    CHILD_PID.store(0, Ordering::SeqCst);
    let _ = shutdown_tx.send(());
    let _ = bridge_thread.join();

    match wait_res {
        Ok(status) => {
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
            std::process::exit(code);
        }
        Err(err) => Err(format!("wait({prog}) failed: {err}")),
    }
}

#[cfg(not(unix))]
fn run_supervised_with_bridge(
    config: &SandboxConfig,
    _spec: llm_bridge::LlmBridgeSpec,
    exe: &Path,
    args: &[String],
) -> Result<(), String> {
    try_reexec(config, exe, args)
}

/// Wrap a child command invocation in the configured OS sandbox backend without
/// modifying `reexec_in_sandbox` startup behavior.
#[allow(unused_variables, dead_code)]
pub(crate) fn wrap_child_argv(
    config: &SandboxConfig,
    exe: &Path,
    args: &[String],
    cwd: &Path,
    pass_fd: Option<i32>,
) -> Result<Vec<String>, String> {
    #[cfg(target_os = "linux")]
    {
        if config.backend == "nsjail" || config.backend == "auto" {
            match platform_linux::try_nsjail_in_dir(config, exe, args, cwd, pass_fd, false, None) {
                Ok(cmd) => return Ok(cmd),
                Err(e) if config.backend == "nsjail" => return Err(e),
                Err(_) => {}
            }
        }
        if config.backend == "bwrap" || config.backend == "auto" {
            return platform_linux::try_bwrap_in_dir(config, exe, args, cwd, false, None)
                .map_err(|e| format!("bwrap: {e}"));
        }
        Err("no Linux sandbox backend available (tried nsjail, bwrap)".into())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = pass_fd;
        if config.backend != "auto" && config.backend != "sandbox-exec" {
            return Err(format!(
                "sandbox backend '{}' is not available on macOS (only sandbox-exec)",
                config.backend
            ));
        }
        platform_macos::try_sandbox_exec_in_dir(config, exe, args, cwd, false, None)
    }
    #[cfg(target_os = "freebsd")]
    {
        if config.backend != "auto" && config.backend != "jail" {
            return Err(format!(
                "sandbox backend '{}' is not available on FreeBSD (only jail)",
                config.backend
            ));
        }
        platform_freebsd::try_jail_in_dir(config, exe, args, cwd, pass_fd, false, None, None)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
    {
        let _ = (config, exe, args, cwd, pass_fd);
        Err("sandbox not supported on this platform".into())
    }
}

#[allow(unused_variables, dead_code)]
pub(crate) fn build_reexec_cmd(
    config: &SandboxConfig,
    exe: &Path,
    args: &[String],
    llm_bridge: Option<(&Path, &Path)>,
    child_env: Option<&[(std::ffi::OsString, std::ffi::OsString)]>,
) -> Result<Vec<String>, String> {
    #[cfg(target_os = "linux")]
    {
        let _ = child_env;
        let bridge_dir = llm_bridge.map(|(dir, _)| dir);
        if config.backend == "nsjail" || config.backend == "auto" {
            match platform_linux::try_nsjail(config, exe, args, bridge_dir) {
                Ok(cmd) => return Ok(cmd),
                Err(e) => {
                    if config.backend == "nsjail" {
                        return Err(e);
                    }
                    eprintln!("[mink] nsjail not available: {e}");
                }
            }
        }

        if config.backend == "bwrap" || config.backend == "auto" {
            return platform_linux::try_bwrap(config, exe, args, bridge_dir)
                .map_err(|e| format!("bwrap: {e}"));
        }

        Err("no Linux sandbox backend available (tried nsjail, bwrap)".into())
    }

    #[cfg(target_os = "macos")]
    {
        let _ = child_env;
        if config.backend != "auto" && config.backend != "sandbox-exec" {
            return Err(format!(
                "sandbox backend '{}' is not available on macOS (only sandbox-exec)",
                config.backend
            ));
        }
        platform_macos::try_sandbox_exec(config, exe, args, llm_bridge)
    }

    #[cfg(target_os = "freebsd")]
    {
        if config.backend != "auto" && config.backend != "jail" {
            return Err(format!(
                "sandbox backend '{}' is not available on FreeBSD (only jail)",
                config.backend
            ));
        }
        let bridge_dir = llm_bridge.map(|(dir, _)| dir);
        platform_freebsd::try_jail(config, exe, args, bridge_dir, child_env)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
    {
        Err("sandbox not supported on this platform".into())
    }
}

#[allow(unused_variables, dead_code)]
fn try_reexec(config: &SandboxConfig, exe: &Path, args: &[String]) -> Result<(), String> {
    let cmd = build_reexec_cmd(config, exe, args, None, None)?;
    #[cfg(unix)]
    {
        exec_cmd(&cmd)?;
        Err("sandbox exec returned unexpectedly".into())
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
        Err("sandbox not supported on this platform".into())
    }
}

/// Replace the current process with the given command.
/// Does NOT return on success.
///
/// Passes `MINK_SANDBOXED=1` directly via the child `Command` environment
/// instead of mutating the current process environment with `unsafe set_var`,
/// keeping re-exec sound even when invoked from a multi-threaded runtime.
#[cfg(unix)]
fn exec_cmd(cmd: &[String]) -> Result<(), String> {
    let (prog, args) = cmd
        .split_first()
        .ok_or_else(|| "empty sandbox command".to_string())?;
    let err = Command::new(prog)
        .args(args)
        .env("MINK_SANDBOXED", "1")
        .exec();
    Err(format!("exec({prog}) failed: {err}"))
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) const SAFE_HOME_SUBPATHS: [&str; 6] = [
    ".minkrc",
    ".config/mink",
    ".gitconfig",
    ".local",
    ".cargo",
    ".rustup",
];

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NsjailCgroupMode {
    V1,
    V2,
}

/// Linux bind mount 路径解析：绝对→原样，相对→与 cwd 拼接。纯函数，
/// 便于跨平台参数测试（macOS 的 sandbox-exec 另有带规范化的实现）。
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn resolve_dir_lexical(dir: &str, cwd: &Path) -> String {
    let p = Path::new(dir);
    if p.is_absolute() {
        p.display().to_string()
    } else {
        cwd.join(p).display().to_string()
    }
}

/// 构造 bwrap 完整 argv（含 "bwrap"）。纯函数：环境值（cwd/HOME/MINK_HOME）由调用方
/// 解析后传入，便于在任何平台做参数构造回归测试（真实执行仍在 Linux）。
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub(crate) fn bwrap_argv(
    config: &SandboxConfig,
    exe: &Path,
    args: &[String],
    cwd: &Path,
    home: Option<&str>,
    mink_home: Option<&str>,
    llm_bridge_dir: Option<&Path>,
) -> Vec<String> {
    let mut cmd: Vec<String> = vec!["bwrap".into()];

    // ── Minimal filesystem skeleton ──────────────────────────
    cmd.push("--dev".into());
    cmd.push("/dev".into());
    cmd.push("--proc".into());
    cmd.push("/proc".into());
    cmd.push("--tmpfs".into());
    cmd.push("/tmp".into());

    // ── Essential paths (binary + system libraries) ──────────
    // Without these the dynamically-linked binary won't even start.
    if let Some(parent) = exe.parent() {
        let parent_str = parent.display().to_string();
        if !parent_str.is_empty() {
            cmd.push("--ro-bind".into());
            cmd.push(parent_str.clone());
            cmd.push(parent_str);
        }
    }
    for d in ["/usr", "/lib", "/etc"] {
        cmd.push("--ro-bind".into());
        cmd.push(d.to_string());
        cmd.push(d.to_string());
    }
    if config.allow_network {
        cmd.push("--ro-bind-try".into());
        cmd.push("/run/systemd/resolve".into());
        cmd.push("/run/systemd/resolve".into());
    }
    // `/lib64` does not exist on all Linux targets (e.g. arm64 Debian/Alpine).
    cmd.push("--ro-bind-try".into());
    cmd.push("/lib64".into());
    cmd.push("/lib64".into());

    // ── Safe HOME subpaths (read-only for config/toolchains) ──
    // Never bind-mount all of `$HOME`, which would expose `~/.ssh`, `~/.aws`,
    // `~/.gnupg`, `~/.netrc`, etc. Mount before write_dirs so writable subtrees
    // beneath `$HOME` are not shadowed back to read-only.
    if let Some(home) = home.filter(|home| !home.is_empty()) {
        let home_trimmed = home.trim_end_matches('/');
        for sub in SAFE_HOME_SUBPATHS {
            let path = format!("{home_trimmed}/{sub}");
            cmd.push("--ro-bind-try".into());
            cmd.push(path.clone());
            cmd.push(path);
        }
    }

    // ── User-configured bind mounts ──────────────────────────
    // Write dirs imply read access; skip them in the read-only list
    // to prevent ro-bind from shadowing writable bind mount on
    // systems where mount order behaves unexpectedly.
    let write_paths: Vec<String> = config
        .write_dirs
        .iter()
        .map(|d| resolve_dir_lexical(d, cwd))
        .collect();
    let mut read_paths: Vec<String> = Vec::new();
    for d in &config.read_dirs {
        let resolved = resolve_dir_lexical(d, cwd);
        let resolved_path = Path::new(&resolved);
        if write_paths
            .iter()
            .any(|w| resolved_path.starts_with(Path::new(w)))
        {
            continue;
        }
        cmd.push("--ro-bind".into());
        cmd.push(resolved.clone());
        cmd.push(resolved.clone());
        read_paths.push(resolved);
    }
    for resolved in &write_paths {
        cmd.push("--bind".into());
        cmd.push(resolved.clone());
        cmd.push(resolved.clone());
    }

    // Ensure `--chdir` target exists inside the sandbox even when both
    // `read_dirs` and `write_dirs` are empty.
    let work_dir = config
        .write_dirs
        .first()
        .or(config.read_dirs.first())
        .map(|d| resolve_dir_lexical(d, cwd))
        .unwrap_or_else(|| cwd.display().to_string());
    let work_dir_covered = write_paths
        .iter()
        .chain(read_paths.iter())
        .any(|p| Path::new(&work_dir).starts_with(Path::new(p)));
    if !work_dir_covered {
        cmd.push("--ro-bind".into());
        cmd.push(work_dir.clone());
        cmd.push(work_dir.clone());
    }

    // ── MINK_HOME / default ~/.mink (writable for session persistence) ──
    if let Some(mink_home) = mink_home {
        cmd.push("--bind".into());
        cmd.push(mink_home.to_string());
        cmd.push(mink_home.to_string());
    }

    // ── Host LLM Bridge socket dir (only when network is disabled) ──
    if !config.allow_network
        && let Some(dir) = llm_bridge_dir
    {
        let dir_str = dir.display().to_string();
        cmd.push("--bind".into());
        cmd.push(dir_str.clone());
        cmd.push(dir_str);
    }

    // ── Namespace isolation ──────────────────────────────────
    cmd.push("--unshare-pid".into());
    cmd.push("--unshare-ipc".into());
    cmd.push("--unshare-uts".into());
    if home.is_none() {
        cmd.push("--new-session".into());
    }
    // 沙箱随 bwrap 退出：bwrap 被杀（SIGKILL/SIGTERM/父进程死亡）时，内核向命名空间内
    // PID1 投递 SIGKILL ⇒ 整个 PID 命名空间被清空。不加这一项时，父侧只杀 bwrap
    // 杀不到沙箱内的 worker（它会成为孤儿并继续跑）。
    cmd.push("--die-with-parent".into());

    if !config.allow_network {
        cmd.push("--unshare-net".into());
    }

    // ── Working directory (same logic as nsjail) ──────────────
    cmd.push("--chdir".into());
    cmd.push(work_dir);

    // ── Target binary ────────────────────────────────────────
    cmd.push("--".into());
    cmd.push(exe.display().to_string());
    if args.len() > 1 {
        cmd.extend(args[1..].iter().cloned());
    }

    cmd
}

/// 构造 nsjail 完整 argv（含 "nsjail"）。纯函数：环境值（cwd/HOME/MINK_HOME/TMPDIR）与
/// `/lib64` 存在性由调用方传入，便于跨平台参数回归测试。
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn nsjail_argv(
    config: &SandboxConfig,
    exe: &Path,
    args: &[String],
    cwd: &Path,
    safe_home_subpaths: &[String],
    mink_home: Option<&str>,
    tmpdir: Option<&str>,
    has_lib64: bool,
    has_systemd_resolve: bool,
    cgroup_mode: Option<NsjailCgroupMode>,
    llm_bridge_dir: Option<&Path>,
) -> Vec<String> {
    let mut cmd: Vec<String> = vec!["nsjail".into(), "--mode".into(), "execve".into()];

    if let Some(parent) = exe.parent() {
        let parent_str = parent.display().to_string();
        if !parent_str.is_empty() {
            cmd.push("--bindmount_ro".into());
            cmd.push(format!("{0}:{0}", parent_str));
        }
    }
    for d in ["/usr", "/lib", "/etc"] {
        cmd.push("--bindmount_ro".into());
        cmd.push(format!("{0}:{0}", d));
    }
    if config.allow_network && has_systemd_resolve {
        cmd.push("--bindmount_ro".into());
        cmd.push("/run/systemd/resolve:/run/systemd/resolve".into());
    }
    if has_lib64 {
        cmd.push("--bindmount_ro".into());
        cmd.push("/lib64:/lib64".into());
    }

    // ── Temp directory (tmpfs for Edit tool unified_diff_color, etc.) ──
    cmd.push("--tmpfs".into());
    cmd.push("/tmp".into());
    if let Some(tmpdir) = tmpdir.filter(|t| !t.is_empty() && *t != "/tmp") {
        cmd.push("--tmpfs".into());
        cmd.push(tmpdir.to_string());
    }

    // ── Safe HOME subpaths (read-only for config/toolchains) ──
    // Never bind-mount all of `$HOME` (exposes `~/.ssh`, `~/.aws`, etc.).
    for subpath in safe_home_subpaths {
        cmd.push("--bindmount_ro".into());
        cmd.push(format!("{0}:{0}", subpath));
    }

    // ── User-configured bind mounts ──────────────────────────
    let write_paths: Vec<String> = config
        .write_dirs
        .iter()
        .map(|d| resolve_dir_lexical(d, cwd))
        .collect();
    let mut read_paths: Vec<String> = Vec::new();
    for d in &config.read_dirs {
        let resolved = resolve_dir_lexical(d, cwd);
        let resolved_path = Path::new(&resolved);
        if write_paths
            .iter()
            .any(|w| resolved_path.starts_with(Path::new(w)))
        {
            continue;
        }
        cmd.push("--bindmount_ro".into());
        cmd.push(format!("{0}:{0}", resolved));
        read_paths.push(resolved);
    }
    for resolved in &write_paths {
        cmd.push("--bindmount".into());
        cmd.push(format!("{0}:{0}", resolved));
    }

    let work_dir = config
        .write_dirs
        .first()
        .or(config.read_dirs.first())
        .map(|d| resolve_dir_lexical(d, cwd))
        .unwrap_or_else(|| cwd.display().to_string());
    let work_dir_covered = write_paths
        .iter()
        .chain(read_paths.iter())
        .any(|p| Path::new(&work_dir).starts_with(Path::new(p)));
    if !work_dir_covered {
        cmd.push("--bindmount_ro".into());
        cmd.push(format!("{0}:{0}", work_dir));
    }

    // ── MINK_HOME / default ~/.mink (writable for session persistence) ──
    if let Some(mink_home) = mink_home.filter(|m| !m.is_empty() && *m != "/") {
        cmd.push("--bindmount".into());
        cmd.push(format!("{0}:{0}", mink_home));
    }

    // ── Host LLM Bridge socket dir (only when network is disabled) ──
    if !config.allow_network
        && let Some(dir) = llm_bridge_dir
    {
        let dir_str = dir.display().to_string();
        cmd.push("--bindmount".into());
        cmd.push(format!("{dir_str}:{dir_str}"));
    }

    cmd.push("--cwd".into());
    cmd.push(work_dir);

    // ── Environment ──────────────────────────────────────────
    // nsjail strips the process environment unless `--keep_env` is given;
    // also forward MINK_SANDBOXED=1 explicitly to prevent re-exec loops.
    cmd.push("--keep_env".into());
    cmd.push("-E".into());
    cmd.push("MINK_SANDBOXED=1".into());

    // ── Resource limits ──────────────────────────────────────
    if let Some(mode) = cgroup_mode {
        if mode == NsjailCgroupMode::V2 {
            cmd.push("--use_cgroupv2".into());
        }
        cmd.push("--cgroup_mem_max".into());
        cmd.push(config.max_memory_mb.saturating_mul(1024 * 1024).to_string());
        cmd.push("--cgroup_pids_max".into());
        cmd.push(config.max_pids.to_string());
    }
    cmd.push("--time_limit".into());
    cmd.push(config.timeout_secs.to_string());

    if config.allow_network {
        cmd.push("--disable_clone_newnet".into());
    } else {
        cmd.push("--iface_no_lo".into());
    }

    // ── Target binary ────────────────────────────────────────
    cmd.push("--".into());
    cmd.push(exe.display().to_string());
    if args.len() > 1 {
        cmd.extend(args[1..].iter().cloned());
    }

    cmd
}

/// 构造 FreeBSD `mink-jail-exec` 完整 argv（非 root 时前缀 `doas -n`）。
/// 纯函数，便于在所有平台做参数构造回归测试。
#[cfg_attr(not(any(target_os = "freebsd", test)), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn jail_argv(
    config: &SandboxConfig,
    jail_exec_bin: &str,
    use_doas: bool,
    exe: &Path,
    args: &[String],
    cwd: &Path,
    safe_home_subpaths: &[String],
    mink_home: Option<&str>,
    env_file: Option<&Path>,
    llm_bridge_dir: Option<&Path>,
) -> Vec<String> {
    let mut cmd: Vec<String> = if use_doas {
        vec!["doas".into(), "-n".into(), jail_exec_bin.into()]
    } else {
        vec![jail_exec_bin.into()]
    };

    for subpath in safe_home_subpaths {
        cmd.push("--ro-bind".into());
        cmd.push(subpath.clone());
    }

    let write_paths: Vec<String> = config
        .write_dirs
        .iter()
        .map(|d| resolve_dir_lexical(d, cwd))
        .collect();
    let mut read_paths: Vec<String> = Vec::new();
    for d in &config.read_dirs {
        let resolved = resolve_dir_lexical(d, cwd);
        let resolved_path = Path::new(&resolved);
        if write_paths
            .iter()
            .any(|w| resolved_path.starts_with(Path::new(w)))
        {
            continue;
        }
        cmd.push("--ro-bind".into());
        cmd.push(resolved.clone());
        read_paths.push(resolved);
    }
    for resolved in &write_paths {
        cmd.push("--bind".into());
        cmd.push(resolved.clone());
    }

    let work_dir = config
        .write_dirs
        .first()
        .or(config.read_dirs.first())
        .map(|d| resolve_dir_lexical(d, cwd))
        .unwrap_or_else(|| cwd.display().to_string());
    let work_dir_covered = write_paths
        .iter()
        .chain(read_paths.iter())
        .any(|p| Path::new(&work_dir).starts_with(Path::new(p)));
    if !work_dir_covered {
        cmd.push("--ro-bind".into());
        cmd.push(work_dir.clone());
    }

    if let Some(mink_home) = mink_home.filter(|m| !m.is_empty() && *m != "/") {
        cmd.push("--bind".into());
        cmd.push(mink_home.to_string());
    }

    if !config.allow_network
        && let Some(dir) = llm_bridge_dir
    {
        cmd.push("--bridge-dir".into());
        cmd.push(dir.display().to_string());
    }

    if let Some(path) = env_file {
        cmd.push("--env-file".into());
        cmd.push(path.display().to_string());
    }

    cmd.push("--chdir".into());
    cmd.push(work_dir);

    if config.allow_network {
        cmd.push("--allow-net".into());
    }
    if config.max_memory_mb > 0 {
        cmd.push("--max-memory-mb".into());
        cmd.push(config.max_memory_mb.to_string());
    }
    if config.max_pids > 0 {
        cmd.push("--max-pids".into());
        cmd.push(config.max_pids.to_string());
    }

    cmd.push("--".into());
    cmd.push(exe.display().to_string());
    if args.len() > 1 {
        cmd.extend(args[1..].iter().cloned());
    }

    cmd
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> SandboxConfig {
        SandboxConfig {
            enabled: true,
            backend: "bwrap".into(),
            ..Default::default()
        }
    }

    /// 进程树回收依赖的命名空间与父死标志必须存在（Linux 不变量）。
    #[test]
    fn bwrap_argv_pins_namespace_and_parent_death_flags() {
        let argv = bwrap_argv(
            &config(),
            Path::new("/opt/mink/bin/mink"),
            &["mink".into(), "run".into()],
            Path::new("/work"),
            None,
            None,
            None,
        );
        assert_eq!(argv[0], "bwrap");
        for flag in [
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
            "--die-with-parent",
        ] {
            assert!(
                argv.iter().any(|arg| arg == flag),
                "missing {flag}: {argv:?}"
            );
        }
        assert!(
            !argv.iter().any(|arg| arg == "--unshare-net"),
            "network is allowed by default: {argv:?}"
        );
        let separator = argv.iter().position(|arg| arg == "--").expect("--");
        assert_eq!(argv[separator + 1], "/opt/mink/bin/mink");
        assert_eq!(&argv[separator + 2..], &["run".to_string()]);
    }

    /// 写目录隐含读权限（ro-bind 不得遮蔽 bind）、相对路径按 cwd 解析、
    /// 工作目录取第一个写目录、网络开关生效。
    #[test]
    fn bwrap_argv_write_dirs_imply_read_and_choose_workdir() {
        let cfg = SandboxConfig {
            enabled: true,
            backend: "bwrap".into(),
            read_dirs: vec![
                "/data/read".into(),
                "/data/write/sub".into(),
                "./relative".into(),
            ],
            write_dirs: vec!["/data/write".into()],
            allow_network: false,
            ..Default::default()
        };
        let argv = bwrap_argv(
            &cfg,
            Path::new("/bin/mink"),
            &["mink".into()],
            Path::new("/work"),
            Some("/home/u"),
            Some("/home/u/.mink"),
            Some(Path::new("/tmp/mb-123-deadbeef")),
        );
        let has_triple = |flag: &str, path: &str| {
            argv.windows(3)
                .any(|window| window[0] == flag && window[1] == path && window[2] == path)
        };
        assert!(has_triple("--ro-bind", "/data/read"), "{argv:?}");
        assert!(
            !has_triple("--ro-bind", "/data/write/sub"),
            "a write subtree must not be ro-bound: {argv:?}"
        );
        assert!(has_triple("--bind", "/data/write"), "{argv:?}");
        assert!(
            !has_triple("--ro-bind", "/home/u"),
            "full $HOME must never be mounted: {argv:?}"
        );
        assert!(has_triple("--ro-bind-try", "/home/u/.minkrc"), "{argv:?}");
        assert!(has_triple("--bind", "/home/u/.mink"), "{argv:?}");
        assert!(
            argv.iter()
                .any(|arg| arg.starts_with("/work/") && arg.ends_with("relative")),
            "relative read dirs resolve against cwd: {argv:?}"
        );
        let chdir = argv
            .iter()
            .position(|arg| arg == "--chdir")
            .expect("--chdir");
        assert_eq!(argv[chdir + 1], "/data/write");
        assert!(
            argv.iter().any(|arg| arg == "--unshare-net"),
            "allow_network=false must unshare the network: {argv:?}"
        );
        assert!(
            has_triple("--bind", "/tmp/mb-123-deadbeef"),
            "allow_network=false with bridge must bind bridge dir: {argv:?}"
        );
    }

    #[test]
    fn bwrap_mounts_home_before_write_dirs_and_keeps_sibling_read_dirs() {
        let cfg = SandboxConfig {
            enabled: true,
            backend: "bwrap".into(),
            read_dirs: vec!["/home/u/repo2".into()],
            write_dirs: vec!["/home/u/repo".into()],
            ..Default::default()
        };
        let argv = bwrap_argv(
            &cfg,
            Path::new("/bin/mink"),
            &["mink".into()],
            Path::new("/home/u/repo"),
            Some("/home/u"),
            Some("/home/u/.mink"),
            None,
        );
        let triple_pos = |flag: &str, path: &str| {
            argv.windows(3)
                .position(|w| w[0] == flag && w[1] == path && w[2] == path)
        };
        assert!(
            triple_pos("--ro-bind", "/home/u").is_none(),
            "full $HOME must not be bind-mounted: {argv:?}"
        );
        let home_cfg_pos =
            triple_pos("--ro-bind-try", "/home/u/.minkrc").expect("$HOME/.minkrc mount");
        let write_pos = triple_pos("--bind", "/home/u/repo").expect("write dir mount");
        let sibling_pos = triple_pos("--ro-bind", "/home/u/repo2").expect("sibling read dir mount");
        assert!(
            home_cfg_pos < write_pos,
            "safe $HOME subpath mounts must precede write_dirs beneath $HOME: {argv:?}"
        );
        assert!(
            home_cfg_pos < sibling_pos,
            "sibling read_dir with shared string prefix must not be skipped: {argv:?}"
        );
    }

    #[test]
    fn nsjail_argv_orders_home_before_write_dirs_and_handles_network_and_env() {
        let cfg = SandboxConfig {
            enabled: true,
            backend: "nsjail".into(),
            read_dirs: vec!["/home/u/repo2".into()],
            write_dirs: vec!["/home/u/repo".into()],
            allow_network: true,
            ..Default::default()
        };
        let safe_subpaths = vec!["/home/u/.minkrc".to_string()];
        let argv = nsjail_argv(
            &cfg,
            Path::new("/bin/mink"),
            &["mink".into(), "run".into()],
            Path::new("/home/u/repo"),
            &safe_subpaths,
            Some("/home/u/.mink"),
            None,
            false,
            true,
            Some(NsjailCgroupMode::V2),
            Some(Path::new("/tmp/mb-123-deadbeef")),
        );
        let pair_pos =
            |flag: &str, spec: &str| argv.windows(2).position(|w| w[0] == flag && w[1] == spec);
        assert!(
            pair_pos("--bindmount_ro", "/home/u:/home/u").is_none(),
            "full $HOME must not be mounted: {argv:?}"
        );
        let home_pos =
            pair_pos("--bindmount_ro", "/home/u/.minkrc:/home/u/.minkrc").expect("safe subpath");
        let write_pos = pair_pos("--bindmount", "/home/u/repo:/home/u/repo").expect("write mount");
        assert!(home_pos < write_pos, "{argv:?}");
        assert!(
            pair_pos("--bindmount_ro", "/home/u/repo2:/home/u/repo2").is_some(),
            "sibling read dir must be preserved: {argv:?}"
        );
        assert!(
            argv.iter().any(|arg| arg == "--use_cgroupv2"),
            "cgroupv2 mode must emit --use_cgroupv2: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg == "--disable_proc"),
            "--disable_proc breaks /proc/self/exe and must be omitted: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg == "/lib64:/lib64"),
            "missing /lib64 must not be mounted: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg == "/run:/run"),
            "entire /run must never be mounted: {argv:?}"
        );
        assert!(
            pair_pos(
                "--bindmount_ro",
                "/run/systemd/resolve:/run/systemd/resolve"
            )
            .is_some(),
            "allow_network=true should mount systemd-resolve when present: {argv:?}"
        );
        assert!(argv.iter().any(|arg| arg == "--keep_env"), "{argv:?}");
        assert!(
            pair_pos("-E", "MINK_SANDBOXED=1").is_some(),
            "MINK_SANDBOXED=1 must be forwarded to nsjail: {argv:?}"
        );
        assert!(
            argv.iter().any(|arg| arg == "--disable_clone_newnet"),
            "allow_network=true must disable network namespace cloning: {argv:?}"
        );
        assert!(
            pair_pos("--bindmount", "/tmp/mb-123-deadbeef:/tmp/mb-123-deadbeef").is_none(),
            "allow_network=true must not mount bridge dir: {argv:?}"
        );
    }

    #[test]
    fn bwrap_omits_run_and_resolve_when_network_disabled_or_ptc_mode() {
        let mut cfg = config();
        cfg.allow_network = false;
        let argv = bwrap_argv(
            &cfg,
            Path::new("/bin/mink"),
            &["mink".into()],
            Path::new("/work"),
            None,
            None,
            None,
        );
        assert!(
            !argv.iter().any(|arg| arg == "/run"),
            "/run must not be mounted: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg == "/run/systemd/resolve"),
            "resolve dir must not be mounted when allow_network=false: {argv:?}"
        );
        assert!(
            !argv.iter().any(|arg| arg == "/home/u"),
            "home=None must not mount $HOME: {argv:?}"
        );
        assert!(
            argv.iter().any(|arg| arg == "--new-session"),
            "PTC (home=None) must isolate tty with --new-session: {argv:?}"
        );
        assert!(
            argv.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == "/work" && w[2] == "/work"),
            "empty read/write_dirs must bind-mount cwd for --chdir: {argv:?}"
        );
    }

    #[test]
    fn jail_argv_prefixes_doas_for_non_root_and_handles_bridge_and_write_dirs() {
        let cfg = SandboxConfig {
            enabled: true,
            backend: "jail".into(),
            read_dirs: vec!["/data/read".into(), "/data/write/sub".into()],
            write_dirs: vec!["/data/write".into()],
            allow_network: false,
            max_memory_mb: 512,
            max_pids: 32,
            ..Default::default()
        };
        let argv = jail_argv(
            &cfg,
            "/usr/local/bin/mink-jail-exec",
            true,
            Path::new("/usr/local/bin/mink"),
            &["mink".into(), "run".into()],
            Path::new("/work"),
            &["/home/u/.minkrc".into()],
            Some("/home/u/.mink"),
            Some(Path::new("/tmp/mje-1-abcd")),
            Some(Path::new("/tmp/mb-1-abcd")),
        );
        assert_eq!(&argv[..3], &["doas", "-n", "/usr/local/bin/mink-jail-exec"]);
        let has_pair = |flag: &str, val: &str| argv.windows(2).any(|w| w[0] == flag && w[1] == val);
        assert!(has_pair("--ro-bind", "/home/u/.minkrc"), "{argv:?}");
        assert!(has_pair("--ro-bind", "/data/read"), "{argv:?}");
        assert!(
            !has_pair("--ro-bind", "/data/write/sub"),
            "write subtree must not be ro-bound: {argv:?}"
        );
        assert!(has_pair("--bind", "/data/write"), "{argv:?}");
        assert!(has_pair("--bind", "/home/u/.mink"), "{argv:?}");
        assert!(has_pair("--bridge-dir", "/tmp/mb-1-abcd"), "{argv:?}");
        assert!(has_pair("--env-file", "/tmp/mje-1-abcd"), "{argv:?}");
        assert!(has_pair("--chdir", "/data/write"), "{argv:?}");
        assert!(has_pair("--max-memory-mb", "512"), "{argv:?}");
        assert!(has_pair("--max-pids", "32"), "{argv:?}");
        assert!(!argv.iter().any(|a| a == "--allow-net"), "{argv:?}");
        let sep = argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(&argv[sep + 1..], &["/usr/local/bin/mink", "run"]);
    }

    #[test]
    fn jail_argv_runs_directly_as_root_and_omits_bridge_when_network_allowed() {
        let cfg = SandboxConfig {
            enabled: true,
            backend: "jail".into(),
            allow_network: true,
            ..Default::default()
        };
        let argv = jail_argv(
            &cfg,
            "/usr/local/bin/mink-jail-exec",
            false,
            Path::new("/usr/local/bin/mink"),
            &["mink".into()],
            Path::new("/work"),
            &[],
            None,
            None,
            Some(Path::new("/tmp/mb-unused")),
        );
        assert_eq!(argv[0], "/usr/local/bin/mink-jail-exec");
        assert!(argv.iter().any(|a| a == "--allow-net"), "{argv:?}");
        assert!(!argv.iter().any(|a| a == "--bridge-dir"), "{argv:?}");
        assert!(
            argv.windows(2)
                .any(|w| w[0] == "--ro-bind" && w[1] == "/work"),
            "empty dirs must ro-bind cwd for --chdir: {argv:?}"
        );
    }
}
