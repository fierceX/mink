use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRecord {
    pub id: String,
    pub tool: String,
    pub path: String,
    pub bytes: u64,
    pub created_at: String,
    pub description: String,
}

#[derive(Debug)]
pub struct ArtifactManager {
    writes: super::lease::SessionWrites,
    root: PathBuf,
    index_path: PathBuf,
    counter: AtomicU64,
    index_lock: Mutex<()>,
    tail_repaired: std::sync::atomic::AtomicBool,
}

impl ArtifactManager {
    pub fn new(root: PathBuf) -> Self {
        Self {
            writes: Default::default(),
            index_path: root.join("index.jsonl"),
            root,
            counter: AtomicU64::new(0),
            index_lock: Mutex::new(()),
            tail_repaired: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn with_writes(mut self, writes: super::lease::SessionWrites) -> Self {
        self.writes = writes;
        self
    }

    pub fn ensure(&self) -> Result<()> {
        let _lease = self.writes.settlement()?;
        self.ensure_index()
    }

    fn ensure_index(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root)?;
        if !self.index_path.exists() {
            // Never `File::create` here: concurrent writers may already have
            // appended a line, and create() truncates. Append-open both
            // creates and preserves existing content.
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.index_path)?;
        }
        self.repair_index_tail()?;
        if self.counter.load(Ordering::SeqCst) == 0 {
            let next = self.next_counter_from_index()?;
            let _ = self
                .counter
                .compare_exchange(0, next, Ordering::SeqCst, Ordering::SeqCst);
        }
        Ok(())
    }

