use std::ffi::{CString, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};

const MNT_RDONLY: libc::c_int = 0x1;
const MNT_FORCE: libc::c_int = 0x80000;
const MNT_NOWAIT: libc::c_int = 2;

unsafe extern "C" {
    fn nmount(iov: *mut libc::iovec, niov: libc::c_uint, flags: libc::c_int) -> libc::c_int;
    fn unmount(dir: *const c_char, flags: libc::c_int) -> libc::c_int;
    fn getfsstat(buf: *mut libc::statfs, bufsize: libc::c_long, mode: libc::c_int) -> libc::c_int;
}

pub struct MountGuard {
    mounts: Vec<CString>,
}

impl MountGuard {
    pub fn new() -> Self {
        Self { mounts: Vec::new() }
    }

    pub fn mount_nullfs(&mut self, src: &Path, dst: &Path, read_only: bool) -> Result<(), String> {
        ensure_dir(dst)?;
        let c_fstype = c"nullfs";
        let c_fspath = path_to_cstr(dst)?;
        let c_target = path_to_cstr(src)?;
        let mut iov = vec![
            iov_cstr(c"fstype"),
            iov_cstr(c_fstype),
            iov_cstr(c"fspath"),
            iov_cstr(&c_fspath),
            iov_cstr(c"target"),
            iov_cstr(&c_target),
        ];
        if read_only {
            iov.push(iov_cstr(c"ro"));
            iov.push(iov_empty());
        }
        let flags = if read_only { MNT_RDONLY } else { 0 };
        if unsafe { nmount(iov.as_mut_ptr(), iov.len() as libc::c_uint, flags) } != 0 {
            return Err(format!(
                "nmount(nullfs {} -> {}, ro={read_only}) failed: {}",
                src.display(),
                dst.display(),
                std::io::Error::last_os_error()
            ));
        }
        self.mounts.push(c_fspath);
        Ok(())
    }

    pub fn mount_tmpfs(&mut self, dst: &Path) -> Result<(), String> {
        ensure_dir(dst)?;
        let c_fspath = path_to_cstr(dst)?;
        let mut iov = [
            iov_cstr(c"fstype"),
            iov_cstr(c"tmpfs"),
            iov_cstr(c"fspath"),
            iov_cstr(&c_fspath),
        ];
        if unsafe { nmount(iov.as_mut_ptr(), iov.len() as libc::c_uint, 0) } != 0 {
            return Err(format!(
                "nmount(tmpfs -> {}) failed: {}",
                dst.display(),
                std::io::Error::last_os_error()
            ));
        }
        self.mounts.push(c_fspath);
        Ok(())
    }

    pub fn mount_devfs(&mut self, dst: &Path) -> Result<(), String> {
        ensure_dir(dst)?;
        let c_fspath = path_to_cstr(dst)?;
        let mut iov = [
            iov_cstr(c"fstype"),
            iov_cstr(c"devfs"),
            iov_cstr(c"fspath"),
            iov_cstr(&c_fspath),
        ];
        if unsafe { nmount(iov.as_mut_ptr(), iov.len() as libc::c_uint, 0) } != 0 {
            return Err(format!(
                "nmount(devfs -> {}) failed: {}",
                dst.display(),
                std::io::Error::last_os_error()
            ));
        }
        self.mounts.push(c_fspath);
        Ok(())
    }

    pub fn unmount_all(&mut self) {
        while let Some(path) = self.mounts.pop() {
            unmount_one(&path);
        }
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        self.unmount_all();
    }
}

fn unmount_one(path: &CString) {
    if unsafe { unmount(path.as_ptr(), 0) } != 0 {
        unsafe {
            unmount(path.as_ptr(), MNT_FORCE);
        }
    }
}

fn ensure_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path)
        .map_err(|e| format!("create_dir_all({}) failed: {e}", path.display()))
}

