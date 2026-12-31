//! Session sidecar (`execution_target.json`) binding a cloud/control session
//! on Server A to a shared workspace on a remote peer (Server B).
//!
//! Kept free of `mink-peer` / HTTP dependencies so `mink-server` builds cleanly
//! even when the `peer` or `web-api` feature is disabled.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const EXECUTION_TARGET_FILE: &str = "execution_target.json";
pub const EXECUTION_TARGET_VERSION: u32 = 1;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PtcStrategy {
    /// Keep `RunCode` in the cloud runtime; route nested atomic tools to the remote peer.
    #[default]
    AtomicOnly,
    /// Offload `RunCode` directly to the remote peer's `LocalToolExecutor`.
    OffloadRunCode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTarget {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default = "default_mode")]
    pub mode: String,
    pub peer_id: String,
    #[serde(default)]
    pub peer_alias_snapshot: String,
    pub share_id: String,
    #[serde(default)]
    pub share_label_snapshot: String,
    #[serde(default)]
    pub remote_path_display: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    #[serde(default)]
    pub ptc_strategy: PtcStrategy,
}

fn default_version() -> u32 {
    EXECUTION_TARGET_VERSION
}

fn default_mode() -> String {
    "remote_peer".to_owned()
}

impl ExecutionTarget {
    pub fn effective_allow_shell(&self) -> bool {
        !self.read_only && self.allow_shell
    }

    pub fn summary(&self) -> ExecutionTargetSummary {
        ExecutionTargetSummary {
            mode: self.mode.clone(),
            peer_id: self.peer_id.clone(),
            peer_alias: if self.peer_alias_snapshot.is_empty() {
                self.peer_id.chars().take(8).collect()
            } else {
                self.peer_alias_snapshot.clone()
            },
            share_id: self.share_id.clone(),
            share_label: if self.share_label_snapshot.is_empty() {
                self.share_id.clone()
            } else {
                self.share_label_snapshot.clone()
            },
            remote_path: self.remote_path_display.clone(),
            read_only: self.read_only,
            allow_shell: self.effective_allow_shell(),
            ptc_strategy: self.ptc_strategy,
        }
    }
}

/// Public summary exposed in `SessionSummary` and session live state responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTargetSummary {
    pub mode: String,
    pub peer_id: String,
    pub peer_alias: String,
    pub share_id: String,
    pub share_label: String,
    pub remote_path: String,
    pub read_only: bool,
    pub allow_shell: bool,
    pub ptc_strategy: PtcStrategy,
}

/// Deterministic, non-existent managed virtual `cwd` used as the project key
/// anchor on Server A for remote execution sessions.
///
/// The directory is NEVER created on Server A's disk.
pub fn virtual_cwd(home: &Path, peer_id: &str, share_id: &str) -> Result<PathBuf> {
    let clean_peer = sanitize_segment(peer_id, 16)?;
    let clean_share = sanitize_segment(share_id, 64)?;
    let base = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
    Ok(base
        .join(".mink")
        .join("remote-targets")
        .join(clean_peer)
        .join(clean_share))
}

/// Deterministic `project_key` matching `mink_core::runtime::session::project_key`
/// for `(home, peer_id, share_id)`.
pub fn virtual_project_key(home: &Path, peer_id: &str, share_id: &str) -> Result<String> {
    let cwd = virtual_cwd(home, peer_id, share_id)?;
    Ok(mink::runtime::session::project_key(&cwd))
}

fn sanitize_segment(raw: &str, max_len: usize) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "empty execution target segment");
    let seg: String = trimmed.chars().take(max_len).collect();
    ensure!(
        !seg.is_empty()
            && seg
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
        "invalid execution target segment"
    );
    Ok(seg)
}

/// Atomically writes `<session_dir>/execution_target.json`.
pub fn write_execution_target(session_dir: &Path, target: &ExecutionTarget) -> Result<()> {
    let mut normalized = target.clone();
    normalized.version = EXECUTION_TARGET_VERSION;
    if normalized.mode.is_empty() {
        normalized.mode = default_mode();
    }
    if normalized.read_only {
        normalized.allow_shell = false;
    }
    let bytes = serde_json::to_vec_pretty(&normalized).context("serialize execution target")?;
    let path = session_dir.join(EXECUTION_TARGET_FILE);
    mink::runtime::atomic_replace(&path, &bytes)
        .with_context(|| format!("write {}", path.display()))
}

/// Reads `<session_dir>/execution_target.json` if present.
/// Returns `Ok(None)` when absent (ordinary local session).
pub fn read_execution_target(session_dir: &Path) -> Result<Option<ExecutionTarget>> {
    let path = session_dir.join(EXECUTION_TARGET_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut target: ExecutionTarget = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", path.display()))?;
            if target.read_only {
                target.allow_shell = false;
            }
            Ok(Some(target))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

/// Returns the `enabled_tools` override enforced for a remote execution share policy.
/// Returns `None` when full built-in tool access (including shell) is permitted so
/// optional build-gated tools like `PythonSandbox` / `RunCode` are resolved cleanly
/// against the host's compiled features.
pub fn allowed_remote_tools_override(read_only: bool, allow_shell: bool) -> Option<Vec<String>> {
    if read_only {
        Some(vec!["Read".into(), "Glob".into(), "Grep".into()])
    } else if !allow_shell {
        Some(vec![
            "Read".into(),
            "Write".into(),
            "Edit".into(),
            "Glob".into(),
            "Grep".into(),
        ])
    } else {
        None
    }
}

/// Checks whether a tool name is permitted under `(read_only, allow_shell)`.
pub fn is_remote_tool_permitted(tool_name: &str, read_only: bool, allow_shell: bool) -> bool {
    let effective_shell = !read_only && allow_shell;
    match tool_name {
        "Read" | "Glob" | "Grep" => true,
        "Write" | "Edit" => !read_only,
        "Bash" | "Python" | "PythonSandbox" | "RunCode" => effective_shell,
        _ => false,
    }
}
