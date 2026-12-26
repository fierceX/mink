use std::ffi::{CString, c_void};

const JAIL_CREATE: libc::c_int = 0x01;
const JAIL_SYS_DISABLE: libc::c_int = 0;
const JAIL_SYS_INHERIT: libc::c_int = 2;

unsafe extern "C" {
    fn jail_set(iov: *mut libc::iovec, niov: libc::c_uint, flags: libc::c_int) -> libc::c_int;
    fn jail_attach(jid: libc::c_int) -> libc::c_int;
    fn jail_remove(jid: libc::c_int) -> libc::c_int;
}

pub struct JailHandle {
    pub jid: libc::c_int,
    removed: bool,
}

impl JailHandle {
    pub fn create(name: &str, root: &std::path::Path, allow_net: bool) -> Result<Self, String> {
        let cname = CString::new(name).map_err(|_| "jail name contains NUL".to_string())?;
        let cpath = CString::new(std::os::unix::ffi::OsStrExt::as_bytes(root.as_os_str()))
            .map_err(|_| "jail path contains NUL".to_string())?;

        let mut persist: libc::c_int = 1;
        let mut enforce_statfs: libc::c_int = 2;
        let mut children_max: libc::c_int = 0;
        let mut zero: libc::c_int = 0;
        let mut ip_mode: libc::c_int = if allow_net {
            JAIL_SYS_INHERIT
        } else {
            JAIL_SYS_DISABLE
        };

        let k_name = c"name";
        let k_path = c"path";
        let k_persist = c"persist";
        let k_statfs = c"enforce_statfs";
        let k_children = c"children.max";
        let k_mount = c"allow.mount";
        let k_raw = c"allow.raw_sockets";
        let k_sysvipc = c"allow.sysvipc";
        let k_chflags = c"allow.chflags";
        let k_sock_af = c"allow.socket_af";
        let k_ip4 = c"ip4";
        let k_ip6 = c"ip6";
        let k_host = c"host.hostname";

        let mut iov = [
            iov_cstr(k_name),
            iov_cstr(&cname),
            iov_cstr(k_path),
            iov_cstr(&cpath),
            iov_cstr(k_host),
            iov_cstr(&cname),
            iov_cstr(k_persist),
            iov_val(&mut persist),
            iov_cstr(k_statfs),
            iov_val(&mut enforce_statfs),
            iov_cstr(k_children),
            iov_val(&mut children_max),
            iov_cstr(k_mount),
            iov_val(&mut zero),
            iov_cstr(k_raw),
            iov_val(&mut zero),
            iov_cstr(k_sysvipc),
            iov_val(&mut zero),
            iov_cstr(k_chflags),
            iov_val(&mut zero),
            iov_cstr(k_sock_af),
            iov_val(&mut zero),
            iov_cstr(k_ip4),
            iov_val(&mut ip_mode),
            iov_cstr(k_ip6),
            iov_val(&mut ip_mode),
        ];

        let jid = unsafe { jail_set(iov.as_mut_ptr(), iov.len() as libc::c_uint, JAIL_CREATE) };
        if jid < 0 {
            return Err(format!(
                "jail_set(JAIL_CREATE) failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(Self {
            jid,
            removed: false,
        })
    }

    pub fn attach(&self) -> Result<(), String> {
        if unsafe { jail_attach(self.jid) } != 0 {
            return Err(format!(
                "jail_attach({}) failed: {}",
                self.jid,
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    pub fn remove(&mut self) {
        if !self.removed {
            unsafe {
                jail_remove(self.jid);
            }
            self.removed = true;
        }
    }
}

impl Drop for JailHandle {
    fn drop(&mut self) {
        self.remove();
    }
}

fn iov_cstr(s: &std::ffi::CStr) -> libc::iovec {
    libc::iovec {
        iov_base: s.as_ptr() as *mut c_void,
        iov_len: s.to_bytes_with_nul().len(),
    }
}

fn iov_val<T>(v: &mut T) -> libc::iovec {
    libc::iovec {
        iov_base: (v as *mut T).cast::<c_void>(),
        iov_len: std::mem::size_of::<T>(),
    }
}
