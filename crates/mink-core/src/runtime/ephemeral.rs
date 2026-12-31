//! Managed private temporary directories for ephemeral sessions and local executors.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static TEMP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Process-exclusive temporary directory that removes itself on drop.
#[derive(Debug)]
pub(crate) struct ManagedTempDir {
    path: PathBuf,
}

impl ManagedTempDir {
    pub(crate) fn new(prefix: &str) -> Result<Self> {
        let base = std::env::temp_dir();
        std::fs::create_dir_all(&base)
            .with_context(|| format!("failed to prepare temp root {}", base.display()))?;
        let pid = std::process::id();
        let mut last_error = None;
        for _ in 0..64 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("{prefix}-{pid}-{nanos}-{seq}"));
            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    if let Err(error) =
                        crate::session::attachments::restrict_private_dir(&candidate)
                    {
                        let _ = std::fs::remove_dir_all(&candidate);
                        return Err(error).with_context(|| {
                            format!(
                                "failed to restrict ephemeral directory {}",
                                candidate.display()
                            )
                        });
                    }
                    return Ok(Self { path: candidate });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    last_error = Some(error);
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "failed to create ephemeral directory {}",
                            candidate.display()
                        )
                    });
                }
            }
        }
        Err(last_error
            .map(anyhow::Error::from)
            .unwrap_or_else(|| anyhow::anyhow!("failed to allocate unique temporary directory")))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ManagedTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
