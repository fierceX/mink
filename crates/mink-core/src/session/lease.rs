//! Advisory session ownership shared by every writable runtime and deletion.
use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

pub struct SessionLease {
    _file: File,
    pub(super) metadata: std::sync::Arc<tokio::sync::Mutex<()>>,
    _parent: Option<std::sync::Arc<SessionLease>>,
}
impl Drop for SessionLease {
    fn drop(&mut self) {
        // Explicit unlock releases the open file description lock even if a
        // concurrent fork/exec briefly inherited the descriptor before CLOEXEC.
        let _ = fs2::FileExt::unlock(&self._file);
    }
}
impl SessionLease {
    pub fn acquire_directory(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)?;
        Self::acquire(directory.join("session.lock"))
    }
    pub(crate) fn with_parent(mut self, parent: Option<std::sync::Arc<Self>>) -> Self {
        self._parent = parent;
        self
    }
    /// The stable lock inode must never be unlinked while a writer owns it.
    pub fn acquire(path: PathBuf) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("open session lock {}", path.display()))?;
        fs2::FileExt::try_lock_exclusive(&file).context("session is locked by another process")?;
        Ok(Self {
            _file: file,
            metadata: Default::default(),
            _parent: None,
        })
    }
}

/// External writes stop at closing. Already admitted work retains the actual
/// file lock, even if the runtime releases its own reference concurrently.
#[derive(Default, Clone)]
pub(crate) struct SessionWrites(std::sync::Arc<std::sync::Mutex<WriteState>>);
#[derive(Default)]
struct WriteState {
    lease: Option<std::sync::Arc<SessionLease>>,
    closing: bool,
    closed: bool,
}
impl std::fmt::Debug for SessionWrites {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionWrites").finish_non_exhaustive()
    }
}

impl SessionWrites {
    pub(crate) fn new(lease: Option<std::sync::Arc<SessionLease>>) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(WriteState {
            lease,
            ..Default::default()
        })))
    }
    pub(crate) fn admit(
        &self,
    ) -> Result<Option<std::sync::Arc<SessionLease>>, crate::runtime::RuntimeError> {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.closing {
            return Err(crate::runtime::RuntimeError::Closed);
        }
        Ok(state.lease.clone())
    }
    pub(crate) fn settlement(
        &self,
    ) -> Result<Option<std::sync::Arc<SessionLease>>, crate::runtime::RuntimeError> {
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err(crate::runtime::RuntimeError::Closed);
        }
        Ok(state.lease.clone())
    }
    pub(crate) fn begin_close(&self) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).closing = true;
    }
    pub(crate) fn release(&self) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.closing = true;
        state.closed = true;
        state.lease.take();
    }
}
