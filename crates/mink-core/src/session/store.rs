use crate::protocol::ToolCallEvent;
use anyhow::Result;
use serde_json::{Value, json};
use std::path::PathBuf;
use tokio::sync::{Mutex, RwLock};

type CommitCallback = std::sync::Arc<dyn Fn(usize, Value) + Send + Sync>;
struct CommitObserver {
    callback: Option<CommitCallback>,
    sequence: usize,
}

/// ConversationStore provides async JSONL conversation persistence.
pub struct ConversationStore {
    pub(crate) provider: std::sync::OnceLock<String>,
    writes: super::lease::SessionWrites,
    path: PathBuf,
    /// Parsed active suffix. Complete history remains authoritative on disk.
    cache: RwLock<Option<CachedLines>>,
    write_lock: Mutex<()>,
    observer: std::sync::Mutex<Option<CommitObserver>>,
    address_tracker: std::sync::Mutex<Option<crate::session::projection::TurnAddressTracker>>,
    tail_repaired: std::sync::Arc<std::sync::atomic::AtomicBool>,
    fault: Option<super::persistence::PersistenceFault>,
}

#[derive(Debug, Clone)]
struct CachedLines {
    start: usize,
    sequence: usize,
    lines: Vec<Value>,
}

/// True when an assistant message has at least one non-blank text block.
fn assistant_has_text(message: &Value) -> bool {
    if message.get("role").and_then(Value::as_str) != Some("assistant") {
        return false;
    }
    match message.get("content") {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(content)) => content.iter().any(|block| {
            block.get("type").and_then(Value::as_str) == Some("text")
                && block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
        }),
        _ => false,
    }
}

impl ConversationStore {
    pub(crate) fn with_writes(mut self, writes: super::lease::SessionWrites) -> Self {
        self.writes = writes;
        self
    }
    pub(crate) fn with_fault(mut self, fault: super::persistence::PersistenceFault) -> Self {
        self.fault = Some(fault);
        self
    }
    pub fn new(path: PathBuf) -> Self {
        Self {
            provider: Default::default(),
            path,
            cache: RwLock::new(None),
            writes: Default::default(),
            write_lock: Mutex::new(()),
            observer: std::sync::Mutex::new(None),
            address_tracker: std::sync::Mutex::new(None),
            tail_repaired: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            fault: None,
        }
    }

