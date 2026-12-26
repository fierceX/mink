use std::ffi::{CString, c_char, c_void};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

const MNT_RDONLY: libc::c_int = 0x1;
const MNT_FORCE: libc::c_int = 0x80000;
const MNT_NOWAIT: libc::c_int = 2;

pub const MAX_RO_FILE_BYTES: u64 = 4 * 1024 * 1024;

pub struct ValidatedDir {
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
}

pub struct ValidatedFile {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

pub enum ValidatedBind {
    Dir(ValidatedDir),
    File(ValidatedFile),
}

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

    /// Re-verify the validated directory identity `(dev, ino)` right before
    /// `nmount(2)` to narrow the symlink-swap window.
    pub fn mount_nullfs_checked(
        &mut self,
        dir: &ValidatedDir,
        dst: &Path,
        read_only: bool,
    ) -> Result<(), String> {
        let meta = std::fs::symlink_metadata(&dir.path)
            .map_err(|e| format!("lstat {} failed before mount: {e}", dir.path.display()))?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(format!(
                "refusing to mount changed path (not a real directory): {}",
                dir.path.display()
            ));
        }
        if meta.dev() != dir.dev || meta.ino() != dir.ino {
            return Err(format!(
                "refusing to mount replaced directory (dev/ino changed): {}",
                dir.path.display()
            ));
        }
        self.mount_nullfs(&dir.path, dst, read_only)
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

pub fn write_file_ro(dst: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        ensure_dir(parent)?;
    }
    std::fs::write(dst, bytes).map_err(|e| format!("write({}) failed: {e}", dst.display()))?;
    let _ = std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o444));
    Ok(())
}

/// Copy a hardcoded root-owned system file (such as `ld-elf.so.hints`) into
/// the jail using `O_NOFOLLOW | O_NONBLOCK` and `fstat` ownership verification.
pub fn copy_root_file_ro(src: &Path, dst: &Path) -> Result<(), String> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(src)
        .map_err(|e| format!("open({}) failed: {e}", src.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("fstat({}) failed: {e}", src.display()))?;
    if !meta.is_file() || meta.uid() != 0 {
        return Err(format!(
            "refusing to copy non-regular or non-root system file: {}",
            src.display()
        ));
    }
    if meta.len() > MAX_RO_FILE_BYTES {
        return Err(format!(
            "system file {} exceeds {MAX_RO_FILE_BYTES} bytes",
            src.display()
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RO_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read({}) failed: {e}", src.display()))?;
    if bytes.len() as u64 > MAX_RO_FILE_BYTES {
        return Err(format!(
            "system file {} exceeds {MAX_RO_FILE_BYTES} bytes",
            src.display()
        ));
    }
    write_file_ro(dst, &bytes)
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
    use std::os::unix::fs::DirBuilderExt;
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

/// Validate that the target user (uid/gid/groups) can traverse and execute
/// `path`, returning its canonical path.
pub fn validate_user_executable(
    path: &Path,
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: &[libc::gid_t],
) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!(
            "executable path must be absolute: {}",
            path.display()
        ));
    }
    with_effective_creds(uid, gid, groups, || {
        let canonical = std::fs::canonicalize(path).map_err(|e| {
            format!(
                "cannot resolve executable {} as target user: {e}",
                path.display()
            )
        })?;
        let meta = std::fs::symlink_metadata(&canonical)
            .map_err(|e| format!("stat executable {} failed: {e}", canonical.display()))?;
        if !meta.is_file() {
            return Err(format!(
                "executable is not a regular file: {}",
                canonical.display()
            ));
        }
        let c = path_to_cstr(&canonical)?;
        if unsafe { libc::access(c.as_ptr(), libc::X_OK) } != 0 {
            return Err(format!(
                "target user cannot execute {}: {}",
                canonical.display(),
                std::io::Error::last_os_error()
            ));
        }
        Ok(canonical)
    })
}

/// Validate that the target user (uid/gid/groups) can traverse and access `path`
/// without root bypassing directory permissions.
///
/// For regular files, bytes are read **inside** the dropped-privilege context
/// via `O_NOFOLLOW | O_NONBLOCK` + `fstat` so root never re-opens a user-supplied
/// path afterward (eliminating the symlink-swap TOCTOU window).
pub fn validate_user_accessible_path(
    path: &Path,
    uid: libc::uid_t,
    gid: libc::gid_t,
    groups: &[libc::gid_t],
    writable: bool,
) -> Result<ValidatedBind, String> {
    if !path.is_absolute() {
        return Err(format!("bind path must be absolute: {}", path.display()));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!(
            "bind path must not contain '..': {}",
            path.display()
        ));
    }
    with_effective_creds(uid, gid, groups, || {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| format!("cannot resolve {} as target user: {e}", path.display()))?;
        if canonical == Path::new("/") {
            return Err("refusing to bind-mount '/'".to_string());
        }
        let meta = std::fs::symlink_metadata(&canonical)
            .map_err(|e| format!("stat {} failed: {e}", canonical.display()))?;
        if meta.is_dir() {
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
            return Ok(ValidatedBind::Dir(ValidatedDir {
                path: canonical,
                dev: meta.dev(),
                ino: meta.ino(),
            }));
        }
        if meta.is_file() {
            if writable {
                return Err(format!(
                    "writable --bind target must be a directory: {}",
                    canonical.display()
                ));
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&canonical)
                .map_err(|e| format!("open {} as target user failed: {e}", canonical.display()))?;
            let fmeta = file
                .metadata()
                .map_err(|e| format!("fstat {} failed: {e}", canonical.display()))?;
            if !fmeta.is_file() {
                return Err(format!(
                    "unsupported bind target type (must be dir or regular file): {}",
                    canonical.display()
                ));
            }
            if fmeta.len() > MAX_RO_FILE_BYTES {
                return Err(format!(
                    "read-only bind file {} exceeds {MAX_RO_FILE_BYTES} bytes",
                    canonical.display()
                ));
            }
            let mut bytes = Vec::new();
            file.take(MAX_RO_FILE_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| format!("read {} as target user failed: {e}", canonical.display()))?;
            if bytes.len() as u64 > MAX_RO_FILE_BYTES {
                return Err(format!(
                    "read-only bind file {} exceeds {MAX_RO_FILE_BYTES} bytes",
                    canonical.display()
                ));
            }
            return Ok(ValidatedBind::File(ValidatedFile {
                path: canonical,
                bytes,
            }));
        }
        Err(format!(
            "unsupported bind target type (must be dir or regular file): {}",
            canonical.display()
        ))
    })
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
