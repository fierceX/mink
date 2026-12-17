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
    // Prevent infinite re-exec loop
    if std::env::var("MINK_SANDBOXED").is_ok() {
        return;
    }

    if !config.is_active() {
        return;
    }

    // Linux：父进程（宿主 / agent）死亡时让本进程立即收到 SIGKILL，避免沙箱监工
    // （bwrap / nsjail）成为孤儿；与 bwrap 的 `--die-with-parent` 配合可整棵树回收
    // （父死 → 监工死 → 命名空间 PID1 死 → 命名空间内全部进程死）。
    // 边界（不宣称已覆盖全部情况）：
    // - prctl 的“父”是创建本进程的线程；embed 场景由常驻运行时线程创建。
    // - 带 setuid/setgid/capabilities 的 exec 可能清除该设置；本进程只 exec 同用户的
    //   bwrap/nsjail，不依赖对任意外部二进制的继承。
    // - 注册是两步操作，仍有极小竞态窗口；这里做“返回值检查 + 注册后父身份复检”，
    //   已能拦住父在本进程注册前已死亡的常见情形；彻底关闭需启动协议携带 owner 身份。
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

    let result = try_reexec(config, exe, args);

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
            match platform_linux::try_nsjail_in_dir(config, exe, args, cwd, pass_fd, false) {
                Ok(cmd) => return Ok(cmd),
                Err(e) if config.backend == "nsjail" => return Err(e),
                Err(_) => {}
            }
        }
        if config.backend == "bwrap" || config.backend == "auto" {
            return platform_linux::try_bwrap_in_dir(config, exe, args, cwd, false)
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
        platform_macos::try_sandbox_exec_in_dir(config, exe, args, cwd, false)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (config, exe, args, cwd, pass_fd);
        Err("sandbox not supported on this platform".into())
    }
}

#[allow(unused_variables, dead_code)] // 非 Linux/macOS 平台（如 FreeBSD）无 sandbox 实现
fn try_reexec(config: &SandboxConfig, exe: &Path, args: &[String]) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        if config.backend == "nsjail" || config.backend == "auto" {
            match platform_linux::try_nsjail(config, exe, args) {
                Ok(cmd) => {
                    exec_cmd(&cmd)?;
                    return Err("nsjail exec returned unexpectedly".into());
                }
                Err(e) => {
                    if config.backend == "nsjail" {
                        return Err(e); // explicit backend request → hard error
                    }
                    // auto mode: fall through to bwrap
                    eprintln!("[mink] nsjail not available: {e}");
                }
            }
        }

        if config.backend == "bwrap" || config.backend == "auto" {
            match platform_linux::try_bwrap(config, exe, args) {
                Ok(cmd) => {
                    exec_cmd(&cmd)?;
                    return Err("bwrap exec returned unexpectedly".into());
                }
                Err(e) => {
                    return Err(format!("bwrap: {e}"));
                }
            }
        }

        Err("no Linux sandbox backend available (tried nsjail, bwrap)".into())
    }

    #[cfg(target_os = "macos")]
    {
        // macOS 只有 sandbox-exec 一个实现：显式请求其他 backend 是配置
        // 错误，硬失败而不是静默回退（与 Linux 的显式 backend 语义一致）。
        if config.backend != "auto" && config.backend != "sandbox-exec" {
            return Err(format!(
                "sandbox backend '{}' is not available on macOS (only sandbox-exec)",
                config.backend
            ));
        }
        match platform_macos::try_sandbox_exec(config, exe, args) {
            Ok(cmd) => {
                exec_cmd(&cmd)?;
                Err("sandbox-exec returned unexpectedly".into())
            }
            Err(e) => Err(e),
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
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
}
