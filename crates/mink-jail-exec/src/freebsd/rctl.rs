use std::ffi::CString;

unsafe extern "C" {
    fn rctl_add_rule(
        inbufp: *const libc::c_char,
        inbuflen: libc::size_t,
        outbufp: *mut libc::c_char,
        outbuflen: libc::size_t,
    ) -> libc::c_int;
    fn rctl_remove_rule(
        inbufp: *const libc::c_char,
        inbuflen: libc::size_t,
        outbufp: *mut libc::c_char,
        outbuflen: libc::size_t,
    ) -> libc::c_int;
}

pub struct RctlGuard {
    rules: Vec<CString>,
}

impl RctlGuard {
    pub fn apply(jail_name: &str, max_memory_mb: Option<u64>, max_pids: Option<u32>) -> Self {
        if !racct_enabled() {
            return Self { rules: Vec::new() };
        }
        let mut applied = Vec::new();
        if let Some(mb) = max_memory_mb.filter(|&v| v > 0) {
            let rule = format!("jail:{jail_name}:memoryuse:deny={mb}M");
            if add_rule(&rule) {
                applied.push(CString::new(rule).expect("no NUL in rctl rule"));
            }
        }
        if let Some(pids) = max_pids.filter(|&v| v > 0) {
            let rule = format!("jail:{jail_name}:maxproc:deny={pids}");
            if add_rule(&rule) {
                applied.push(CString::new(rule).expect("no NUL in rctl rule"));
            }
        }
        Self { rules: applied }
    }

    pub fn remove_all(&mut self) {
        for rule in self.rules.drain(..) {
            let bytes = rule.as_bytes_with_nul();
            unsafe {
                rctl_remove_rule(bytes.as_ptr().cast(), bytes.len(), std::ptr::null_mut(), 0);
            }
        }
    }
}

impl Drop for RctlGuard {
    fn drop(&mut self) {
        self.remove_all();
    }
}

fn racct_enabled() -> bool {
    let mut val: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    let ret = unsafe {
        libc::sysctlbyname(
            c"kern.racct.enable".as_ptr(),
            (&mut val as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    ret == 0 && val == 1
}

fn add_rule(rule: &str) -> bool {
    let Ok(c_rule) = CString::new(rule) else {
        return false;
    };
    let bytes = c_rule.as_bytes_with_nul();
    let ret = unsafe { rctl_add_rule(bytes.as_ptr().cast(), bytes.len(), std::ptr::null_mut(), 0) };
    if ret != 0 {
        eprintln!(
            "[mink-jail-exec] warning: rctl_add_rule({rule}) failed: {}",
            std::io::Error::last_os_error()
        );
        return false;
    }
    true
}