pub fn copy_file_ro(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        ensure_dir(parent)?;
    }
    let bytes = std::fs::read(src).map_err(|e| format!("read({}) failed: {e}", src.display()))?;
    std::fs::write(dst, bytes).map_err(|e| format!("write({}) failed: {e}", dst.display()))?;
    let _ = std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o444));
    Ok(())
}

/// Map an absolute host path onto `<jail_root>/<relative>`. Rejects `..`.
pub fn jail_target_path(jail_root: &Path, host_abs: &Path) -> Result<PathBuf, String> {
    if !host_abs.is_absolute() {
        return Err(format!(
            "bind path must be absolute: {}",
            host_abs.display()
        ));
    }
    let mut out = jail_root.to_path_buf();
    for comp in host_abs.components() {
        match comp {
            Component::RootDir => {}
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "bind path must not contain '..': {}",
                    host_abs.display()
                ));
            }
            Component::Normal(part) => out.push(part),
            Component::Prefix(_) => {
                return Err(format!("invalid path prefix: {}", host_abs.display()));
            }
        }
    }
    Ok(out)
}

/// Ensure the root-owned `0700` base directory for ephemeral jails exists and
/// is not a symlink or owned by another user.
pub fn ensure_jail_base_dir(base: &Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    match std::fs::symlink_metadata(base) {
        Ok(meta) => {
            if !meta.is_dir() || meta.file_type().is_symlink() {
                return Err(format!(
                    "jail base {} must be a real directory",
                    base.display()
                ));
            }
            if meta.uid() != 0 {
                return Err(format!(
                    "jail base {} must be owned by root",
                    base.display()
                ));
            }
            let mode = meta.mode() & 0o777;
            if mode & 0o077 != 0 {
                std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| format!("chmod 0700 {} failed: {e}", base.display()))?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::DirBuilder::new()
            .mode(0o700)
            .create(base)
            .map_err(|err| format!("create {} failed: {err}", base.display())),
        Err(e) => Err(format!("stat {} failed: {e}", base.display())),
    }
}

/// Scan `<base>/j-<pid>-*` for dead owner PIDs and forcibly unmount/remove them.
pub fn cleanup_stale_jails(base: &Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let active_mounts = list_active_mounts();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(rest) = name_str.strip_prefix("j-") else {
            continue;
        };
        let Some((pid_str, _)) = rest.split_once('-') else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<libc::pid_t>() else {
            continue;
        };
        if pid <= 0 {
            continue;
        }
        let alive = unsafe {
            libc::kill(pid, 0) == 0
                || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
        };
        if alive {
            continue;
        }
        let dir = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if meta.uid() != 0 || !meta.is_dir() || meta.file_type().is_symlink() {
            continue;
        }
        let prefix = dir.to_string_lossy().into_owned();
        let mut to_unmount: Vec<String> = active_mounts
            .iter()
            .filter(|m| m.as_str() == prefix || m.starts_with(&format!("{prefix}/")))
            .cloned()
            .collect();
        to_unmount.sort_by_key(|m| std::cmp::Reverse(m.len()));
        for m in to_unmount {
            if let Ok(c) = CString::new(m) {
                unmount_one(&c);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn list_active_mounts() -> Vec<String> {
    let count = unsafe { getfsstat(std::ptr::null_mut(), 0, MNT_NOWAIT) };
    if count <= 0 {
        return Vec::new();
    }
    let cap = (count as usize).saturating_add(16);
    let mut buf: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; cap];
    let byte_len = (cap * std::mem::size_of::<libc::statfs>()) as libc::c_long;
    let got = unsafe { getfsstat(buf.as_mut_ptr(), byte_len, MNT_NOWAIT) };
    if got <= 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(got as usize);
    for entry in &buf[..got as usize] {
        let bytes = unsafe { std::ffi::CStr::from_ptr(entry.f_mntonname.as_ptr()).to_bytes() };
        if let Ok(s) = std::str::from_utf8(bytes) {
            out.push(s.to_owned());
        }
    }
    out
}

/// Validate that the target user (uid/gid/groups) can traverse and access `path`
/// without root bypassing directory permissions, then return its canonical path
/// and whether it is a regular file.
pub fn validate_user_accessible_path(
    path: &Path,
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: &[libc::gid_t],
    writable: bool,
) -> Result<(PathBuf, bool), String> {
    if !path.is_absolute() {
        return Err(format!("bind path must be absolute: {}", path.display()));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "bind path must not contain '..': {}",
            path.display()
        ));
    }
    // Temporarily switch effective credentials to the target user so kernel
    // path-walk checks cannot be bypassed by root privileges.
    let res = with_effective_creds(uid, gid, groups, || {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| format!("cannot resolve {} as target user: {e}", path.display()))?;
        if canonical == Path::new("/") {
            return Err("refusing to bind-mount '/'".to_string());
        }
        let meta = std::fs::symlink_metadata(&canonical)
            .map_err(|e| format!("stat {} failed: {e}", canonical.display()))?;
        let is_file = meta.is_file();
        if !meta.is_dir() && !is_file {
            return Err(format!(
                "unsupported bind target type (must be dir or regular file): {}",
                canonical.display()
            ));
        }
        let c = path_to_cstr(&canonical)?;
        let mode = if writable {
            libc::R_OK | libc::W_OK
        } else {
            libc::R_OK
        };
        if unsafe { libc::access(c.as_ptr(), mode) } != 0 {
            return Err(format!(
                "target user lacks access to {}: {}",
                canonical.display(),
                std::io::Error::last_os_error()
            ));
        }
        if writable && !meta.is_dir() {
            return Err(format!(
                "writable --bind target must be a directory: {}",
                canonical.display()
            ));
        }
        Ok((canonical, is_file))
    });
    res
}

