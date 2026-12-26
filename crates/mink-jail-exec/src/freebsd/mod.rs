mod cli;
mod devfs;
mod jail;
mod mount;
mod rctl;

use std::ffi::{CStr, CString};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

const JAIL_BASE_DIR: &str = "/var/run/mink-jail";
const PROC_PDEATHSIG_CTL: libc::c_int = 11;
const PROC_NO_NEW_PRIVS_CTL: libc::c_int = 19;
const PROC_NO_NEW_PRIVS_ENABLE: libc::c_int = 1;
const MAX_ENV_FILE_BYTES: u64 = 256 * 1024;

const SYSTEM_RO_DIRS: &[&str] = &[
    "/bin",
    "/sbin",
    "/lib",
    "/libexec",
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/lib32",
    "/usr/libexec",
    "/usr/include",
    "/usr/share",
    "/usr/local",
    "/etc",
];

const LD_HINTS_FILES: &[&str] = &["/var/run/ld-elf.so.hints", "/var/run/ld-elf32.so.hints"];

struct TargetIdentity {
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: Vec<libc::gid_t>,
}

pub fn run() -> i32 {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let args = match cli::parse(&raw_args) {
        Ok(args) => args,
        Err(err) => {
            eprintln!("mink-jail-exec: {err}");
            return 1;
        }
    };

    match run_inner(args) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("mink-jail-exec: {err}");
            1
        }
    }
}

