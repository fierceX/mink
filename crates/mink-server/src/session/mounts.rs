//! Per-session dynamic workspace mounts (`<session_dir>/mounts.json`).
//!
//! Kept independent of `mink-peer` / `web-api` so `mink-server` compiles cleanly
//! under `--no-default-features` and `SessionSummary` can expose mount metadata
//! uniformly.

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MOUNTS_FILE: &str = "mounts.json";
pub const MOUNTS_VERSION: u32 = 1;
pub const MAX_SESSION_MOUNTS: usize = 8;

const MAX_MOUNT_ALIAS_CHARS: usize = 48;

static MOUNT_ID_SEQ: AtomicU64 = AtomicU64::new(1);

fn default_version() -> u32 {
    MOUNTS_VERSION
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMount {
    pub mount_id: String,
    pub alias: String,
    pub peer_id: String,
    #[serde(default)]
    pub peer_alias_snapshot: String,
    pub share_id: String,
    #[serde(default)]
    pub share_label_snapshot: String,
    #[serde(default)]
    pub remote_path_display: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    #[serde(default)]
    pub mounted_at: String,
}

impl SessionMount {
    pub fn effective_allow_shell(&self) -> bool {
        !self.read_only && self.allow_shell
    }

    pub fn summary(&self) -> SessionMountSummary {
        SessionMountSummary {
            mount_id: self.mount_id.clone(),
            alias: self.alias.clone(),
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
            os: self.os.clone(),
            arch: self.arch.clone(),
            read_only: self.read_only,
            allow_shell: self.effective_allow_shell(),
        }
    }
}

/// Public mount summary included in `SessionSummary` and session detail responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMountSummary {
    pub mount_id: String,
    pub alias: String,
    pub peer_id: String,
    pub peer_alias: String,
    pub share_id: String,
    pub share_label: String,
    pub remote_path: String,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub arch: String,
    pub read_only: bool,
    pub allow_shell: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMountTable {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub mounts: Vec<SessionMount>,
}

#[derive(Debug, Clone)]
pub struct UpsertMountInput {
    pub peer_id: String,
    pub peer_alias: String,
    pub share_id: String,
    pub share_label: String,
    pub remote_path: String,
    pub os: String,
    pub arch: String,
    pub read_only: bool,
    pub allow_shell: bool,
    pub alias: Option<String>,
}

/// Normalizes a candidate mount alias into `[A-Za-z0-9._-]{1,48}`, rejecting
/// empty results and the reserved keyword `"local"` (case-insensitive).
pub fn sanitize_mount_alias(raw: &str) -> Option<String> {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            out.push(ch);
            prev_dash = false;
        } else if (ch == '-' || ch.is_whitespace() || ch == '/' || ch == '\\')
            && !prev_dash
            && !out.is_empty()
        {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        return None;
    }
    let truncated: String = trimmed.chars().take(MAX_MOUNT_ALIAS_CHARS).collect();
    let final_alias = truncated.trim_matches(|c| c == '-' || c == '.');
    if final_alias.is_empty() || final_alias.eq_ignore_ascii_case("local") {
        return None;
    }
    Some(final_alias.to_owned())
}

fn new_mount_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let seq = MOUNT_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    let mixed = now
        .wrapping_mul(6364136223846793005)
        .wrapping_add(seq.wrapping_mul(1442695040888963407))
        ^ (pid << 17);
    format!("mnt_{:08x}", (mixed ^ (mixed >> 32)) as u32)
}

fn now_iso8601_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

