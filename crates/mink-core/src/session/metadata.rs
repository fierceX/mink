use super::lease::SessionLease;
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::session::paths::{
    Paths, SessionLayout, canonical_project_path, paths_for_layout, session_base_dir,
};

// Only newly reserved collection entries can be unpublished. Never infer
// this from missing metadata alone: that can also mean a damaged session.
pub(crate) const INITIALIZING: &str = ".mink-initializing";

pub(crate) fn unpublished(dir: &Path) -> Result<bool> {
    if dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with(STAGING))
        && !dir.join("session.json").try_exists()?
        && !dir.join("conversation.jsonl").try_exists()?
    {
        return Ok(true);
    }
    let marker = match std::fs::symlink_metadata(dir.join(INITIALIZING)) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e.into()),
    };
    if !marker.is_file()
        || marker.len() != 0
        || (dir.join("session-format.json").try_exists()? && !super::format::current(dir)?)
    {
        return Ok(false);
    }
    match std::fs::symlink_metadata(dir.join("conversation.jsonl")) {
        Ok(file) if !file.is_file() || file.len() != 0 => return Ok(false),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    Ok(!dir.join("session.json").try_exists()?)
}

#[cfg(test)]
#[test]
fn provider_commit_distinguishes_rename_and_directory_sync() {
    let path = std::env::temp_dir().join(format!("mink-provider-publish-{}", std::process::id()));
    let (before, stage) = super::faults::inject(5, false, || publish_selection(&path, b"first"));
    assert_eq!(stage, Some("rename"));
    assert!(before.is_err());
    let (after, stage) = super::faults::inject(6, false, || publish_selection(&path, b"second"));
    assert_eq!(stage, Some("sync_parent"));
    assert_eq!(std::fs::read(&path).unwrap(), b"second");
    std::fs::remove_file(path).unwrap();
    assert!(!after.unwrap());
}

/// Return whether directory durability was confirmed.
pub(crate) fn publish_selection(path: &Path, bytes: &[u8]) -> Result<bool> {
    use super::atomic_file::{PublishError, atomic_replace_status};
    match atomic_replace_status(path, bytes) {
        Ok(()) => Ok(true),
        Err(PublishError::NotPublished(error)) => Err(error),
        // Once visible, a host rollback could send the next request to a
        // different provider from the one a concurrent reader observes.
        Err(PublishError::PublishedButUnsynced(_)) => Ok(false),
    }
}

/// One metadata boolean whose false default is omitted from disk.
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProviderSelection {
    pub version: u32,
    pub provider: String,
    pub revision: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SessionMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_selection: Option<ProviderSelection>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_prompt: Option<String>,
    /// Created without a display title (a workbench conversation whose first
    /// input has not arrived yet). The marker keeps a later runtime open from
    /// filling the title with the internal draft alias.
    #[serde(default, skip_serializing_if = "is_false")]
    pub untitled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Provenance of a session-backed sub-agent child. Absent for user sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent: Option<SubAgentMetadata>,
}

/// Durable provenance written once when a child session is created.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubAgentMetadata {
    pub version: u8,
    /// `sub_agent`, `replan`, or a custom origin tag.
    pub origin: String,
    /// `fresh` or `fork`.
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub depth: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_use_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_start_seq: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct SessionRecord {
    pub id: String,
    pub path: PathBuf,
    pub metadata: SessionMetadata,
    pub modified: SystemTime,
}

#[derive(Debug, Clone, Default)]
pub struct SessionSeed {
    pub alias: Option<String>,
    pub title: Option<String>,
    pub first_prompt: Option<String>,
    pub parent: Option<String>,
    pub subagent: Option<SubAgentMetadata>,
    /// The session is intentionally untitled until its first prompt arrives.
    pub untitled: bool,
}

/// Typed failure for session-reference resolution.
///
/// `None` is the normal "reference did not match any session" result.
/// Ambiguity is modeled explicitly so hosts such as mink-server can map it
/// to a conflict response without parsing human-readable strings.
#[derive(Debug)]
pub enum SessionReferenceError {
    Ambiguous(String),
    Other(anyhow::Error),
}

impl std::fmt::Display for SessionReferenceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ambiguous(message) => f.write_str(message),
            Self::Other(error) => write!(f, "{error:#}"),
        }
    }
}