fn run_inner(args: cli::Args) -> Result<i32, String> {
    if unsafe { libc::geteuid() } != 0 {
        return Err("must run with euid=0 (install via doas or run as root)".into());
    }

    let id = resolve_target_identity(args.uid, args.gid)?;

    // Register parent-death SIGTERM so supervisor performs deterministic cleanup
    // even if the outer host process is SIGKILLed.
    let parent_pid = register_parent_death_sigterm()?;

    let base_dir = Path::new(JAIL_BASE_DIR);
    mount::ensure_jail_base_dir(base_dir)?;
    mount::cleanup_stale_jails(base_dir);

    let envp = load_env_file_and_unlink(args.env_file.as_deref(), &id)?;

    let rand_hex = random_hex(4)?;
    let my_pid = std::process::id();
    let jail_name = format!("mink_{my_pid}_{rand_hex}");
    let jail_root = base_dir.join(format!("j-{my_pid}-{rand_hex}"));
    std::fs::create_dir(&jail_root)
        .map_err(|e| format!("create jail root {} failed: {e}", jail_root.display()))?;

    let mut mounts = mount::MountGuard::new();
    let result = (|| -> Result<i32, String> {
        // 1. Validate user-requested paths under target user credentials so root
        //    cannot bypass parent directory permissions via nullfs. Regular
        //    files are read inside the dropped-privilege context to eliminate
        //    the symlink-swap TOCTOU window.
        let mut rw_dirs: Vec<mount::ValidatedDir> = Vec::new();
        for p in &args.binds {
            match mount::validate_user_accessible_path(p, id.uid, id.gid, &id.groups, true)? {
                mount::ValidatedBind::Dir(d) => rw_dirs.push(d),
                mount::ValidatedBind::File(_) => {
                    return Err(format!(
                        "writable --bind must be a directory: {}",
                        p.display()
                    ));
                }
            }
        }
        if let Some(bridge) = args.bridge_dir.as_deref() {
            match mount::validate_user_accessible_path(bridge, id.uid, id.gid, &id.groups, true)? {
                mount::ValidatedBind::Dir(d) => rw_dirs.push(d),
                mount::ValidatedBind::File(_) => {
                    return Err(format!(
                        "--bridge-dir must be a directory: {}",
                        bridge.display()
                    ));
                }
            }
        }

        let mut ro_dirs: Vec<mount::ValidatedDir> = Vec::new();
        let mut ro_files: Vec<mount::ValidatedFile> = Vec::new();
        for p in &args.ro_binds {
            match mount::validate_user_accessible_path(p, id.uid, id.gid, &id.groups, false)? {
                mount::ValidatedBind::Dir(d) => ro_dirs.push(d),
                mount::ValidatedBind::File(f) => ro_files.push(f),
            }
        }

        // Canonicalize executable under target user credentials so symlinked
        // binary paths resolve to the mounted real path during execve.
        let exe_canon = mount::validate_user_executable(&args.exe, id.uid, id.gid, &id.groups)?;
        if let Some(exe_parent) = exe_canon.parent() {
            match mount::validate_user_accessible_path(
                exe_parent, id.uid, id.gid, &id.groups, false,
            )? {
                mount::ValidatedBind::Dir(d) => {
                    let covered_by_sys = SYSTEM_RO_DIRS
                        .iter()
                        .any(|s| d.path.starts_with(Path::new(s)));
                    if !covered_by_sys {
                        ro_dirs.push(d);
                    }
                }
                mount::ValidatedBind::File(_) => {}
            }
        }

        let chdir = args.chdir.as_ref().expect("chdir validated in cli::parse");
        let chdir_dir =
            match mount::validate_user_accessible_path(chdir, id.uid, id.gid, &id.groups, false)? {
                mount::ValidatedBind::Dir(d) => d,
                mount::ValidatedBind::File(_) => {
                    return Err(format!("--chdir must be a directory: {}", chdir.display()));
                }
            };
        let chdir_canon = chdir_dir.path.clone();

        // 2. Mount base system skeleton (DO NOT mount /usr wholesale to avoid /usr/home).
        for sys_dir in SYSTEM_RO_DIRS {
            let src = Path::new(sys_dir);
            if src.is_dir() {
                let dst = mount::jail_target_path(&jail_root, src)?;
                mounts.mount_nullfs(src, &dst, true)?;
            }
        }
        for hint in LD_HINTS_FILES {
            let src = Path::new(hint);
            if src.is_file() {
                let dst = mount::jail_target_path(&jail_root, src)?;
                mount::copy_root_file_ro(src, &dst)?;
            }
        }

        // Mirror host `/home` symlink (common on upgraded FreeBSD systems where
        // `/home -> usr/home`) so `HOME=/home/<user>` and `~/.mink` stay valid.
        if let Ok(home_meta) = std::fs::symlink_metadata("/home")
            && home_meta.file_type().is_symlink()
            && let Ok(target) = std::fs::read_link("/home")
        {
            let jail_home = jail_root.join("home");
            if std::fs::symlink_metadata(&jail_home).is_err() {
                let _ = std::os::unix::fs::symlink(&target, &jail_home);
            }
        }

        // Mount tmpfs at /tmp BEFORE user binds so binds under /tmp stack cleanly.
        mounts.mount_tmpfs(&jail_root.join("tmp"))?;

        // Mount devfs and apply minimal ruleset.
        let dev_path = jail_root.join("dev");
        mounts.mount_devfs(&dev_path)?;
        devfs::apply_minimal_ruleset(&dev_path)?;

        // Ensure chdir target is covered.
        let chdir_covered = rw_dirs.iter().any(|w| chdir_canon.starts_with(&w.path))
            || ro_dirs.iter().any(|r| chdir_canon.starts_with(&r.path))
            || SYSTEM_RO_DIRS
                .iter()
                .any(|s| chdir_canon.starts_with(Path::new(s)));
        if !chdir_covered {
            ro_dirs.push(chdir_dir);
        }

        // Sort & deduplicate RO/RW dirs by path; skip any RO subtree beneath an RW dir.
        ro_dirs.sort_by(|a, b| a.path.cmp(&b.path));
        ro_dirs.dedup_by(|a, b| a.path == b.path);
        rw_dirs.sort_by(|a, b| a.path.cmp(&b.path));
        rw_dirs.dedup_by(|a, b| a.path == b.path);

        for dir in &ro_dirs {
            if rw_dirs.iter().any(|w| dir.path.starts_with(&w.path)) {
                continue;
            }
            if SYSTEM_RO_DIRS.iter().any(|s| dir.path == Path::new(s)) {
                continue;
            }
            let dst = mount::jail_target_path(&jail_root, &dir.path)?;
            mounts.mount_nullfs_checked(dir, &dst, true)?;
        }
        for dir in &rw_dirs {
            let dst = mount::jail_target_path(&jail_root, &dir.path)?;
            mounts.mount_nullfs_checked(dir, &dst, false)?;
        }
        for file in &ro_files {
            // Skip files already covered by RW, RO, or system RO nullfs mounts
            // (writing into a mounted RO nullfs would fail with EROFS).
            if rw_dirs.iter().any(|w| file.path.starts_with(&w.path))
                || ro_dirs.iter().any(|r| file.path.starts_with(&r.path))
                || SYSTEM_RO_DIRS
                    .iter()
                    .any(|s| file.path.starts_with(Path::new(s)))
            {
                continue;
            }
            let dst = mount::jail_target_path(&jail_root, &file.path)?;
            mount::write_file_ro(&dst, &file.bytes)?;
        }

        // 3. Create ephemeral jail & optional rctl limits.
        let mut jail = jail::JailHandle::create(&jail_name, &jail_root, args.allow_net)?;
        let mut rctl = rctl::RctlGuard::apply(&jail_name, args.max_memory_mb, args.max_pids);

        // 4. Prepare exec arguments using the canonicalized executable path.
        let c_exe = CString::new(exe_canon.as_os_str().as_bytes())
            .map_err(|_| "executable path contains NUL".to_string())?;
        let c_args: Vec<CString> = args
            .cmd_args
            .iter()
            .map(|a| CString::new(a.as_str()).map_err(|_| "arg contains NUL".to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut argv_ptrs: Vec<*const libc::c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());
        let mut envp_ptrs: Vec<*const libc::c_char> = envp.iter().map(|s| s.as_ptr()).collect();
        envp_ptrs.push(std::ptr::null());
        let c_chdir = CString::new(chdir_canon.as_os_str().as_bytes())
            .map_err(|_| "chdir path contains NUL".to_string())?;

        // 5. Block termination signals before fork so kqueue handles them race-free.
        let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, libc::SIGTERM);
            libc::sigaddset(&mut mask, libc::SIGINT);
            libc::sigaddset(&mut mask, libc::SIGHUP);
            libc::sigprocmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
        }

        let child_pid = unsafe { libc::fork() };
        if child_pid < 0 {
            return Err(format!("fork failed: {}", std::io::Error::last_os_error()));
        }
        if child_pid == 0 {
            // Child inside ephemeral jail.
            unsafe {
                libc::sigprocmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
            }
            if let Err(err) = jail.attach() {
                eprintln!("mink-jail-exec child: {err}");
                unsafe { libc::_exit(126) };
            }
            unsafe {
                if !id.groups.is_empty()
                    && libc::setgroups(id.groups.len() as libc::c_int, id.groups.as_ptr()) != 0
                {
                    eprintln!(
                        "mink-jail-exec child: setgroups failed: {}",
                        std::io::Error::last_os_error()
                    );
                    libc::_exit(126);
                }
                if libc::setgid(id.gid) != 0 {
                    eprintln!(
                        "mink-jail-exec child: setgid failed: {}",
                        std::io::Error::last_os_error()
                    );
                    libc::_exit(126);
                }
                if libc::setuid(id.uid) != 0 {
                    eprintln!(
                        "mink-jail-exec child: setuid failed: {}",
                        std::io::Error::last_os_error()
                    );
                    libc::_exit(126);
                }
                let enable = PROC_NO_NEW_PRIVS_ENABLE;
                if libc::procctl(
                    libc::P_PID,
                    0,
                    PROC_NO_NEW_PRIVS_CTL,
                    (&enable as *const libc::c_int).cast_mut().cast(),
                ) != 0
                {
                    eprintln!(
                        "mink-jail-exec child: PROC_NO_NEW_PRIVS_CTL failed: {}",
                        std::io::Error::last_os_error()
                    );
                    libc::_exit(126);
                }
                if libc::chdir(c_chdir.as_ptr()) != 0 {
                    eprintln!(
                        "mink-jail-exec child: chdir({}) failed: {}",
                        chdir_canon.display(),
                        std::io::Error::last_os_error()
                    );
                    libc::_exit(126);
                }
                libc::execve(c_exe.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
                eprintln!(
                    "mink-jail-exec child: execve({}) failed: {}",
                    exe_canon.display(),
                    std::io::Error::last_os_error()
                );
                libc::_exit(127);
            }
        }

        // 6. Supervisor waits on child exit, parent death, or termination signals via kqueue.
        let exit_code = wait_supervisor(child_pid, parent_pid);

        // 7. Deterministic crash-safe teardown:
        //    jail_remove kills all remaining processes/grandchildren atomically,
        //    then rctl rules are removed, direct child is reaped, mounts are
        //    unmounted in reverse order, and the jail root is deleted.
        jail.remove();
        rctl.remove_all();
        let mut status: libc::c_int = 0;
        unsafe {
            libc::waitpid(child_pid, &mut status, 0);
        }
        let code = exit_code.unwrap_or_else(|| decode_wait_status(status));
        mounts.unmount_all();
        Ok(code)
    })();

    mounts.unmount_all();
    let _ = std::fs::remove_dir_all(&jail_root);
    result
}