impl SessionMountTable {
    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty()
    }

    pub fn summaries(&self) -> Vec<SessionMountSummary> {
        self.mounts.iter().map(SessionMount::summary).collect()
    }

    pub fn get_by_alias(&self, alias: &str) -> Option<&SessionMount> {
        self.mounts
            .iter()
            .find(|m| m.alias.eq_ignore_ascii_case(alias))
    }

    pub fn get_by_id(&self, mount_id: &str) -> Option<&SessionMount> {
        self.mounts.iter().find(|m| m.mount_id == mount_id)
    }

    /// Inserts a new mount or idempotently refreshes the policy snapshot for an
    /// existing `(peer_id, share_id)` pair.
    pub fn upsert(&mut self, input: UpsertMountInput) -> Result<SessionMount> {
        let effective_shell = !input.read_only && input.allow_shell;
        if let Some(pos) = self
            .mounts
            .iter()
            .position(|m| m.peer_id == input.peer_id && m.share_id == input.share_id)
        {
            if let Some(raw_alias) = input
                .alias
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let clean = sanitize_mount_alias(raw_alias)
                    .ok_or_else(|| anyhow::anyhow!("挂载别名无效或使用了保留名 local"))?;
                let taken = self
                    .mounts
                    .iter()
                    .enumerate()
                    .any(|(idx, m)| idx != pos && m.alias.eq_ignore_ascii_case(&clean));
                ensure!(!taken, "挂载别名 `{clean}` 已被占用");
                self.mounts[pos].alias = clean;
            }
            let m = &mut self.mounts[pos];
            m.peer_alias_snapshot = input.peer_alias;
            m.share_label_snapshot = input.share_label;
            m.remote_path_display = input.remote_path;
            m.os = input.os;
            m.arch = input.arch;
            m.read_only = input.read_only;
            m.allow_shell = effective_shell;
            return Ok(m.clone());
        }

        ensure!(
            self.mounts.len() < MAX_SESSION_MOUNTS,
            "单个会话最多挂载 {MAX_SESSION_MOUNTS} 个目录"
        );

        let alias = self.allocate_unique_alias(
            input.alias.as_deref(),
            &input.peer_alias,
            &input.share_label,
        )?;
        let mut mount_id = new_mount_id();
        while self.mounts.iter().any(|m| m.mount_id == mount_id) {
            mount_id = new_mount_id();
        }
        let mount = SessionMount {
            mount_id,
            alias,
            peer_id: input.peer_id,
            peer_alias_snapshot: input.peer_alias,
            share_id: input.share_id,
            share_label_snapshot: input.share_label,
            remote_path_display: input.remote_path,
            os: input.os,
            arch: input.arch,
            read_only: input.read_only,
            allow_shell: effective_shell,
            mounted_at: now_iso8601_utc(),
        };
        self.version = MOUNTS_VERSION;
        self.mounts.push(mount.clone());
        Ok(mount)
    }

    pub fn remove(&mut self, mount_id: &str) -> Option<SessionMount> {
        let pos = self.mounts.iter().position(|m| m.mount_id == mount_id)?;
        Some(self.mounts.remove(pos))
    }

    fn allocate_unique_alias(
        &self,
        explicit: Option<&str>,
        peer_alias: &str,
        share_label: &str,
    ) -> Result<String> {
        if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
            let clean = sanitize_mount_alias(raw)
                .ok_or_else(|| anyhow::anyhow!("挂载别名无效或使用了保留名 local"))?;
            if self
                .mounts
                .iter()
                .any(|m| m.alias.eq_ignore_ascii_case(&clean))
            {
                bail!("挂载别名 `{clean}` 已被占用");
            }
            return Ok(clean);
        }

        let base = sanitize_mount_alias(&format!("{peer_alias}-{share_label}"))
            .or_else(|| sanitize_mount_alias(share_label))
            .or_else(|| sanitize_mount_alias(peer_alias))
            .unwrap_or_else(|| "remote".to_owned());
        if !self
            .mounts
            .iter()
            .any(|m| m.alias.eq_ignore_ascii_case(&base))
        {
            return Ok(base);
        }
        for n in 2..=99 {
            let suffix = format!("-{n}");
            let max_base = MAX_MOUNT_ALIAS_CHARS.saturating_sub(suffix.len());
            let prefix: String = base.chars().take(max_base).collect();
            let candidate = format!("{}{suffix}", prefix.trim_end_matches('-'));
            if !self
                .mounts
                .iter()
                .any(|m| m.alias.eq_ignore_ascii_case(&candidate))
            {
                return Ok(candidate);
            }
        }
        bail!("无法生成唯一的挂载别名")
    }
}

