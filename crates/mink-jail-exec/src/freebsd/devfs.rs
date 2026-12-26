use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const DEVFS_MAGIC: u32 = 0xdb0a_087a;
const DRC_PATHPTRN: libc::c_int = 0x002;
const DRA_BACTS: libc::c_int = 0x001;
const DRB_HIDE: libc::c_int = 0x001;
const DRB_UNHIDE: libc::c_int = 0x002;
const DEVFS_MAXPTRNLEN: usize = 200;

// Empirically verified on FreeBSD 15.2-RELEASE amd64:
//   sizeof(struct devfs_rule) = 236
//   DEVFSIO_RAPPLY = 0x80ec4402
const DEVFSIO_RAPPLY: libc::c_ulong = 0x80ec_4402;

#[repr(C)]
struct DevfsRule {
    dr_magic: u32,
    dr_id: u32,
    dr_icond: libc::c_int,
    dr_dswflags: libc::c_int,
    dr_pathptrn: [libc::c_char; DEVFS_MAXPTRNLEN],
    dr_iacts: libc::c_int,
    dr_bacts: libc::c_int,
    dr_uid: libc::uid_t,
    dr_gid: libc::gid_t,
    dr_mode: libc::mode_t,
    dr_incset: u16,
}

const _: [(); 236] = [(); std::mem::size_of::<DevfsRule>()];

const UNHIDE_PATTERNS: &[&str] = &[
    "null", "zero", "random", "urandom", "fd", "fd/*", "stdin", "stdout", "stderr", "pts", "pts/*",
    "tty",
];

fn make_rule(pattern: Option<&str>, bacts: libc::c_int) -> Result<DevfsRule, String> {
    let mut rule = DevfsRule {
        dr_magic: DEVFS_MAGIC,
        dr_id: 0,
        dr_icond: 0,
        dr_dswflags: 0,
        dr_pathptrn: [0; DEVFS_MAXPTRNLEN],
        dr_iacts: DRA_BACTS,
        dr_bacts: bacts,
        dr_uid: 0,
        dr_gid: 0,
        dr_mode: 0,
        dr_incset: 0,
    };
    if let Some(pat) = pattern {
        let bytes = pat.as_bytes();
        if bytes.len() >= DEVFS_MAXPTRNLEN {
            return Err(format!("devfs pattern too long: {pat}"));
        }
        rule.dr_icond = DRC_PATHPTRN;
        for (dst, &src) in rule.dr_pathptrn.iter_mut().zip(bytes.iter()) {
            *dst = src as libc::c_char;
        }
    }
    Ok(rule)
}

/// Apply a minimal devfs visibility ruleset directly to the freshly mounted
/// `<jail_root>/dev` directory without mutating global host devfs rulesets.
pub fn apply_minimal_ruleset(dev_path: &Path) -> Result<(), String> {
    let cpath = CString::new(dev_path.as_os_str().as_bytes())
        .map_err(|_| "devfs path contains NUL byte".to_string())?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
    if fd < 0 {
        return Err(format!(
            "open({}) failed: {}",
            dev_path.display(),
            std::io::Error::last_os_error()
        ));
    }

    let result = (|| {
        // 1. Hide everything by default.
        let hide_all = make_rule(None, DRB_HIDE)?;
        if unsafe { libc::ioctl(fd, DEVFSIO_RAPPLY, &hide_all) } < 0 {
            return Err(format!(
                "DEVFSIO_RAPPLY(hide) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        // 2. Unhide only the minimal safe device nodes needed by CLI/TUI/shells.
        for pat in UNHIDE_PATTERNS {
            let unhide = make_rule(Some(pat), DRB_UNHIDE)?;
            if unsafe { libc::ioctl(fd, DEVFSIO_RAPPLY, &unhide) } < 0 {
                return Err(format!(
                    "DEVFSIO_RAPPLY(unhide {pat}) failed: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(())
    })();

    unsafe {
        libc::close(fd);
    }
    result
}