fn wait_supervisor(child_pid: libc::pid_t, parent_pid: libc::pid_t) -> Option<i32> {
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return None;
    }
    let mut changes = vec![
        libc::kevent {
            ident: child_pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
            ext: [0; 4],
        },
        libc::kevent {
            ident: libc::SIGTERM as usize,
            filter: libc::EVFILT_SIGNAL,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
            ext: [0; 4],
        },
        libc::kevent {
            ident: libc::SIGINT as usize,
            filter: libc::EVFILT_SIGNAL,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
            ext: [0; 4],
        },
        libc::kevent {
            ident: libc::SIGHUP as usize,
            filter: libc::EVFILT_SIGNAL,
            flags: libc::EV_ADD | libc::EV_ENABLE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
            ext: [0; 4],
        },
    ];
    if parent_pid > 1 {
        changes.push(libc::kevent {
            ident: parent_pid as usize,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
            ext: [0; 4],
        });
    }
    let is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
    let mut out: libc::kevent = unsafe { std::mem::zeroed() };
    let mut registered = false;
    let result = loop {
        let changelist = if registered {
            std::ptr::null()
        } else {
            changes.as_ptr()
        };
        let nchanges = if registered {
            0
        } else {
            changes.len() as libc::c_int
        };
        let rc = unsafe { libc::kevent(kq, changelist, nchanges, &mut out, 1, std::ptr::null()) };
        registered = true;
        if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break None;
        }
        if rc == 0 {
            continue;
        }
        if out.filter == libc::EVFILT_PROC && out.ident as libc::pid_t == child_pid {
            break None; // reap exact child status
        }
        if out.filter == libc::EVFILT_SIGNAL {
            let sig = out.ident as libc::c_int;
            // Never tear down the jail on SIGINT: let the jailed process handle
            // graceful turn cancellation / JSONL flush. In non-TTY mode forward
            // SIGINT explicitly because the kernel did not broadcast it to a
            // foreground process group.
            if sig == libc::SIGINT {
                if !is_tty {
                    unsafe {
                        libc::kill(child_pid, libc::SIGINT);
                    }
                }
                continue;
            }
            break Some(128 + sig);
        }
        break Some(128 + libc::SIGTERM);
    };
    unsafe { libc::close(kq) };
    result
}

