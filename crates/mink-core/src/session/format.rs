//! Read the format headers before performing any writable recovery.
use super::{atomic_file, jsonl, plan, todo};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{io::BufReader, path::Path};

const MARKER: &str = "session-format.json";
pub(crate) const HEADERS: [(&str, u32); 3] = [
    (MARKER, 2),
    ("todos.json", todo::TODO_FILE_VERSION),
    ("plan-transaction.json", plan::JOURNAL_VERSION),
];

#[derive(Serialize, Deserialize)]
struct Header {
    version: u32,
    #[serde(default)]
    required_features: Vec<String>,
}

fn check_header(path: &Path, expected: u32, missing_ok: bool) -> Result<bool> {
    let file = match jsonl::open_regular_file_readonly(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(missing_ok),
        Err(e) => return Err(e.into()),
    };
    let header: Header = serde_json::from_reader(BufReader::new(file))?;
    Ok(header.version == expected && header.required_features.is_empty())
}

pub(crate) fn supported(dir: &Path, name: &str, version: u32) -> Result<bool> {
    check_header(&dir.join(name), version, name != MARKER)
}

pub(super) fn preflight(dir: &Path) -> Result<()> {
    let published = dir.join("session.json").try_exists()?;
    for (name, version) in HEADERS {
        let path = dir.join(name);
        ensure!(
            check_header(&path, version, name != MARKER || !published)
                .with_context(|| format!("invalid format header {}", path.display()))?,
            "unsupported version or required features in {}",
            path.display()
        );
    }
    Ok(())
}

pub(super) fn initialize(dir: &Path) -> Result<()> {
    let path = dir.join(MARKER);
    if !path.try_exists()? {
        let bytes = serde_json::to_vec(&Header {
            version: HEADERS[0].1,
            required_features: vec![],
        })?;
        if let Err(error) = atomic_file::atomic_replace(&path, &bytes) {
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
    }
    Ok(())
}

pub(crate) fn current(dir: &Path) -> Result<bool> {
    supported(dir, MARKER, HEADERS[0].1)
}
pub(crate) fn require_current(dir: &Path) -> Result<()> {
    ensure!(
        current(dir)?,
        "unsupported session format in {}: session-format.json v2 required; start a new session",
        dir.display()
    );
    Ok(())
}