    pub(crate) async fn observe_commits(&self, callback: CommitCallback) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        if let Some(observer) = self
            .observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            observer.callback = Some(callback);
            return Ok(());
        }
        // Standalone stores may install a callback without runtime boot.
        let path = self.path.clone();
        let lease = self.writes.settlement()?;
        let sequence = tokio::task::spawn_blocking(move || -> Result<_> {
            let _lease = lease;
            let sequence = count_sequence_positions_from_disk(&path)?;
            super::jsonl::repair_unterminated_tail(&path)?;
            Ok(sequence)
        })
        .await??;
        self.tail_repaired
            .store(true, std::sync::atomic::Ordering::Release);
        *self.observer.lock().unwrap_or_else(|e| e.into_inner()) = Some(CommitObserver {
            callback: Some(callback),
            sequence,
        });
        Ok(())
    }
    pub async fn ensure(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        // Open with create + append (never `File::create` / O_TRUNC) so
        // concurrent callers can never truncate an existing conversation log.
        tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .await?;
        Ok(())
    }

    pub(crate) async fn sync(&self) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || std::fs::File::open(path)?.sync_all()).await??;
        Ok(())
    }
    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    pub async fn add_user(&self, content: &str) -> Result<()> {
        self.append_line(&json!({"role":"user","content":content}))
            .await
    }

    /// Append an engine-injected user-role message (todo reminders, signal
    /// recovery guidance, ...). The `internal` flag lets compaction and other
    /// consumers distinguish runtime injections from real user constraints
    /// without maintaining a string-prefix denylist.
    pub async fn add_runtime_user(&self, content: &str) -> Result<()> {
        self.append_line(&json!({"role":"user","content":content,"internal":true}))
            .await
    }
    pub async fn add_assistant(
        &self,
        text: &str,
        thinking: &str,
        calls: &[ToolCallEvent],
    ) -> Result<()> {
        self.add_assistant_with_web(text, thinking, calls, None)
            .await
    }

    pub(crate) async fn add_assistant_with_web(
        &self,
        text: &str,
        thinking: &str,
        calls: &[ToolCallEvent],
        web: Option<&crate::llm::deepseek_web::DeepSeekWebResponse>,
    ) -> Result<()> {
        let mut content = Vec::new();
        content.push(json!({"type":"thinking","thinking":thinking}));
        if let Some(web) = web {
            content.push(web.public_block());
        }
        content.push(json!({"type":"text","text":text}));
        for c in calls {
            content.push(json!({"type":"tool_use","id":c.id,"name":c.name,"input":c.input_json}));
        }
        let mut message = json!({"role":"assistant","content":content});
        if let Some(web) = web
            && let Some(calls) = &web.calls
        {
            message["_mink"][crate::llm::deepseek_web::PRIVATE_FIELD] =
                json!({"calls": calls, "reasoning_content": web.reasoning});
            if let Some(name) = self.provider.get() {
                message["_mink"][crate::llm::deepseek_web::PRIVATE_FIELD]["provider"] = json!(name);
            }
        }
        self.append_line(&message).await
    }

    pub async fn add_tool_results(
        &self,
        results: &[crate::tools::runner::ToolExecution],
    ) -> Result<()> {
        self.append_line(&Self::tool_results_message(results)).await
    }

    pub(crate) fn tool_results_message(results: &[crate::tools::runner::ToolExecution]) -> Value {
        let content: Vec<Value> = results
            .iter()
            .flat_map(|r| {
                let conv = if r.conv_content.is_empty() {
                    &r.content
                } else {
                    &r.conv_content
                };
                let mut blocks =
                    vec![json!({"type":"tool_result","tool_use_id":r.tool_use_id,"content":conv})];
                let mut metadata = r.state_metadata.clone().unwrap_or_else(|| json!({}));
                metadata["status"] =
                    serde_json::to_value(r.status).expect("serializable tool status");
                metadata["tool_name"] = r.tool_name.clone().into();
                metadata["result_kind"] =
                    serde_json::to_value(r.result_kind).expect("serializable result kind");
                metadata["exit_code"] = r.exit_code.into();
                metadata["presentation"] =
                    serde_json::to_value(&r.presentation).expect("serializable presentation");
                metadata["artifacts"] =
                    serde_json::to_value(&r.artifacts).expect("serializable artifacts");
                blocks[0]["_mink"] = metadata;
                // Image capture: append an interleaved label + attachment
                // block so the model can associate each image with its call
                // (v7 §8.1). The block carries budget metadata but never a
                // path.
                for (idx, image) in std::iter::once(&r.image_attachment)
                    .flatten()
                    .chain(r.extra_image_attachments.iter())
                    .enumerate()
                {
                    if !image.name.is_empty() {
                        let label = if r.extra_image_attachments.is_empty() && idx == 0 {
                            format!("Image for {}: {}", r.tool_use_id, image.name)
                        } else {
                            format!("Image #{} for {}: {}", idx + 1, r.tool_use_id, image.name)
                        };
                        blocks.push(json!({
                            "type": "text",
                            "text": label,
                        }));
                    }
                    blocks.push(json!({
                        "type": "tool_attachment",
                        "tool_use_id": r.tool_use_id,
                        "url": format!("image://{}", image.image_id),
                        "format": image.format,
                        "width": image.width,
                        "height": image.height,
                        "bytes": image.bytes,
                    }));
                }
                blocks
            })
            .collect();
        json!({"role":"user","content":content})
    }

    pub(crate) async fn append_runtime_message(&self, message: Value) -> Result<()> {
        self.append_line(&message).await
    }

    /// Append and fsync an engine-owned state transition before its external
    /// transaction journal is cleared. This is intentionally reserved for
    /// cross-file commits; ordinary high-frequency conversation appends keep
    /// the existing flush-only behavior.
    pub(crate) async fn append_runtime_message_durable(&self, message: Value) -> Result<()> {
        self.append_line_with_sync(&message, true).await
    }

    pub async fn lines(&self) -> Result<Vec<Value>> {
        self.lines_from(0).await
    }

    /// Current conversation sequence. Runtime sessions install an observer
    /// during recovery, so sequence-only consumers avoid
    /// reparsing the complete append-only history after compaction.
    pub async fn committed_len(&self) -> Result<usize> {
        if let Some(sequence) = self
            .observer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|observer| observer.sequence)
        {
            return Ok(sequence);
        }
        {
            let cache = self.cache.read().await;
            if let Some(cache) = cache.as_ref() {
                return Ok(cache.sequence);
            }
        }

        let _guard = self.write_lock.lock().await;
        if let Some(sequence) = self
            .observer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|observer| observer.sequence)
        {
            return Ok(sequence);
        }
        {
            let cache = self.cache.read().await;
            if let Some(cache) = cache.as_ref() {
                return Ok(cache.sequence);
            }
        }
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || count_sequence_positions_from_disk(&path)).await?
    }

    pub async fn lines_from(&self, start: usize) -> Result<Vec<Value>> {
        {
            let cache = self.cache.read().await;
            if let Some(cache) = cache.as_ref()
                && start >= cache.start
            {
                let offset = start - cache.start;
                if offset <= cache.lines.len() {
                    return Ok(cache.lines[offset..].to_vec());
                }
            }
        }

        let _guard = self.write_lock.lock().await;
        {
            let cache = self.cache.read().await;
            if let Some(cache) = cache.as_ref()
                && start >= cache.start
            {
                let offset = start - cache.start;
                if offset <= cache.lines.len() {
                    return Ok(cache.lines[offset..].to_vec());
                }
            }
        }

        let (lines, sequence) = self.read_lines_from_disk(start).await?;
        let mut cache = self.cache.write().await;
        if cache.is_none() || cache.as_ref().is_some_and(|cached| start >= cached.start) {
            *cache = Some(CachedLines {
                start,
                sequence,
                lines: lines.clone(),
            });
        }
        Ok(lines)
    }

    pub async fn prune_cache_before(&self, start: usize) {
        let mut cache = self.cache.write().await;
        let Some(cache) = cache.as_mut() else {
            return;
        };
        if start <= cache.start {
            return;
        }
        let remove = (start - cache.start).min(cache.lines.len());
        cache.lines.drain(..remove);
        cache.start = start;
    }

    /// Last assistant message that actually contains a non-blank text block.
    /// This is the result-contract query: an empty final assistant must not
    /// hide an earlier answer.
    pub async fn last_assistant_message_with_text(&self) -> Result<Option<Value>> {
        {
            let cache = self.cache.read().await;
            if let Some(cache) = cache.as_ref()
                && let Some(message) = cache
                    .lines
                    .iter()
                    .rev()
                    .find(|message| assistant_has_text(message))
            {
                return Ok(Some(message.clone()));
            }
        }
        let _guard = self.write_lock.lock().await;
        self.read_last_assistant_with_text_from_disk().await
    }

    #[cfg(test)]
    pub async fn lines_lossy_with_warnings<F>(&self, mut warn: F) -> Result<Vec<Value>>
    where
        F: FnMut(String),
    {
        let data = tokio::fs::read_to_string(&self.path).await?;
        Ok(crate::session::jsonl::parse_lossy_lines(
            &self.path, &data, &mut warn,
        ))
    }

    async fn read_lines_from_disk(&self, start: usize) -> Result<(Vec<Value>, usize)> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let mut lines = Vec::new();
            let mut count = 0;
            let sequence = super::jsonl::scan_history(&path, |_, msg| {
                if count >= start {
                    lines.push(msg)
                }
                count += 1;
                Ok(())
            })?;
            anyhow::ensure!(
                start <= count,
                "conversation start index {start} exceeds history length {count}"
            );
            Ok((lines, sequence))
        })
        .await?
    }

    async fn read_last_assistant_with_text_from_disk(&self) -> Result<Option<Value>> {
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let mut latest = None;
            super::jsonl::scan_history(&path, |_, msg| {
                if assistant_has_text(&msg) {
                    latest = Some(msg)
                }
                Ok(())
            })?;
            Ok(latest)
        })
        .await?
    }

    async fn append_line(&self, value: &Value) -> Result<()> {
        self.append_line_with_sync(value, false).await
    }

    async fn append_line_with_sync(&self, value: &Value, sync: bool) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        if let Some(fault) = &self.fault {
            fault.check()?;
        }
        let needs_init = self
            .address_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
        if needs_init {
            let path = self.path.clone();
            let loaded = tokio::task::spawn_blocking(move || load_address_tracker_from_disk(&path))
                .await??;
            *self
                .address_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(loaded);
        }
        anyhow::ensure!(
            value.is_object() && value.get("_mink").is_none_or(Value::is_object),
            "invalid message metadata"
        );
        let mut stamped = value.clone();
        let mut pending_tracker = None;
        {
            let mut tracker = self
                .address_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(tracker) = tracker.as_mut() {
                // Stamp a clone and publish it only after the append succeeds.
                // Advancing the shared tracker first would leave the in-memory
                // addressing state ahead of the durable log when the write
                // fails (disk full, permission or transient I/O error), so the
                // next append would skip a step number or mispair a
                // `tool_use_id` against what a restart re-reads from disk.
                let mut candidate = tracker.clone();
                candidate.stamp_message(&mut stamped);
                pending_tracker = Some(candidate);
            }
        }
        let mut line = serde_json::to_vec(&stamped)?;
        line.push(b'\n');
        let path = self.path.clone();
        let tail_repaired = self.tail_repaired.clone();
        let lease = self.writes.settlement()?;
        #[cfg(test)]
        let saved_injection = crate::session::faults::take_injection();
        let append_res = tokio::task::spawn_blocking(move || {
            let _lease = lease;
            #[cfg(test)]
            let res = crate::session::faults::run_with_injection(saved_injection, || {
                crate::session::jsonl::append_line_checked_status(
                    &path,
                    &line,
                    sync,
                    &tail_repaired,
                )
            });
            #[cfg(not(test))]
            let res = crate::session::jsonl::append_line_checked_status(
                &path,
                &line,
                sync,
                &tail_repaired,
            );
            res
        })
        .await?;
        #[cfg(test)]
        let append_res = {
            let (res, next) = append_res;
            crate::session::faults::restore_injection(next);
            res
        };
        match append_res {
            Ok(()) => {}
            Err(crate::session::jsonl::AppendLineError::BeforeWrite(err)) => return Err(err),
            Err(crate::session::jsonl::AppendLineError::AfterWriteSyncFailed(err)) => {
                *self.cache.write().await = None;
                *self
                    .address_tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = None;
                if let Some(fault) = &self.fault {
                    return Err(fault.raise(
                        &self.path,
                        format!("conversation durability sync failed after write: {err:#}"),
                    ));
                }
                return Err(err);
            }
        }
        if let Some(candidate) = pending_tracker {
            *self
                .address_tracker
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(candidate);
        }
        // Append to cache instead of invalidating
        let mut cache = self.cache.write().await;
        if let Some(cache) = cache.as_mut() {
            cache.lines.push(stamped.clone());
            cache.sequence += 1;
        }
        drop(cache);
        let mut observer = self.observer.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(observer) = observer.as_mut() {
            observer.sequence += 1;
            if let Some(callback) = &observer.callback {
                callback(observer.sequence, stamped);
            }
        }
        Ok(())
    }

    /// Validate before recovery can publish or append anything.
    /// Returns true if Plan recovery may need to settle outstanding calls.
    pub(crate) async fn prepare_recovery(&self) -> Result<bool> {
        let _guard = self.write_lock.lock().await;
        let path = self.path.clone();
        let lease = self.writes.settlement()?;
        let (tracker, sequence, pending) = tokio::task::spawn_blocking(move || -> Result<_> {
            let _lease = lease;
            let mut tracker = super::projection::TurnAddressTracker::new();
            let mut exchanges = super::exchange::Exchanges::default();
            let sequence = super::jsonl::scan_history(&path, |seq, msg| {
                exchanges
                    .observe(seq, &msg)
                    .map_err(|e| anyhow::anyhow!("{} at line {seq}: {e}", path.display()))?;
                tracker.validate(&msg)?;
                Ok(())
            })?;
            super::jsonl::repair_unterminated_tail(&path)?;
            Ok((tracker, sequence, !exchanges.is_empty()))
        })
        .await??;
        // Recovery writes must advance the physical cursor, without sending
        // live notifications to an embedding host before startup completes.
        *self.observer.lock().unwrap_or_else(|e| e.into_inner()) = Some(CommitObserver {
            callback: None,
            sequence,
        });
        self.tail_repaired
            .store(true, std::sync::atomic::Ordering::Release);
        *self
            .address_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(tracker);
        Ok(pending)
    }

    pub async fn repair_dangling_tool_uses(&self) -> Result<()> {
        let path = self.path.clone();
        let dangling = tokio::task::spawn_blocking(move || -> Result<_> {
            let mut pending = super::exchange::Exchanges::default();
            super::jsonl::scan_history(&path, |seq, msg| {
                pending
                    .observe(seq, &msg)
                    .map_err(|e| anyhow::anyhow!("{} at line {seq}: {e}", path.display()))
            })?;
            Ok(pending.remaining())
        })
        .await??;
        if dangling.is_empty() {
            return Ok(());
        }
        let content: Vec<serde_json::Value> = dangling
            .iter()
            .map(|((seq,index),id)| {
                serde_json::json!({
                    "type": "tool_result",
                    "_mink":{"status":crate::tools::metadata::ToolStatus::Interrupted,"execution_outcome":"outcome_unknown","call_seq":seq,"block_index":index},
                    "tool_use_id": id,
                    "content": "[mink] Tool outcome unknown after interruption. Verify external effects before retrying.",
                })
            })
            .collect();
        self.append_line(&serde_json::json!({"role": "user", "content": content}))
            .await
    }
}