    pub fn write_text(
        &self,
        tool: &str,
        description: &str,
        content: &str,
    ) -> Result<ArtifactRecord> {
        let _lease = self.writes.settlement()?;
        self.ensure_index()?;
        let (id, filename, mut file) = loop {
            let id = self.next_id(tool);
            let filename = format!("{id}.txt");
            let path = self.root.join(&filename);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
            {
                Ok(file) => break (id, filename, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let path = self.root.join(&filename);
        let result = (|| -> Result<ArtifactRecord> {
            file.write_all(content.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            crate::session::atomic_file::sync_parent(&path)?;
            let record = ArtifactRecord {
                id: id.clone(),
                tool: tool.to_string(),
                path: filename,
                bytes: content.len() as u64,
                created_at: crate::session::stats::chrono_now_rfc3339(),
                description: description.to_string(),
            };
            self.append_index(&record)?;
            Ok(record)
        })();
        if let Err(error) = result {
            // The body file was created with create_new. Remove it unless the
            // index write actually made the record durable (e.g. a full line
            // was appended but the final sync failed): in that case the index
            // legitimately references the body and it must be kept.
            drop(file);
            if self.get(&id).is_err() {
                let _ = std::fs::remove_file(&path);
            }
            return Err(error);
        }
        result
    }

    pub fn read_text(&self, id: &str) -> Result<String> {
        let record = self.get(id)?;
        self.read_record_text(&record)
    }

    pub fn read_text_prefix(&self, id: &str, max_bytes: usize) -> Result<(String, bool)> {
        let record = self.get(id)?;
        let path = self.resolve_record_path(&record)?;
        let file = std::fs::File::open(path)?;
        let mut bytes = Vec::with_capacity(max_bytes.saturating_add(1));
        file.take(max_bytes.saturating_add(1) as u64)
            .read_to_end(&mut bytes)?;
        let truncated = bytes.len() > max_bytes;
        bytes.truncate(max_bytes);
        while std::str::from_utf8(&bytes).is_err() {
            if bytes.pop().is_none() {
                break;
            }
        }
        // pop 循环保证退出时必为合法 UTF-8（含空串）。
        Ok((
            String::from_utf8(bytes).expect("bytes truncated to a char boundary"),
            truncated,
        ))
    }

    pub fn read_record_text(&self, record: &ArtifactRecord) -> Result<String> {
        let path = self.resolve_record_path(record)?;
        std::fs::read_to_string(path).map_err(Into::into)
    }

    fn resolve_record_path(&self, record: &ArtifactRecord) -> Result<PathBuf> {
        let rel = std::path::Path::new(&record.path);
        if record.path.is_empty()
            || rel
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            bail!("Error: invalid artifact relative path: {}", record.path);
        }
        Ok(self.root.join(rel))
    }

    pub fn get(&self, id: &str) -> Result<ArtifactRecord> {
        self.find(id)?
            .ok_or_else(|| anyhow::anyhow!("Error: artifact not found: {id}"))
    }

    pub(crate) fn indexed_ids(&self) -> Result<std::collections::HashSet<String>> {
        let mut lines = match crate::session::jsonl::JsonlLines::open(&self.index_path) {
            Ok(lines) => lines,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
            Err(e) => return Err(e.into()),
        };
        let mut ids = std::collections::HashSet::new();
        while let Some(line) = lines.next_line()? {
            if line.oversized {
                continue;
            }
            let Ok(text) = line.text() else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(record) = serde_json::from_str::<ArtifactRecord>(trimmed) {
                ids.insert(record.id);
            }
        }
        Ok(ids)
    }

    /// Distinguish a new artifact identity from damaged or unreadable metadata.
    pub(crate) fn find(&self, id: &str) -> Result<Option<ArtifactRecord>> {
        validate_id(id)?;
        let mut lines = match crate::session::jsonl::JsonlLines::open(&self.index_path) {
            Ok(lines) => lines,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut found = None;
        while let Some(line) = lines.next_line()? {
            if line.oversized {
                if !line.terminated {
                    break;
                }
                bail!(
                    "Error: artifact index line {} exceeds size limit",
                    line.number
                );
            }
            let text = match line.text() {
                Ok(text) => text.trim(),
                Err(_) if !line.terminated => break,
                Err(error) => return Err(error.into()),
            };
            if text.is_empty() {
                continue;
            }
            let record: ArtifactRecord = match serde_json::from_str(text) {
                Ok(record) => record,
                Err(_) if !line.terminated => break,
                Err(error) => return Err(error.into()),
            };
            if record.id == id {
                found = Some(record);
            }
        }
        Ok(found)
    }

    fn next_id(&self, tool: &str) -> String {
        let n = self.counter.fetch_add(1, Ordering::SeqCst);
        format!("{}-{n:04}", sanitize_tool_name(tool))
    }

    fn next_counter_from_index(&self) -> Result<u64> {
        let mut lines = crate::session::jsonl::JsonlLines::open(&self.index_path)?;
        let mut max = 0u64;
        while let Some(line) = lines.next_line()? {
            if line.oversized {
                continue;
            }
            let Ok(text) = line.text() else {
                continue;
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(record) = serde_json::from_str::<ArtifactRecord>(trimmed) else {
                continue;
            };
            if let Some(number) = record
                .id
                .rsplit_once('-')
                .and_then(|(_, suffix)| suffix.parse::<u64>().ok())
            {
                max = max.max(number);
            }
        }
        max.checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("artifact id counter exhausted"))
    }

    fn append_index(&self, record: &ArtifactRecord) -> Result<()> {
        let _guard = self
            .index_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let line = format!("{}\n", serde_json::to_string(record)?);
        crate::session::jsonl::append_line_checked(
            &self.index_path,
            line.as_bytes(),
            true,
            &self.tail_repaired,
        )
    }

    fn repair_index_tail(&self) -> Result<()> {
        // 与 conversation.jsonl / usage.jsonl 共用同一尾部修复策略。
        let _guard = self
            .index_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::session::jsonl::repair_unterminated_tail(&self.index_path)?;
        self.tail_repaired.store(true, Ordering::Release);
        Ok(())
    }
}

fn validate_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.contains('/')
        || id.contains('\\')
        || id.contains("..")
        || !id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        bail!("Error: invalid artifact id: {id}");
    }
    Ok(())
}

fn sanitize_tool_name(tool: &str) -> String {
    let mut out = String::new();
    for ch in tool.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if ch == '-' || ch == '_' {
            out.push(ch);
        }
    }
    if out.is_empty() {
        "artifact".to_string()
    } else {
        out
    }
}

pub fn artifact_id_from_url(input: &str) -> Option<&str> {
    input.strip_prefix("artifact://").and_then(|rest| {
        let id = rest.split_once(':').map_or(rest, |(id, _)| id);
        (!id.is_empty()).then_some(id)
    })
}

#[cfg(test)]
#[path = "artifacts_tests.rs"]
mod tests;
