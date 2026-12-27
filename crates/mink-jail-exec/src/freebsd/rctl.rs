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

fn memoryuse_rule(jail_name: &str, mb: u64) -> String {
    // rctl_add_rule(2) 的内核解析器对字节类资源只接受原始字节数；
    // rctl(8) 的 M/G 等人类后缀是在用户态 expand_number(3) 展开的。
    format!(
        "jail:{jail_name}:memoryuse:deny={}",
        mb.saturating_mul(1024 * 1024)
    )
}

impl RctlGuard {
    pub fn apply(jail_name: &str, max_memory_mb: Option<u64>, max_pids: Option<u32>) -> Self {
        if !racct_enabled() {
            return Self { rules: Vec::new() };
        }
        let mut applied = Vec::new();
        if let Some(mb) = max_memory_mb.filter(|&v| v > 0) {
            let rule = memoryuse_rule(jail_name, mb);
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

#[cfg(test)]
mod tests {
    use super::memoryuse_rule;

    #[test]
    fn memoryuse_rule_converts_mb_to_raw_bytes() {
        assert_eq!(
            memoryuse_rule("jail-1", 64),
            "jail:jail-1:memoryuse:deny=67108864"
        );
        assert_eq!(
            memoryuse_rule("jail-1", u64::MAX),
            format!("jail:jail-1:memoryuse:deny={}", u64::MAX)
        );
    }
}