impl std::error::Error for SessionReferenceError {}

impl From<anyhow::Error> for SessionReferenceError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

// Two dots cannot occur in a user alias. A crash before publication
// leaves only this private name, never an unmarked session directory.
const STAGING: &str = "..mink-reserve-";

#[cfg(any(target_vendor = "apple", target_os = "linux", target_os = "android"))]
fn publish_reservation(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    // SAFETY: both C strings remain live for the synchronous rename call.
    #[cfg(target_vendor = "apple")]
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            1u32,
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(target_os = "freebsd")]
type RenameAt2Fn = unsafe extern "C" fn(
    libc::c_int,
    *const libc::c_char,
    libc::c_int,
    *const libc::c_char,
    libc::c_uint,
) -> libc::c_int;

#[cfg(target_os = "freebsd")]
fn renameat2_symbol(name: &std::ffi::CStr) -> Option<RenameAt2Fn> {
    // Resolve dynamically so binaries still load on FreeBSD releases whose
    // libc predates the FBSD_1.9 renameat2 symbol.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    if symbol.is_null() {
        return None;
    }
    // SAFETY: `name` selects FreeBSD's renameat2 C ABI, and the symbol stays
    // valid for the process lifetime.
    Some(unsafe { std::mem::transmute::<*mut libc::c_void, RenameAt2Fn>(symbol) })
}

#[cfg(target_os = "freebsd")]
fn call_freebsd_renameat2(
    api: Option<RenameAt2Fn>,
    from: &std::ffi::CStr,
    to: &std::ffi::CStr,
) -> Result<()> {
    let Some(renameat2) = api else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "renameat2 is unavailable on this FreeBSD version",
        )
        .into());
    };
    // SAFETY: both C strings remain live for the synchronous rename call and
    // the function pointer was resolved from libc.
    let result = unsafe {
        renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOSYS) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "renameat2 is unavailable in this FreeBSD kernel",
            )
            .into());
        }
        return Err(error.into());
    }
    Ok(())
}

#[cfg(any(target_os = "freebsd", all(unix, test)))]
fn publish_reservation_locked(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let parent = to
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing session parent"))?;
    let lock_path = parent.join("..mink-publish.lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&lock_path)?;
    fs2::FileExt::lock_exclusive(&lock_file)?;
    match std::fs::symlink_metadata(to) {
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("session directory already exists: {}", to.display()),
        )
        .into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::fs::rename(from, to)?;
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(target_os = "freebsd")]
fn publish_reservation(from: &Path, to: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let from_c = std::ffi::CString::new(from.as_os_str().as_bytes())?;
    let to_c = std::ffi::CString::new(to.as_os_str().as_bytes())?;
    match call_freebsd_renameat2(renameat2_symbol(c"renameat2"), &from_c, &to_c) {
        Ok(()) => Ok(()),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::Unsupported) =>
        {
            // FreeBSD < 15.1 lacks renameat2(2); serialize existence check and
            // rename behind a parent-scoped exclusive lock file.
            publish_reservation_locked(from, to)
        }
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn publish_reservation(from: &Path, to: &Path) -> Result<()> {
    // Windows directory rename rejects an existing destination.
    Ok(std::fs::rename(from, to)?)
}

#[cfg(not(any(
    target_vendor = "apple",
    target_os = "linux",
    target_os = "android",
    target_os = "freebsd",
    windows
)))]
fn publish_reservation(_from: &Path, _to: &Path) -> Result<()> {
    bail!("exclusive directory rename unavailable for shared sessions")
}

