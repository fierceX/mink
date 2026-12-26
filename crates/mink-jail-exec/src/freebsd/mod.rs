mod cli;
mod devfs;
mod jail;
mod mount;
mod rctl;

use std::ffi::{CStr, CString};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
        //    cannot bypass parent directory permissions via nullfs.
        let mut rw_dirs: Vec<PathBuf> = Vec::new();
        for p in &args.binds {
            let (canon, _) =
                mount::validate_user_accessible_path(p, id.uid, id.gid, &id.groups, true)?;
            rw_dirs.push(canon);
        }
        if let Some(bridge) = args.bridge_dir.as_deref() {
            let (canon, _) =
                mount::validate_user_accessible_path(bridge, id.uid, id.gid, &id.groups, true)?;
            rw_dirs.push(canon);
        }

        let mut ro_dirs: Vec<PathBuf> = Vec::new();
        let mut ro_files: Vec<PathBuf> = Vec::new();
        for p in &args.ro_binds {
            let (canon, is_file) =
                mount::validate_user_accessible_path(p, id.uid, id.gid, &id.groups, false)?;
            if is_file {
                ro_files.push(canon);
            } else {
                ro_dirs.push(canon);
            }
        }

        // Ensure executable parent dir is accessible inside jail.
        if let Some(exe_parent) = args.exe.parent() {
            let (canon, _) = mount::validate_user_accessible_path(
                exe_parent, id.uid, id.gid, &id.groups, false,
            )?;
            let covered_by_sys = SYSTEM_RO_DIRS
                .iter()
                .any(|s| canon.starts_with(Path::new(s)));
            if !covered_by_sys {
                ro_dirs.push(canon);
            }
        }

        let chdir = args.chdir.as_ref().expect("chdir validated in cli::parse");
        let (chdir_canon, _) =
            mount::validate_user_accessible_path(chdir, id.uid, id.gid, &id.groups, false)?;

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
                mount::copy_file_ro(src, &dst)?;
            }
        }

        // Mount tmpfs at /tmp BEFORE user binds so binds under /tmp stack cleanly.
        mounts.mount_tmpfs(&jail_root.join("tmp"))?;

        // Mount devfs and apply minimal ruleset.
        let dev_path = jail_root.join("dev");
        mounts.mount_devfs(&dev_path)?;
        devfs::apply_minimal_ruleset(&dev_path)?;

        // Ensure chdir target is covered.
        let chdir_covered = rw_dirs.iter().any(|w| chdir_canon.starts_with(w))
            || ro_dirs.iter().any(|r| chdir_canon.starts_with(r))
            || SYSTEM_RO_DIRS
                .iter()
                .any(|s| chdir_canon.starts_with(Path::new(s)));
        if !chdir_covered {
            ro_dirs.push(chdir_canon.clone());
        }

        // Sort & deduplicate RO dirs; skip any RO subtree beneath an RW dir.
        ro_dirs.sort();
        ro_dirs.dedup();
        rw_dirs.sort();
        rw_dirs.dedup();

        for dir in &ro_dirs {
            if rw_dirs.iter().any(|w| dir.starts_with(w)) {
                continue;
            }
            if SYSTEM_RO_DIRS.iter().any(|s| dir == Path::new(s)) {
                continue;
            }
            let dst = mount::jail_target_path(&jail_root, dir)?;
            mounts.mount_nullfs(dir, &dst, true)?;
        }
        for dir in &rw_dirs {
            let dst = mount::jail_target_path(&jail_root, dir)?;
            mounts.mount_nullfs(dir, &dst, false)?;
        }
        for file in &ro_files {
            if rw_dirs.iter().any(|w| file.starts_with(w)) {
                continue;
            }
            let dst = mount::jail_target_path(&jail_root, file)?;
            mount::copy_file_ro(file, &dst)?;
        }

        // 3. Create ephemeral jail & optional rctl limits.
        let mut jail = jail::JailHandle::create(&jail_name, &jail_root, args.allow_net)?;
        let mut rctl = rctl::RctlGuard::apply(&jail_name, args.max_memory_mb, args.max_pids);

        // 4. Prepare exec arguments.
        let c_exe = CString::new(args.exe.as_os_str().as_bytes())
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
                    args.exe.display(),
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
    let mut out: libc::kevent = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::kevent(
            kq,
            changes.as_ptr(),
            changes.len() as libc::c_int,
            &mut out,
            1,
            std::ptr::null(),
        )
    };
    unsafe { libc::close(kq) };
    if rc > 0 {
        if out.filter == libc::EVFILT_PROC && out.ident as libc::pid_t == child_pid {
            return None; // reap exact child status
        }
        if out.filter == libc::EVFILT_SIGNAL {
            return Some(128 + out.ident as i32);
        }
        return Some(128 + libc::SIGTERM);
    }
    None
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
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| format!("stat env file {} failed: {e}", path.display()))?;
        if !meta.is_file() || meta.file_type().is_symlink() {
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
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| format!("open env file {} failed: {e}", path.display()))?;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .map_err(|e| format!("read env file {} failed: {e}", path.display()))?;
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
