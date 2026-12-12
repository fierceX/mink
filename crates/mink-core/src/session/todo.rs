use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const TODO_FILE_VERSION: u32 = 1;
const MAX_TODO_ITEMS: usize = 256;
const MAX_TODO_CONTENT_BYTES: usize = 1024;
const MAX_TODO_CHANGES: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: TodoStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoSnapshot {
    pub version: u32,
    pub revision: u64,
    pub next_id: u64,
    pub items: Vec<TodoItem>,
}

impl Default for TodoSnapshot {
    fn default() -> Self {
        Self {
            version: TODO_FILE_VERSION,
            revision: 0,
            next_id: 1,
            items: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoAdd {
    pub content: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TodoUpdate {
    pub id: String,
    pub content: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TodoChanges {
    pub add: Vec<TodoAdd>,
    pub update: Vec<TodoUpdate>,
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoStructureChange {
    Added {
        id: String,
        status: TodoStatus,
        content: String,
    },
    Updated {
        id: String,
        content: String,
    },
    Removed {
        id: String,
    },
}

#[derive(Debug, Clone)]
pub struct TodoStructureResult {
    pub snapshot: TodoSnapshot,
    pub changes: Vec<TodoStructureChange>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TodoTransitions {
    pub complete: Vec<String>,
    pub activate: Vec<String>,
    pub pause: Vec<String>,
    pub reopen: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoTransitionResult {
    pub snapshot: TodoSnapshot,
    pub completed: Vec<String>,
    pub activated: Vec<String>,
    pub paused: Vec<String>,
    pub reopened: Vec<String>,
}

pub struct TodoStore {
    path: PathBuf,
    state: Mutex<TodoSnapshot>,
    /// Shared publish-fault latch: a durability failure latches the whole
    /// session, so subsequent todo mutations fail closed.
    fault: crate::session::persistence::PersistenceFault,
}

impl TodoStore {
    pub fn load(path: PathBuf) -> Result<Self> {
        let state = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<TodoSnapshot>(&bytes)
                .map_err(|error| anyhow::anyhow!("cannot parse {}: {error}", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => TodoSnapshot::default(),
            Err(error) => {
                return Err(anyhow::anyhow!(
                    "cannot read todo state {}: {error}",
                    path.display()
                ));
            }
        };
        validate_snapshot(&state)?;
        Ok(Self {
            path,
            state: Mutex::new(state),
            fault: crate::session::persistence::PersistenceFault::default(),
        })
    }

    /// Attach the session-wide publish-fault latch (see
    /// [`crate::session::persistence`]).
    pub(crate) fn with_fault(
        mut self,
        fault: crate::session::persistence::PersistenceFault,
    ) -> Self {
        self.fault = fault;
        self
    }

    pub fn snapshot(&self) -> TodoSnapshot {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Authoritative state guard for write paths.
    ///
    /// A panic while the lock was held may leave revision/items torn;
    /// continuing would persist unverified state, so latch the session and
    /// refuse the write. Reads keep using the last in-memory snapshot.
    fn lock_for_write(&self) -> Result<std::sync::MutexGuard<'_, TodoSnapshot>> {
        self.state.lock().map_err(|_| {
            self.fault.raise(
                &self.path,
                "todo state lock poisoned by a previous panic; restart the session",
            )
        })
    }

    pub fn apply_structure(
        &self,
        base_revision: u64,
        changes: TodoChanges,
    ) -> Result<TodoStructureResult> {
        self.fault.check()?;
        let mut guard = self.lock_for_write()?;
        ensure!(
            guard.revision == base_revision,
            "stale todo revision: expected {}, got {base_revision}; read the current todo state and retry",
            guard.revision
        );
        let change_count = changes.add.len() + changes.update.len() + changes.remove.len();
        ensure!(
            change_count > 0,
            "todo update must contain at least one change"
        );
        ensure!(
            change_count <= MAX_TODO_CHANGES,
            "todo update contains {change_count} changes; maximum is {MAX_TODO_CHANGES}"
        );

        let mut next = guard.clone();
        let mut applied = Vec::with_capacity(change_count);
        let existing_ids = guard
            .items
            .iter()
            .map(|item| item.id.as_str())
            .collect::<BTreeSet<_>>();
        let mut touched = BTreeSet::new();
        for update in &changes.update {
            ensure!(
                existing_ids.contains(update.id.as_str()),
                "unknown todo item '{}'",
                update.id
            );
            ensure!(
                touched.insert(update.id.as_str()),
                "todo item '{}' is changed more than once in one update",
                update.id
            );
            ensure!(
                !update.content.trim().is_empty(),
                "todo update for '{}' must provide replacement content",
                update.id
            );
            validated_content(&update.content)?;
        }
        for id in &changes.remove {
            ensure!(
                existing_ids.contains(id.as_str()),
                "unknown todo item '{id}'"
            );
            ensure!(
                touched.insert(id.as_str()),
                "todo item '{id}' is changed more than once in one update"
            );
            let item = guard
                .items
                .iter()
                .find(|item| item.id == *id)
                .expect("todo references were validated before applying changes");
            ensure!(
                item.status != TodoStatus::InProgress,
                "active todo item '{id}' must be paused or completed before removal"
            );
        }
        for add in &changes.add {
            validated_content(&add.content)?;
        }
        let final_len = next.items.len() + changes.add.len() - changes.remove.len();
        ensure!(
            final_len <= MAX_TODO_ITEMS,
            "todo list cannot exceed {MAX_TODO_ITEMS} items"
        );

        for add in changes.add {
            let content = validated_content(&add.content)?;
            let id = format!("T{:04}", next.next_id);
            next.next_id = next
                .next_id
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("todo id sequence overflow"))?;
            let status = TodoStatus::Pending;
            next.items.push(TodoItem {
                id: id.clone(),
                content: content.clone(),
                status,
            });
            applied.push(TodoStructureChange::Added {
                id,
                status,
                content,
            });
        }

        for update in changes.update {
            let item = next
                .items
                .iter_mut()
                .find(|item| item.id == update.id)
                .expect("todo references were validated before applying changes");
            ensure!(
                item.status != TodoStatus::Completed,
                "completed todo item '{}' must be reopened before editing",
                update.id
            );
            let content = validated_content(&update.content)?;
            ensure!(
                item.content != content,
                "todo update for '{}' is a no-op",
                update.id
            );
            item.content = content.clone();
            applied.push(TodoStructureChange::Updated {
                id: update.id,
                content,
            });
        }

        for id in changes.remove {
            let index = next
                .items
                .iter()
                .position(|item| item.id == id)
                .expect("todo references were validated before applying changes");
            next.items.remove(index);
            applied.push(TodoStructureChange::Removed { id });
        }

        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("todo revision overflow"))?;
        validate_snapshot(&next)?;
        persist_snapshot(&self.path, &next, &self.fault)?;
        *guard = next.clone();
        Ok(TodoStructureResult {
            snapshot: next,
            changes: applied,
        })
    }

    pub fn advance(
        &self,
        base_revision: u64,
        transitions: TodoTransitions,
    ) -> Result<TodoTransitionResult> {
        self.fault.check()?;
        let mut guard = self.lock_for_write()?;
        ensure!(
            guard.revision == base_revision,
            "stale todo revision: expected {}, got {base_revision}; read the current todo state and retry",
            guard.revision
        );
        let change_count = transitions.complete.len()
            + transitions.activate.len()
            + transitions.pause.len()
            + transitions.reopen.len();
        ensure!(
            change_count > 0,
            "todo progress update must contain at least one transition"
        );
        ensure!(
            change_count <= MAX_TODO_CHANGES,
            "todo progress update contains {change_count} transitions; maximum is {MAX_TODO_CHANGES}"
        );

        let mut touched = BTreeSet::new();
        for id in transitions
            .complete
            .iter()
            .chain(&transitions.activate)
            .chain(&transitions.pause)
            .chain(&transitions.reopen)
        {
            ensure!(
                touched.insert(id.as_str()),
                "todo item '{id}' is transitioned more than once in one update"
            );
            ensure!(
                guard.items.iter().any(|item| item.id == *id),
                "unknown todo item '{id}'"
            );
        }

        // 模型常直接 complete 一个 pending 条目，因此自动先激活再完成；
        // in_progress 正常完成，已完成的
        // 重复 complete 仍拒绝。
        let mut complete_ids = Vec::new();
        let mut auto_activated = Vec::new();
        for id in &transitions.complete {
            let status = guard
                .items
                .iter()
                .find(|item| item.id == *id)
                .map(|item| item.status);
            match status {
                Some(TodoStatus::InProgress) => complete_ids.push(id.clone()),
                Some(TodoStatus::Pending) => auto_activated.push(id.clone()),
                Some(TodoStatus::Completed) => {
                    bail!("todo item '{id}' is already completed")
                }
                None => unreachable!("unknown todo item already checked above"),
            }
        }
        validate_transitions(&guard, &complete_ids, TodoStatus::InProgress, "complete")?;
        validate_transitions(
            &guard,
            &transitions.activate,
            TodoStatus::Pending,
            "activate",
        )?;
        validate_transitions(&guard, &transitions.pause, TodoStatus::InProgress, "pause")?;
        validate_transitions(&guard, &transitions.reopen, TodoStatus::Completed, "reopen")?;

        let mut next = guard.clone();
        set_statuses(&mut next, &transitions.complete, TodoStatus::Completed);
        set_statuses(&mut next, &transitions.activate, TodoStatus::InProgress);
        set_statuses(&mut next, &transitions.pause, TodoStatus::Pending);
        set_statuses(&mut next, &transitions.reopen, TodoStatus::Pending);
        next.revision = next
            .revision
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("todo revision overflow"))?;
        validate_snapshot(&next)?;
        persist_snapshot(&self.path, &next, &self.fault)?;
        *guard = next.clone();
        let mut activated = transitions.activate.clone();
        activated.extend(auto_activated);
        Ok(TodoTransitionResult {
            snapshot: next,
            completed: transitions.complete,
            activated,
            paused: transitions.pause,
            reopened: transitions.reopen,
        })
    }
}

/// 每条 active 正文的最小展示额度（字节）：低于它时整条省略并在父块给省略声明，
/// 不让正文退化成无提示的空串。
const MIN_TODO_BODY_BYTES: usize = 8;

/// 模型可见的 todo 派生展示：revision 与 pending/in_progress/completed 计数保持真实，
/// 只有正文/条目数按额度有损截短（权威 todos.json 不变）。额度覆盖**完整块**：
/// 信封、revision/计数、ID、条目前缀与省略标记都计入。
pub fn render_current_todos_bounded(
    snapshot: &TodoSnapshot,
    read_provider: &str,
    allowance_tokens: usize,
) -> String {
    let budget = allowance_tokens.saturating_mul(3);
    let pending = snapshot
        .items
        .iter()
        .filter(|item| item.status == TodoStatus::Pending)
        .count();
    let active = snapshot
        .items
        .iter()
        .filter(|item| item.status == TodoStatus::InProgress)
        .collect::<Vec<_>>();
    let completed = snapshot
        .items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let footer = "\n</current-todos>";
    let header = format!(
        "<current-todos revision=\"{}\" pending=\"{pending}\" in_progress=\"{}\" completed=\"{completed}\">",
        snapshot.revision,
        active.len()
    );
    if budget != usize::MAX && header.len() + footer.len() > budget {
        // 连最小元数据都装不下：明确声明不可表示，不输出假称满足额度的块。
        return format!(
            "<current-todos revision=\"{}\" pending=\"{pending}\" in_progress=\"{}\" completed=\"{completed}\" truncated=\"unrepresentable\"/>",
            snapshot.revision,
            active.len()
        );
    }
    let mut content = header;
    if active.is_empty() && pending > 0 {
        let note = format!(
            "\nPending todo items exist, but none are active. Call {read_provider} before selecting the next batch."
        );
        if budget == usize::MAX || content.len() + note.len() + footer.len() <= budget {
            content.push_str(&note);
        }
    } else if !active.is_empty() {
        content.push_str("\nActive batch:");
        for (index, item) in active.iter().enumerate() {
            let remaining_items = active.len() - index;
            let omission = format!(
                "\n- …{remaining_items} more active item(s) omitted (see the persisted todo list)"
            );
            let available = if budget == usize::MAX {
                usize::MAX
            } else {
                budget.saturating_sub(content.len() + footer.len() + omission.len())
            };
            let share = if budget == usize::MAX {
                usize::MAX
            } else {
                available / remaining_items.max(1)
            };
            // 条目前缀也计入额度；分到的额度连前缀 + 最小正文都放不下就整条省略。
            let prefix = format!("\n- {}: ", item.id);
            if share <= prefix.len() + MIN_TODO_BODY_BYTES {
                if budget == usize::MAX || content.len() + omission.len() + footer.len() <= budget {
                    content.push_str(&omission);
                }
                break;
            }
            let body = if budget == usize::MAX {
                escape_prompt_markup(&item.content)
            } else {
                crate::session::compaction_cut::bounded_derived_text(
                    &escape_prompt_markup(&item.content),
                    (share.saturating_sub(prefix.len())) / 3,
                )
            };
            content.push_str(&prefix);
            content.push_str(&body);
        }
    }
    content.push_str(footer);
    debug_assert!(
        budget == usize::MAX || content.len() <= budget,
        "derived todo display must respect its byte budget"
    );
    content
}

/// 模型可见的 `<todo-sync>` 投影：额度充足时与完整渲染一致（`usize::MAX`），
/// 空间不足时按条目有损截短。额度覆盖**完整消息**（信封与派生块共享）。
/// `TodoRead` 仍返回完整权威内容。
pub fn sync_message_bounded(
    snapshot: &TodoSnapshot,
    read_provider: &str,
    allowance_tokens: usize,
) -> serde_json::Value {
    let envelope = format!(
        "<todo-sync revision=\"{}\">\nThe persisted todo state is newer than the active conversation. This appended projection is authoritative.\n</todo-sync>\n\n",
        snapshot.revision
    );
    let inner_tokens = if allowance_tokens == usize::MAX {
        usize::MAX
    } else {
        allowance_tokens
            .saturating_mul(3)
            .saturating_sub(envelope.len())
            / 3
    };
    serde_json::json!({
        "role": "user",
        "content": format!(
            "{envelope}{}",
            render_current_todos_bounded(snapshot, read_provider, inner_tokens),
        ),
        "_mink": todo_state_metadata(snapshot.revision, "sync"),
    })
}

pub fn render_current_todos(snapshot: &TodoSnapshot, read_provider: &str) -> String {
    let pending = snapshot
        .items
        .iter()
        .filter(|item| item.status == TodoStatus::Pending)
        .count();
    let active = snapshot
        .items
        .iter()
        .filter(|item| item.status == TodoStatus::InProgress)
        .collect::<Vec<_>>();
    let completed = snapshot
        .items
        .iter()
        .filter(|item| item.status == TodoStatus::Completed)
        .count();
    let mut content = format!(
        "<current-todos revision=\"{}\" pending=\"{pending}\" in_progress=\"{}\" completed=\"{completed}\">",
        snapshot.revision,
        active.len()
    );
    if active.is_empty() && pending > 0 {
        content.push_str(&format!(
            "\nPending todo items exist, but none are active. Call {read_provider} before selecting the next batch."
        ));
    } else if !active.is_empty() {
        content.push_str("\nActive batch:");
        for item in active {
            content.push_str(&format!(
                "\n- {}: {}",
                item.id,
                escape_prompt_markup(&item.content)
            ));
        }
    }
    content.push_str("\n</current-todos>");
    content
}

pub fn todo_state_metadata(revision: u64, kind: &str) -> serde_json::Value {
    serde_json::json!({
        "todo_revision": revision,
        "todo_state_kind": kind,
    })
}

pub fn visible_revision(messages: &[serde_json::Value]) -> Result<u64> {
    let mut latest = 0_u64;
    for message in messages {
        if let Some(revision) = metadata_revision(message)? {
            latest = latest.max(revision);
        }
        if let Some(blocks) = message.get("content").and_then(serde_json::Value::as_array) {
            for block in blocks {
                if let Some(revision) = metadata_revision(block)? {
                    latest = latest.max(revision);
                }
            }
        }
    }
    Ok(latest)
}

fn metadata_revision(value: &serde_json::Value) -> Result<Option<u64>> {
    let Some(raw) = value
        .get("_mink")
        .and_then(|metadata| metadata.get("todo_revision"))
    else {
        return Ok(None);
    };
    raw.as_u64()
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("invalid internal todo revision metadata"))
}

pub(crate) fn escape_prompt_markup(content: &str) -> String {
    content
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn validated_content(content: &str) -> Result<String> {
    let content = content.trim();
    ensure!(!content.is_empty(), "todo item content is required");
    ensure!(
        content.len() <= MAX_TODO_CONTENT_BYTES,
        "todo item content exceeds {MAX_TODO_CONTENT_BYTES} bytes"
    );
    ensure!(
        !content.chars().any(char::is_control),
        "todo item content must be a single printable line"
    );
    Ok(content.to_string())
}

fn validate_transitions(
    snapshot: &TodoSnapshot,
    ids: &[String],
    expected: TodoStatus,
    operation: &str,
) -> Result<()> {
    for id in ids {
        let item = snapshot
            .items
            .iter()
            .find(|item| item.id == *id)
            .expect("todo references were validated before checking transitions");
        ensure!(
            item.status == expected,
            "cannot {operation} todo item '{id}' from status {:?}",
            item.status
        );
    }
    Ok(())
}

fn set_statuses(snapshot: &mut TodoSnapshot, ids: &[String], status: TodoStatus) {
    for id in ids {
        snapshot
            .items
            .iter_mut()
            .find(|item| item.id == *id)
            .expect("todo references were validated before applying transitions")
            .status = status;
    }
}

fn persist_snapshot(
    path: &Path,
    snapshot: &TodoSnapshot,
    fault: &crate::session::persistence::PersistenceFault,
) -> Result<()> {
    let mut serialized = serde_json::to_vec_pretty(snapshot)?;
    serialized.push(b'\n');
    crate::session::persistence::publish_state(path, &serialized, fault)
}

pub(crate) fn validate_snapshot(snapshot: &TodoSnapshot) -> Result<()> {
    ensure!(
        snapshot.version == TODO_FILE_VERSION,
        "unsupported todo file version {}; expected {TODO_FILE_VERSION}",
        snapshot.version
    );
    ensure!(snapshot.next_id > 0, "todo next_id must be positive");
    ensure!(
        snapshot.items.len() <= MAX_TODO_ITEMS,
        "todo list contains {} items; maximum is {MAX_TODO_ITEMS}",
        snapshot.items.len()
    );
    let mut ids = BTreeSet::new();
    let mut max_id = 0_u64;
    for item in &snapshot.items {
        ensure!(ids.insert(&item.id), "duplicate todo id '{}'", item.id);
        let numeric = parse_todo_id(&item.id)?;
        ensure!(
            item.id == format!("T{numeric:04}"),
            "todo item '{}' has a non-canonical id",
            item.id
        );
        max_id = max_id.max(numeric);
        let content = validated_content(&item.content)?;
        ensure!(
            content == item.content,
            "todo item '{}' content has surrounding whitespace",
            item.id
        );
    }
    ensure!(
        snapshot.next_id > max_id,
        "todo next_id {} must be greater than existing id sequence {max_id}",
        snapshot.next_id
    );
    Ok(())
}

fn parse_todo_id(id: &str) -> Result<u64> {
    let digits = id
        .strip_prefix('T')
        .filter(|digits| !digits.is_empty())
        .ok_or_else(|| anyhow::anyhow!("invalid todo id '{id}'"))?;
    if !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        bail!("invalid todo id '{id}'");
    }
    digits
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid todo id '{id}'"))
}

#[cfg(test)]
#[path = "todo_tests.rs"]
mod tests;