fn decode_wait_status(status: libc::c_int) -> i32 {
    if libc::WIFEXITED(status) {
        libc::WEXITSTATUS(status)
    } else if libc::WIFSIGNALED(status) {
        128 + libc::WTERMSIG(status)
    } else {
        1
    }
}

fn register_parent_death_sigterm() -> Result<libc::pid_t, String> {
    let expected = unsafe { libc::getppid() };
    let sig = libc::SIGTERM;
    let rc = unsafe {
        libc::procctl(
            libc::P_PID,
            0,
            PROC_PDEATHSIG_CTL,
            (&sig as *const libc::c_int).cast_mut().cast(),
        )
    };
    if rc != 0 {
        return Err(format!(
            "procctl(PROC_PDEATHSIG_CTL) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    let current = unsafe { libc::getppid() };
    if current != expected {
        return Err("parent exited while registering PROC_PDEATHSIG_CTL".into());
    }
    Ok(current)
}

fn resolve_target_identity(
    cli_uid: Option<u32>,
    cli_gid: Option<u32>,
) -> Result<TargetIdentity, String> {
    if let Ok(doas_user) = std::env::var("DOAS_USER")
        && !doas_user.is_empty()
    {
        let c_user = CString::new(doas_user.as_str()).map_err(|_| "invalid DOAS_USER")?;
        let pw = unsafe { libc::getpwnam(c_user.as_ptr()) };
        if pw.is_null() {
            return Err(format!("DOAS_USER '{doas_user}' not found in passwd"));
        }
        let pw_uid = unsafe { (*pw).pw_uid };
        let pw_gid = unsafe { (*pw).pw_gid };
        if pw_uid == 0 {
            return Err("refusing to run sandbox as root via DOAS_USER".into());
        }
        if let Some(req) = cli_uid
            && req != pw_uid
        {
            return Err(format!(
                "refusing --uid {req}: does not match DOAS_USER '{doas_user}' (uid {pw_uid})"
            ));
        }
        if let Some(req) = cli_gid
            && req != pw_gid
        {
            return Err(format!(
                "refusing --gid {req}: does not match DOAS_USER '{doas_user}' (gid {pw_gid})"
            ));
        }
        let mut groups = vec![0 as libc::gid_t; 64];
        let mut ngroups = groups.len() as libc::c_int;
        let rc = unsafe {
            libc::getgrouplist(c_user.as_ptr(), pw_gid, groups.as_mut_ptr(), &mut ngroups)
        };
        if rc >= 0 {
            groups.truncate(ngroups.max(0) as usize);
        } else {
            groups = vec![pw_gid];
        }
        return Ok(TargetIdentity {
            uid: pw_uid,
            gid: pw_gid,
            groups,
        });
    }

    // Direct root invocation (no DOAS_USER): only allowed if real uid is 0.
    let real_uid = unsafe { libc::getuid() };
    if real_uid != 0 {
        return Err("missing DOAS_USER for non-root invocation".into());
    }
    let uid = cli_uid.unwrap_or(0);
    let gid = cli_gid.unwrap_or(0);
    Ok(TargetIdentity {
        uid,
        gid,
        groups: vec![gid],
    })
}

fn load_env_file_and_unlink(
    path: Option<&Path>,
    id: &TargetIdentity,
) -> Result<Vec<CString>, String> {
    let mut entries: Vec<CString> = Vec::new();
    let mut saw_sandboxed = false;

    if let Some(path) = path {
        use std::os::unix::fs::OpenOptionsExt;
        // Open with O_NOFOLLOW | O_NONBLOCK first, then validate via fstat on
        // the open FD to eliminate the symlink-swap race between stat and open.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
            .map_err(|e| format!("open env file {} failed: {e}", path.display()))?;
        let meta = file
            .metadata()
            .map_err(|e| format!("fstat env file {} failed: {e}", path.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "env file {} must be a regular file",
                path.display()
            ));
        }
        if meta.uid() != id.uid && meta.uid() != 0 {
            return Err(format!(
                "env file {} owned by unexpected uid {}",
                path.display(),
                meta.uid()
            ));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(format!(
                "env file {} permissions too open ({:o})",
                path.display(),
                meta.mode() & 0o777
            ));
        }
        if meta.len() > MAX_ENV_FILE_BYTES {
            return Err(format!(
                "env file {} exceeds {MAX_ENV_FILE_BYTES} bytes",
                path.display()
            ));
        }
        let mut buf = Vec::new();
        file.take(MAX_ENV_FILE_BYTES + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("read env file {} failed: {e}", path.display()))?;
        if buf.len() as u64 > MAX_ENV_FILE_BYTES {
            return Err(format!(
                "env file {} exceeds {MAX_ENV_FILE_BYTES} bytes",
                path.display()
            ));
        }
        let _ = std::fs::remove_file(path);

        for chunk in buf.split(|&b| b == 0) {
            if chunk.is_empty() {
                continue;
            }
            if !chunk.contains(&b'=') {
                continue;
            }
            if chunk.starts_with(b"MINK_SANDBOXED=") {
                saw_sandboxed = true;
            }
            let c = CString::new(chunk).map_err(|_| "env entry contains NUL".to_string())?;
            entries.push(c);
        }
    } else {
        for (k, v) in std::env::vars_os() {
            let mut bytes = Vec::with_capacity(k.len() + 1 + v.len());
            bytes.extend_from_slice(k.as_bytes());
            bytes.push(b'=');
            bytes.extend_from_slice(v.as_bytes());
            if k == "MINK_SANDBOXED" {
                saw_sandboxed = true;
            }
            if let Ok(c) = CString::new(bytes) {
                entries.push(c);
            }
        }
    }

    if !saw_sandboxed {
        entries.push(c"MINK_SANDBOXED=1".to_owned());
    }
    let _ = CStr::from_bytes_with_nul;
    Ok(entries)
}

fn random_hex(num_bytes: usize) -> Result<String, String> {
    let mut buf = vec![0u8; num_bytes];
    let mut file =
        std::fs::File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    file.read_exact(&mut buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    let mut out = String::with_capacity(num_bytes * 2);
    for b in buf {
        out.push_str(&format!("{b:02x}"));
    }
    Ok(out)
}