pub(crate) fn reserve_session_directory(dir: &Path) -> Result<()> {
    let parent = dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing session parent"))?;
    std::fs::create_dir_all(parent)?;
    let staging = parent.join(format!(
        "{STAGING}{}-{}",
        std::process::id(),
        super::paths::chrono_session_id()
    ));
    std::fs::create_dir(&staging)?;
    let marker = staging.join(INITIALIZING);
    let result = (|| {
        std::fs::File::create_new(&marker)?.sync_all()?;
        super::atomic_file::sync_parent(&marker)?;
        publish_reservation(&staging, dir)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(marker);
        let _ = std::fs::remove_dir(staging);
    }
    result
}

pub async fn ensure_metadata(paths: &Paths, cwd: &Path, seed: SessionSeed) -> Result<()> {
    anyhow::ensure!(
        paths.metadata == paths.session_dir.join("session.json"),
        "metadata path does not match session directory"
    );
    let lease = Arc::new(SessionLease::acquire(
        paths.session_dir.join("session.lock"),
    )?);
    if paths.metadata.try_exists()? {
        super::format::require_current(&paths.session_dir)?;
    }
    super::format::preflight(&paths.session_dir)?;
    ensure_owned_metadata(paths, cwd, seed, lease).await
}

pub(crate) async fn ensure_owned_metadata(
    paths: &Paths,
    cwd: &Path,
    seed: SessionSeed,
    lease: Arc<SessionLease>,
) -> Result<()> {
    let serial = lease.metadata.clone().lock_owned().await;
    let now = crate::session::stats::chrono_now_rfc3339();
    let (mut metadata, created) = match read_metadata(&paths.metadata).await {
        Ok(Some(metadata)) => (metadata, false),
        Ok(None) => (new_metadata(paths, cwd, &now), true),
        Err(error) => {
            return Err(anyhow::anyhow!(
                "corrupt session metadata {}: {error}",
                paths.metadata.display()
            ));
        }
    };

    if metadata.id.is_empty() {
        metadata.id = paths.session_id.clone();
    }
    if metadata.cwd.is_empty() {
        metadata.cwd = cwd.display().to_string();
    }
    if metadata.alias.is_none() {
        metadata.alias = seed.alias;
    }
    if metadata.title.as_deref().is_none_or(str::is_empty) {
        if let Some(title) = seed.title {
            metadata.title = Some(title);
            metadata.untitled = false;
        } else if !metadata.untitled && !seed.untitled {
            metadata.title = metadata.alias.clone();
        }
    }
    if metadata.first_prompt.is_none() {
        metadata.first_prompt = seed.first_prompt;
    }
    if seed.untitled && metadata.first_prompt.is_none() && metadata.title.is_none() {
        metadata.untitled = true;
    }
    if metadata.parent.is_none() {
        metadata.parent = seed.parent;
    }
    if metadata.subagent.is_none() {
        metadata.subagent = seed.subagent;
    }
    if metadata.summary.is_none() {
        metadata.summary = read_summary_line(&paths.summary).await?;
    }
    metadata.updated_at = now;

    // A dropped caller cannot cancel spawn_blocking. Transfer both the
    // session lock and the in-process read/modify/write guard to the writer.
    let text = serde_json::to_string_pretty(&metadata)?;
    let path = paths.metadata.clone();
    let dir = paths.session_dir.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let _locks = (lease, serial);
        write_owned_metadata_files(&dir, &path, format!("{text}\n").as_bytes(), created)
    })
    .await?
}