pub fn with_effective_creds<T>(
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: &[libc::gid_t],
    f: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let saved_uid = unsafe { libc::geteuid() };
    let saved_gid = unsafe { libc::getegid() };
    let mut saved_groups: [libc::gid_t; 64] = [0; 64];
    let saved_ngroups =
        unsafe { libc::getgroups(saved_groups.len() as libc::c_int, saved_groups.as_mut_ptr()) };

    let mut drop_ok = true;
    if !groups.is_empty()
        && unsafe { libc::setgroups(groups.len() as libc::c_int, groups.as_ptr()) } != 0
    {
        drop_ok = false;
    }
    if drop_ok && unsafe { libc::setegid(gid) } != 0 {
        drop_ok = false;
    }
    if drop_ok && unsafe { libc::seteuid(uid) } != 0 {
        drop_ok = false;
    }
    if !drop_ok {
        let err = std::io::Error::last_os_error();
        unsafe {
            libc::seteuid(saved_uid);
            libc::setegid(saved_gid);
            if saved_ngroups >= 0 {
                libc::setgroups(saved_ngroups, saved_groups.as_ptr());
            }
        }
        return Err(format!("failed to drop effective credentials: {err}"));
    }

    let out = f();

    unsafe {
        libc::seteuid(saved_uid);
        libc::setegid(saved_gid);
        if saved_ngroups >= 0 {
            libc::setgroups(saved_ngroups, saved_groups.as_ptr());
        }
    }
    out
}

fn path_to_cstr(path: &Path) -> Result<CString, String> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| format!("path contains NUL byte: {}", path.display()))
}

fn iov_cstr(s: &std::ffi::CStr) -> libc::iovec {
    libc::iovec {
        iov_base: s.as_ptr() as *mut c_void,
        iov_len: s.to_bytes_with_nul().len(),
    }
}

fn iov_empty() -> libc::iovec {
    libc::iovec {
        iov_base: std::ptr::null_mut(),
        iov_len: 0,
    }
}
