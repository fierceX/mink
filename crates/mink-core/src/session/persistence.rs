//! Publish-phase fault handling for session state files.
//!
//! [`crate::session::atomic_file::atomic_replace_status`] can fail *after*
//! the rename: the new content is visible but the directory sync that would
//! confirm durability failed. Treating that as "nothing happened" and
//! retrying from the old in-memory state can diverge disk and memory across
//! restarts.
//!
//! [`publish_state`] is the shared decision point: verify the full intended
//! snapshot on disk, redo the durability step, and either resume normally or
//! latch the session so every later state mutation fails closed until the
//! session is restarted.

use crate::session::atomic_file::{PublishError, atomic_replace_status, sync_parent};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistenceFaultInfo {
    pub path: PathBuf,
    pub detail: String,
}

/// Session-level latch for unresolved publish/durability failures.
///
/// Cloning shares the latch; the runtime keeps one handle and state stores
/// (todo/plan) hold clones so a fault raised by any store is visible to the
/// execution layer.
#[derive(Clone, Default)]
pub struct PersistenceFault {
    pub(crate) writes: super::lease::SessionWrites,
    inner: Arc<Mutex<Option<PersistenceFaultInfo>>>,
}

impl PersistenceFault {
    pub fn info(&self) -> Option<PersistenceFaultInfo> {
        self.inner
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Fail closed if the session is already latched.
    pub fn check(&self) -> anyhow::Result<()> {
        match self.info() {
            Some(info) => Err(fault_error(&info.path, &info.detail)),
            None => Ok(()),
        }
    }

    /// Hold the runtime's file lease for one synchronous settlement step,
    /// including any directory sync. Intended for extension journal cleanup
    /// after a successful publication. Do not delegate work to another task.
    pub fn with_settlement<T>(
        &self,
        settle: impl FnOnce() -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let _lease = self.writes.settlement()?;
        self.check()?;
        settle()
    }

    /// Latch the session and return the fatal error to propagate.
    pub fn raise(&self, path: &Path, detail: impl Into<String>) -> anyhow::Error {
        let detail = detail.into();
        let mut slot = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = slot.as_ref() {
            // Keep the first fault: it is the root cause.
            return fault_error(&existing.path, &existing.detail);
        }
        let info = PersistenceFaultInfo {
            path: path.to_path_buf(),
            detail,
        };
        let error = fault_error(&info.path, &info.detail);
        *slot = Some(info);
        error
    }
}

fn fault_error(path: &Path, detail: &str) -> anyhow::Error {
    anyhow::Error::new(PersistenceFaultError {
        path: path.to_path_buf(),
        detail: detail.to_string(),
    })
}

/// Typed marker for a latched session. Callers classify it without parsing
/// the display text.
#[derive(Debug)]
pub struct PersistenceFaultError {
    pub path: PathBuf,
    pub detail: String,
}

impl std::fmt::Display for PersistenceFaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "session state persistence fault at {}: {}; restart the session before continuing",
            self.path.display(),
            self.detail
        )
    }
}

impl std::error::Error for PersistenceFaultError {}

/// Publish `content` at `path`, recovering from a published-but-unsynced
/// failure or latching the session when recovery is impossible.
pub fn publish_state(path: &Path, content: &[u8], fault: &PersistenceFault) -> anyhow::Result<()> {
    publish_state_with(
        path,
        content,
        fault,
        || atomic_replace_status(path, content),
        sync_parent,
    )
}

fn publish_state_with(
    path: &Path,
    content: &[u8],
    fault: &PersistenceFault,
    publish: impl FnOnce() -> Result<(), PublishError>,
    sync: impl FnOnce(&Path) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    // Authoritative publish entry: a latched session must not write new
    // state. Explicit recovery paths use the low-level `atomic_replace`
    // helpers instead of this entry point.
    let _lease = fault.writes.settlement()?;
    fault.check()?;
    match publish() {
        Ok(()) => Ok(()),
        // Nothing was published: the previous state is still authoritative
        // and the caller may report a normal failure.
        Err(PublishError::NotPublished(error)) => Err(error),
        Err(PublishError::PublishedButUnsynced(error)) => {
            // The bytes may be live: compare the full intended snapshot
            // (not just a revision) before deciding what state the session
            // is in.
            match std::fs::read(path) {
                Ok(on_disk) if on_disk == content => {}
                Ok(_) => {
                    return Err(fault.raise(
                        path,
                        format!(
                            "published content does not match the expected snapshot: {error:#}"
                        ),
                    ));
                }
                Err(read_error) => {
                    return Err(fault.raise(
                        path,
                        format!(
                            "cannot verify published content: {read_error}; original failure: {error:#}"
                        ),
                    ));
                }
            }
            // Content verified: redo the durability step. Only a confirmed
            // sync resumes normal execution; otherwise the session stays
            // faulted even though the bytes were correct.
            if let Err(sync_error) = sync(path) {
                return Err(fault.raise(
                    path,
                    format!(
                        "published content verified but re-sync failed: {sync_error:#}; original failure: {error:#}"
                    ),
                ));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "persistence_tests.rs"]
mod tests;