/// Reads `<session_dir>/mounts.json`, returning an empty table when absent.
pub fn read_mounts(session_dir: &Path) -> Result<SessionMountTable> {
    let path = session_dir.join(MOUNTS_FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            let mut table: SessionMountTable = serde_json::from_slice(&bytes)
                .with_context(|| format!("parse {}", path.display()))?;
            for m in &mut table.mounts {
                if m.read_only {
                    m.allow_shell = false;
                }
            }
            Ok(table)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(SessionMountTable {
            version: MOUNTS_VERSION,
            mounts: Vec::new(),
        }),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

/// Atomically writes `<session_dir>/mounts.json`.
pub fn write_mounts(session_dir: &Path, table: &SessionMountTable) -> Result<()> {
    let mut normalized = table.clone();
    normalized.version = MOUNTS_VERSION;
    for m in &mut normalized.mounts {
        if m.read_only {
            m.allow_shell = false;
        }
    }
    let bytes = serde_json::to_vec_pretty(&normalized).context("serialize mounts.json")?;
    let path = session_dir.join(MOUNTS_FILE);
    mink::runtime::atomic_replace(&path, &bytes)
        .with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(peer_suffix: &str, share_id: &str, alias: Option<&str>) -> UpsertMountInput {
        UpsertMountInput {
            peer_id: format!("{peer_suffix:0>64}"),
            peer_alias: "MacBook Pro".into(),
            share_id: share_id.into(),
            share_label: "mink".into(),
            remote_path: "/Users/dev/mink".into(),
            os: "macos".into(),
            arch: "aarch64".into(),
            read_only: false,
            allow_shell: true,
            alias: alias.map(str::to_owned),
        }
    }

    #[test]
    fn alias_sanitization_and_reserved_local_are_enforced() {
        assert_eq!(sanitize_mount_alias("local"), None);
        assert_eq!(sanitize_mount_alias("LOCAL"), None);
        assert_eq!(sanitize_mount_alias("  ..--  "), None);
        assert_eq!(
            sanitize_mount_alias("  MacBook Pro / mink  "),
            Some("MacBook-Pro-mink".into())
        );
        let long = "a".repeat(80);
        assert_eq!(sanitize_mount_alias(&long).unwrap().len(), 48);
    }

    #[test]
    fn table_enforces_dedup_unique_aliases_cap_and_disk_roundtrip() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut table = read_mounts(dir.path())?;
        assert!(table.is_empty());

        let m1 = table.upsert(sample("1", "ws_1", None))?;
        assert_eq!(m1.alias, "MacBook-Pro-mink");
        // Alias lookup is case-insensitive, matching uniqueness checks.
        assert_eq!(
            table
                .get_by_alias("macbook-pro-mink")
                .map(|m| m.mount_id.as_str()),
            Some(m1.mount_id.as_str())
        );
        // Same (peer_id, share_id) refreshes idempotently without duplicating.
        let mut refresh = sample("1", "ws_1", None);
        refresh.read_only = true;
        refresh.allow_shell = true;
        let m1_again = table.upsert(refresh)?;
        assert_eq!(m1_again.mount_id, m1.mount_id);
        assert!(m1_again.read_only && !m1_again.allow_shell);
        assert_eq!(table.mounts.len(), 1);

        // Auto suffix on alias collision.
        let m2 = table.upsert(sample("2", "ws_2", None))?;
        assert_eq!(m2.alias, "MacBook-Pro-mink-2");

        // Explicit reserved alias or duplicate alias is rejected.
        assert!(table.upsert(sample("3", "ws_3", Some("local"))).is_err());
        assert!(
            table
                .upsert(sample("3", "ws_3", Some("macbook-pro-mink")))
                .is_err()
        );

        // Fill up to MAX_SESSION_MOUNTS = 8, then 9th fails.
        for i in 3..=MAX_SESSION_MOUNTS {
            table.upsert(sample(&i.to_string(), &format!("ws_{i}"), None))?;
        }
        assert_eq!(table.mounts.len(), MAX_SESSION_MOUNTS);
        assert!(table.upsert(sample("99", "ws_99", None)).is_err());

        write_mounts(dir.path(), &table)?;
        let reloaded = read_mounts(dir.path())?;
        assert_eq!(reloaded.mounts.len(), MAX_SESSION_MOUNTS);
        assert!(reloaded.get_by_id(&m1.mount_id).unwrap().read_only);
        assert!(!reloaded.get_by_id(&m1.mount_id).unwrap().allow_shell);
        Ok(())
    }
}