pub(super) fn write_owned_metadata_files(
    dir: &Path,
    metadata_path: &Path,
    bytes: &[u8],
    created: bool,
) -> Result<()> {
    let format_existed = if created {
        let existed = dir.join("session-format.json").try_exists()?;
        super::format::initialize(dir)?;
        existed
    } else {
        true
    };
    if let Err(error) = super::atomic_file::atomic_replace(metadata_path, bytes) {
        if created {
            let _ = std::fs::remove_file(metadata_path);
            if !format_existed {
                let _ = std::fs::remove_file(dir.join("session-format.json"));
            }
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
pub async fn resolve_session_reference(
    home: &Path,
    cwd: &Path,
    reference: &str,
) -> Result<Option<String>> {
    resolve_session_reference_with_layout(home, cwd, reference, SessionLayout::ProjectScoped).await
}

#[cfg(test)]
pub async fn resolve_session_reference_with_layout(
    home: &Path,
    cwd: &Path,
    reference: &str,
    layout: SessionLayout,
) -> Result<Option<String>> {
    Ok(
        resolve_session_record_with_layout(home, cwd, reference, layout)
            .await?
            .map(|record| record.id),
    )
}

pub async fn resolve_session_record_with_layout(
    home: &Path,
    cwd: &Path,
    reference: &str,
    layout: SessionLayout,
) -> std::result::Result<Option<SessionRecord>, SessionReferenceError> {
    resolve_reference(home, cwd, reference, layout, false).await
}

pub(crate) async fn resolve_reference(
    home: &Path,
    cwd: &Path,
    reference: &str,
    layout: SessionLayout,
    read_only: bool,
) -> std::result::Result<Option<SessionRecord>, SessionReferenceError> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Ok(None);
    }
    let records = scan_sessions(home, cwd, layout, Some(reference), read_only).await?;
    if records.is_empty() {
        return Ok(None);
    }

    if let Some(record) = records.iter().find(|record| record.id == reference) {
        return Ok(Some(record.clone()));
    }
    let normalized_alias = sanitize_alias(reference);
    let alias_matches: Vec<_> = records
        .iter()
        .filter(|record| {
            record.metadata.alias.as_deref() == Some(reference)
                || normalized_alias
                    .as_deref()
                    .is_some_and(|alias| record.metadata.alias.as_deref() == Some(alias))
        })
        .collect();
    if alias_matches.len() == 1 {
        return Ok(Some(alias_matches[0].clone()));
    }
    if alias_matches.len() > 1 {
        return Err(SessionReferenceError::Ambiguous(format!(
            "session alias '{}' is ambiguous: {}",
            reference,
            alias_matches
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    let id_prefix_matches: Vec<_> = records
        .iter()
        .filter(|record| record.id.starts_with(reference))
        .collect();
    if id_prefix_matches.len() == 1 {
        return Ok(Some(id_prefix_matches[0].clone()));
    }
    if id_prefix_matches.len() > 1 {
        return Err(SessionReferenceError::Ambiguous(format!(
            "session id prefix '{}' is ambiguous: {}",
            reference,
            id_prefix_matches
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    let title_matches: Vec<_> = records
        .iter()
        .filter(|record| {
            record
                .metadata
                .title
                .as_deref()
                .is_some_and(|title| title.contains(reference))
        })
        .collect();
    if title_matches.len() == 1 {
        return Ok(Some(title_matches[0].clone()));
    }
    if title_matches.len() > 1 {
        return Err(SessionReferenceError::Ambiguous(format!(
            "session title '{}' is ambiguous: {}",
            reference,
            title_matches
                .iter()
                .map(|record| record.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    Ok(None)
}

#[cfg(test)]
pub async fn list_project_sessions(home: &Path, cwd: &Path) -> Result<Vec<SessionRecord>> {
    list_sessions_with_layout(home, cwd, SessionLayout::ProjectScoped).await
}

pub async fn list_sessions_with_layout(
    home: &Path,
    cwd: &Path,
    layout: SessionLayout,
) -> Result<Vec<SessionRecord>> {
    scan_sessions(home, cwd, layout, None, false).await
}

async fn scan_sessions(
    home: &Path,
    cwd: &Path,
    layout: SessionLayout,
    reference: Option<&str>,
    read_only: bool,
) -> Result<Vec<SessionRecord>> {
    if layout == SessionLayout::Isolated {
        if !home.exists() {
            return Ok(Vec::new());
        }
        let paths = paths_for_layout(home, cwd, "isolated", layout);
        if !read_only
            && paths.metadata.try_exists()?
            && !super::format::current(&paths.session_dir).unwrap_or(false)
        {
            if reference.is_some() {
                super::format::require_current(&paths.session_dir)?;
            }
            return Ok(Vec::new());
        }
        let metadata = match read_metadata(&paths.metadata).await {
            Ok(Some(metadata)) => metadata,
            Ok(None) if !session_dir_has_data(&paths.session_dir).await? => return Ok(Vec::new()),
            Ok(None) => {
                bail!(
                    "session metadata missing for existing session {}",
                    paths.metadata.display()
                )
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "corrupt session metadata {}: {error}",
                    paths.metadata.display()
                ));
            }
        };
        let id = if metadata.id.is_empty() {
            "isolated".to_string()
        } else {
            metadata.id.clone()
        };
        let modified = session_activity_mod_time(&paths.session_dir).await?;
        return Ok(vec![SessionRecord {
            id,
            path: paths.session_dir.clone(),
            metadata,
            modified,
        }]);
    }

    let dir = session_base_dir(home, cwd, layout);
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();

    let mut entries = tokio::fs::read_dir(&dir).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if !path.is_dir() || unpublished(&path)? {
            continue;
        }
        let id = entry.file_name().to_string_lossy().to_string();
        let session_paths = Paths::from_session_dir(&id, path.clone());
        if !read_only
            && session_paths.metadata.try_exists()?
            && !super::format::current(&path).unwrap_or(false)
        {
            // Do not silently reuse an old name in UseOrCreate. Only inspect
            // incompatible metadata when resolving an explicit reference.
            if let Some(name) = reference
                && (id == name
                    || read_metadata(&session_paths.metadata)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|m| {
                            m.id == name
                                || m.alias.as_ref().is_some_and(|a| {
                                    a == name || Some(a) == sanitize_alias(name).as_ref()
                                })
                        }))
            {
                super::format::require_current(&path)?;
            }
            continue;
        }
        let mut loaded = read_metadata(&session_paths.metadata).await;
        if matches!(loaded, Ok(None)) {
            if unpublished(&path)? {
                continue;
            }
            // Publication may have removed the marker since the first read.
            loaded = read_metadata(&session_paths.metadata).await;
        }
        let metadata = match loaded {
            Ok(Some(metadata)) => metadata,
            Ok(None) => {
                bail!(
                    "session metadata missing for existing session {}",
                    session_paths.metadata.display()
                )
            }
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "corrupt session metadata {}: {error}",
                    session_paths.metadata.display()
                ));
            }
        };
        if layout == SessionLayout::ProjectScoped
            && canonical_project_path(Path::new(&metadata.cwd)) != canonical_project_path(cwd)
        {
            continue;
        }
        let record_id = if metadata.id.is_empty() {
            id
        } else {
            metadata.id.clone()
        };
        let modified = session_activity_mod_time(&path).await?;
        records.push(SessionRecord {
            id: record_id,
            path,
            metadata,
            modified,
        });
    }
    let mut identities = std::collections::BTreeMap::<String, Vec<PathBuf>>::new();
    for record in &records {
        identities
            .entry(record.id.clone())
            .or_default()
            .push(record.path.clone());
        if let Some(alias) = &record.metadata.alias {
            identities
                .entry(format!("alias:{alias}"))
                .or_default()
                .push(record.path.clone());
        }
    }
    if let Some((identity, paths)) = identities.into_iter().find(|(_, paths)| paths.len() > 1) {
        bail!(
            "session identity '{identity}' is ambiguous across: {}",
            paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(records)
}

pub async fn session_dir_has_data(session_dir: &Path) -> Result<bool> {
    let mut entries = match tokio::fs::read_dir(session_dir).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        if name != std::ffi::OsStr::new("session.lock") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn new_metadata(paths: &Paths, cwd: &Path, now: &str) -> SessionMetadata {
    SessionMetadata {
        provider_selection: None,
        id: paths.session_id.clone(),
        alias: None,
        title: None,
        created_at: now.to_string(),
        updated_at: now.to_string(),
        cwd: cwd.display().to_string(),
        parent: None,
        first_prompt: None,
        untitled: false,
        summary: None,
        subagent: None,
    }
}

pub(crate) async fn read_metadata(path: &Path) -> Result<Option<SessionMetadata>> {
    match tokio::fs::read_to_string(path).await {
        Ok(text) if text.trim().is_empty() => Ok(None),
        Ok(text) => Ok(Some(serde_json::from_str(&text)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

async fn read_summary_line(path: &Path) -> Result<Option<String>> {
    let text = match tokio::fs::read_to_string(path).await {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToString::to_string))
}

async fn session_activity_mod_time(session_dir: &Path) -> Result<SystemTime> {
    let events = session_dir.join("events.jsonl");
    if let Ok(meta) = tokio::fs::metadata(&events).await {
        return Ok(meta.modified()?);
    }
    Ok(tokio::fs::metadata(session_dir).await?.modified()?)
}

pub fn sanitize_alias(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw == "."
        || raw == ".."
        || raw.contains('/')
        || raw.contains('\\')
        || raw.contains("..")
    {
        return None;
    }
    Some(
        raw.chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
                    ch
                } else {
                    '-'
                }
            })
            .collect::<String>()
            .trim_matches('-')
            .to_string(),
    )
    .filter(|alias| !alias.is_empty())
}

pub fn title_from_prompt(prompt: &str) -> Option<String> {
    let line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut title = String::new();
    for ch in line.chars().take(80) {
        title.push(ch);
    }
    Some(title)
}

#[cfg(test)]
#[path = "metadata_tests.rs"]
mod tests;
