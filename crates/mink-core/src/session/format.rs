//! Read the format headers before performing any writable recovery.
use super::{atomic_file, jsonl, plan, todo};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{io::BufReader, path::Path};

const MARKER: &str = "session-format.json";
pub(crate) const HEADERS: [(&str, u32); 3] = [
    (MARKER, 1),
    ("todos.json", todo::TODO_FILE_VERSION),
    ("plan-transaction.json", plan::JOURNAL_VERSION),
];

#[derive(Serialize, Deserialize)]
struct Header {
    version: u32,
    #[serde(default)]
    required_features: Vec<String>,
}

pub(crate) fn supported(path: &Path, expected: u32) -> Result<bool> {
    let file = match jsonl::open_regular_file_readonly(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.into()),
    };
    let header: Header = serde_json::from_reader(BufReader::new(file))?;
    Ok(header.version == expected && header.required_features.is_empty())
}

pub(super) fn preflight(dir: &Path) -> Result<()> {
    for (name, version) in HEADERS {
        let path = dir.join(name);
        ensure!(
            supported(&path, version)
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
        atomic_file::atomic_replace(&path, &bytes)?;
    }
    Ok(())
}