fn count_sequence_positions_from_disk(path: &std::path::Path) -> Result<usize> {
    super::jsonl::scan_history(path, |_, _| Ok(()))
}

fn load_address_tracker_from_disk(
    path: &std::path::Path,
) -> Result<crate::session::projection::TurnAddressTracker> {
    let mut tracker = crate::session::projection::TurnAddressTracker::new();
    if path.try_exists()? {
        super::jsonl::scan_history(path, |_, msg| {
            tracker.validate(&msg)?;
            Ok(())
        })?;
    }
    Ok(tracker)
}

pub fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

/// Extract fields from a JSON event's "input" field and build a tool call summary.
/// Shared by TUI replay and REPL replay to avoid duplication.
pub fn build_tool_summary_from_json(name: &str, evt: &serde_json::Value) -> String {
    let input = evt.get("input").cloned().unwrap_or(serde_json::Value::Null);
    let mut fields = std::collections::BTreeMap::new();
    if let Some(obj) = input.as_object() {
        for (k, v) in obj {
            match v {
                serde_json::Value::String(s) => {
                    fields.insert(k.clone(), s.clone());
                }
                _ => {
                    fields.insert(k.clone(), v.to_string());
                }
            }
        }
    }
    build_tool_call_summary(name, &fields)
}

pub fn build_tool_call_summary(
    name: &str,
    fields: &std::collections::BTreeMap<String, String>,
) -> String {
    let mut label = String::new();
    match name {
        "Read" | "Write" => label = fields.get("path").cloned().unwrap_or_default(),
        "Edit" => {
            if let Some(input) = fields.get("input") {
                label = match crate::tools::hashline::parse(input) {
                    Ok(patch) => {
                        let operations = patch
                            .sections
                            .iter()
                            .map(|section| section.operations.len())
                            .sum::<usize>();
                        let paths = patch
                            .sections
                            .iter()
                            .map(|section| section.path.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(
                            "{} sections, {operations} ops: {paths}",
                            patch.sections.len()
                        )
                    }
                    Err(_) => "invalid hashline input".into(),
                };
            } else if let Some(path) = fields.get("path") {
                let edits = fields
                    .get("edits")
                    .and_then(|value| serde_json::from_str::<Vec<Value>>(value).ok())
                    .map_or(0, |values| values.len());
                label = format!("{path}, {edits} edits");
            }
        }
        "Glob" | "Grep" => label = fields.get("pattern").cloned().unwrap_or_default(),
        "WebSearch" => label = fields.get("query").cloned().unwrap_or_default(),
        "WebFetch" => label = fields.get("url").cloned().unwrap_or_default(),
        "Bash" => {
            label = fields
                .get("command")
                .cloned()
                .unwrap_or_default()
                .replace('\n', " ");
            if label.chars().count() > 80 {
                let truncated: String = label.chars().take(77).collect();
                label = format!("{truncated}...");
            }
        }
        "RunCode" => {
            label = fields
                .get("description")
                .filter(|d| !d.trim().is_empty())
                .cloned()
                .or_else(|| {
                    fields
                        .get("code")
                        .and_then(|c| c.lines().find(|l| !l.trim().is_empty()))
                        .map(|l| l.trim().to_string())
                })
                .unwrap_or_default()
                .replace('\n', " ");
            if label.chars().count() > 80 {
                let truncated: String = label.chars().take(77).collect();
                label = format!("{truncated}...");
            }
        }
        "TodoRead" => label = "state".into(),
        "TodoWrite" => {
            let changes = ["add", "update", "remove"]
                .iter()
                .filter_map(|field| fields.get(*field))
                .filter_map(|value| serde_json::from_str::<Vec<Value>>(value).ok())
                .map(|values| values.len())
                .sum::<usize>();
            let revision = fields
                .get("base_revision")
                .map(String::as_str)
                .unwrap_or("?");
            label = format!("{changes} changes @r{revision}");
        }
        "TodoAdvance" => {
            let transitions = ["complete", "activate", "pause", "reopen"]
                .iter()
                .filter_map(|field| fields.get(*field))
                .filter_map(|value| serde_json::from_str::<Vec<Value>>(value).ok())
                .map(|values| values.len())
                .sum::<usize>();
            let revision = fields
                .get("base_revision")
                .map(String::as_str)
                .unwrap_or("?");
            label = format!("{transitions} transitions @r{revision}");
        }
        "Skill" => label = fields.get("name").cloned().unwrap_or_default(),
        "SubAgent" => label = fields.get("description").cloned().unwrap_or_default(),
        "SelectProjection" => label = fields.get("reason").cloned().unwrap_or_default(),
        _ => {}
    }
    if label.is_empty() {
        name.to_string()
    } else {
        format!("{name}({label})")
    }
}

#[cfg(test)]
#[path = "store_tests.rs"]
mod tests;
