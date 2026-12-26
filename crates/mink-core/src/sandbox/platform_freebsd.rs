//! FreeBSD sandbox backend backed by the minimal `mink-jail-exec` supervisor.

use crate::config::SandboxConfig;
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const DEFAULT_JAIL_EXEC_PATH: &str = "/usr/local/bin/mink-jail-exec";

fn doas_guidance(jail_exec_bin: &str) -> String {
    let user = std::env::var("USER").unwrap_or_else(|_| "<user>".to_string());
    format!("add to /usr/local/etc/doas.conf:\n  permit nopass {user} cmd {jail_exec_bin}")
}

fn resolve_jail_exec_bin() -> Result<String, String> {
    if let Ok(override_path) = std::env::var("MINK_JAIL_EXEC")
        && !override_path.trim().is_empty()
    {
        let p = Path::new(override_path.trim());
        if p.is_file() {
            return Ok(p.display().to_string());
        }
        return Err(format!(
            "MINK_JAIL_EXEC points to missing binary: {}",
            p.display()
        ));
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("mink-jail-exec");
            if candidate.is_file() {
                return Ok(candidate.display().to_string());
            }
        }
    }
    if Path::new(DEFAULT_JAIL_EXEC_PATH).is_file() {
        return Ok(DEFAULT_JAIL_EXEC_PATH.to_string());
    }
    Err(format!(
        "mink-jail-exec binary not found (install to {DEFAULT_JAIL_EXEC_PATH} or set MINK_JAIL_EXEC); {}",
        doas_guidance(DEFAULT_JAIL_EXEC_PATH)
    ))
}

fn verify_doas_authorized(jail_exec_bin: &str) -> Result<(), String> {
    let output = Command::new("doas")
        .args(["-n", jail_exec_bin, "--help"])
        .output()
        .map_err(|err| {
            format!(
                "doas not available ({err}); install doas and {}",
                doas_guidance(jail_exec_bin)
            )
        })?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    // `mink-jail-exec --help` prints usage and exits 1; `doas -n` auth failures
    // emit "doas: ..." before executing the binary.
    if stderr.contains("doas:") && !stderr.contains("mink-jail-exec:") {
        return Err(format!(
            "doas is not authorized for {jail_exec_bin} ({}); {}",
            stderr.trim(),
            doas_guidance(jail_exec_bin)
        ));
    }
    Ok(())
}

fn resolve_validated_mink_home(home: Option<&str>) -> Option<String> {
    let val = std::env::var("MINK_HOME")
        .ok()
        .or_else(|| home.map(|h| format!("{h}/.mink")))
        .unwrap_or_else(|| "/tmp/.mink".to_string());
    let trimmed = val.trim().trim_end_matches('/');
    let home_trimmed = home.map(|h| h.trim().trim_end_matches('/'));
    (!trimmed.is_empty() && home_trimmed != Some(trimmed)).then(|| {
        let _ = std::fs::create_dir_all(&val);
        val
    })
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

fn write_env_file(env_pairs: &[(OsString, OsString)]) -> Result<PathBuf, String> {
    let suffix = random_hex(4)?;
    let path = PathBuf::from(format!("/tmp/mje-{}-{suffix}", std::process::id()));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|e| format!("failed to create jail env file {}: {e}", path.display()))?;

    let mut saw_sandboxed = false;
    for (k, v) in env_pairs {
        if k == "MINK_SANDBOXED" {
            saw_sandboxed = true;
        }
        let kb = k.as_bytes();
        let vb = v.as_bytes();
        if kb.contains(&0) || kb.contains(&b'=') || vb.contains(&0) {
            continue;
        }
        file.write_all(kb)
            .and_then(|_| file.write_all(b"="))
            .and_then(|_| file.write_all(vb))
            .and_then(|_| file.write_all(b"\0"))
            .map_err(|e| format!("failed to write jail env file: {e}"))?;
    }
    if !saw_sandboxed {
        file.write_all(b"MINK_SANDBOXED=1\0")
            .map_err(|e| format!("failed to write MINK_SANDBOXED to jail env file: {e}"))?;
    }
    file.flush()
        .map_err(|e| format!("failed to flush jail env file: {e}"))?;
    Ok(path)
}

/// Build a `mink-jail-exec` command line rooted at the current directory.
pub fn try_jail(
    config: &SandboxConfig,
    exe: &Path,
    args: &[String],
    llm_bridge_dir: Option<&Path>,
    child_env: Option<&[(OsString, OsString)]>,
) -> Result<Vec<String>, String> {
    let cwd = std::env::current_dir()
        .map_err(|e| format!("cannot determine current working directory for jail: {e}"))?;
    try_jail_in_dir(
        config,
        exe,
        args,
        &cwd,
        None,
        true,
        llm_bridge_dir,
        child_env,
    )
}

/// Build a `mink-jail-exec` command line for a process in `cwd`.
#[allow(clippy::too_many_arguments)]
pub fn try_jail_in_dir(
    config: &SandboxConfig,
    exe: &Path,
    args: &[String],
    cwd: &Path,
    pass_fd: Option<i32>,
    allow_session_storage_writes: bool,
    llm_bridge_dir: Option<&Path>,
    child_env: Option<&[(OsString, OsString)]>,
) -> Result<Vec<String>, String> {
    let use_doas = unsafe { libc::geteuid() != 0 };
    if pass_fd.is_some() && use_doas {
        return Err(
            "FreeBSD per-child jail via doas cannot preserve inherited FDs (doas closes FDs > 2); enable session-level jail or run as root"
                .into(),
        );
    }
    let jail_exec_bin = resolve_jail_exec_bin()?;
    if use_doas {
        verify_doas_authorized(&jail_exec_bin)?;
    }

    let env_home = std::env::var("HOME").ok();
    let safe_home_subpaths: Vec<String> = if allow_session_storage_writes {
        env_home
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(|h| {
                let h = h.trim_end_matches('/');
                super::SAFE_HOME_SUBPATHS
                    .iter()
                    .map(|sub| format!("{h}/{sub}"))
                    .filter(|p| Path::new(p).exists())
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let mink_home = if allow_session_storage_writes {
        resolve_validated_mink_home(env_home.as_deref())
    } else {
        None
    };

    let env_file = if let Some(pairs) = child_env {
        Some(write_env_file(pairs)?)
    } else if use_doas {
        let current: Vec<(OsString, OsString)> = std::env::vars_os().collect();
        Some(write_env_file(&current)?)
    } else {
        None
    };

    Ok(super::jail_argv(
        config,
        &jail_exec_bin,
        use_doas,
        exe,
        args,
        cwd,
        &safe_home_subpaths,
        mink_home.as_deref(),
        env_file.as_deref(),
        llm_bridge_dir,
    ))
}
