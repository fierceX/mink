//! Offline inspection. No runtime, advisory lock, store initialization or repairs.
use super::{InputReceipt, InputStatus, SessionReader, session::*};
use crate::session::{
    compaction::CompactionState, format, jsonl, plan::PlanTransactionJournal, todo, turns, usage,
};
use anyhow::Result;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::BufReader,
    path::Path,
};

#[non_exhaustive]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrityStatus {
    #[default]
    Ok,
    Recoverable,
    NeedsReview,
    Corrupt,
    Unsupported,
}
use IntegrityStatus::{Corrupt, NeedsReview, Recoverable, Unsupported};

#[non_exhaustive]
#[derive(Debug, Serialize)]
pub struct IntegrityFinding {
    pub status: IntegrityStatus,
    pub file: String,
    pub line: Option<usize>,
    pub code: &'static str,
}
#[non_exhaustive]
#[derive(Debug, Default, Serialize)]
pub struct IntegrityReport {
    pub status: IntegrityStatus,
    /// Physical lines and logical messages in the root conversation.
    pub physical_lines: usize,
    pub messages: usize,
    pub sessions: usize,
    pub findings: Vec<IntegrityFinding>,
    pub omitted: usize,
}
impl IntegrityReport {
    fn note(
        &mut self,
        status: IntegrityStatus,
        file: &str,
        line: Option<usize>,
        code: &'static str,
    ) {
        self.status = self.status.max(status);
        if self.findings.len() < 100 {
            self.findings.push(IntegrityFinding {
                status,
                file: file.into(),
                line,
                code,
            });
        } else {
            self.omitted += 1
        }
    }
}
impl SessionReader {
    /// Inspect a quiescent session. Does not acquire a lock or modify any file.
    pub fn integrity_check(&self) -> Result<IntegrityReport> {
        let dir = self.directory();
        anyhow::ensure!(
            fs::symlink_metadata(dir)?.is_dir(),
            "expected a session directory"
        );
        let mut report = IntegrityReport::default();
        inspect(dir, dir, 0, None, &mut report)?;
        Ok(report)
    }
}

fn snapshot<T: DeserializeOwned>(
    dir: &Path,
    name: &str,
    report: &mut IntegrityReport,
) -> Result<Option<T>> {
    let path = dir.join(name);
    match jsonl::open_regular_file_readonly(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
        Ok(file) => match serde_json::from_reader(BufReader::new(file)) {
            Ok(value) => Ok(Some(value)),
            Err(e) if e.is_io() => Err(e.into()),
            Err(_) => {
                report.note(Corrupt, name, None, "invalid_snapshot");
                Ok(None)
            }
        },
    }
}

const HISTORY: &str = "conversation.jsonl";
fn scan(
    dir: &Path,
    name: &str,
    report: &mut IntegrityReport,
    mut visit: impl FnMut(&mut IntegrityReport, usize, Value),
) -> Result<usize> {
    let mut reader = match jsonl::JsonlLines::open(&dir.join(name)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if name == HISTORY {
                report.note(Corrupt, name, None, "missing_history")
            }
            return Ok(0);
        }
        Err(e) => return Err(e.into()),
        Ok(r) => r,
    };
    let mut count = 0;
    while let Some(line) = reader.next_line()? {
        count = line.number;
        let loc = Some(count);
        if line.oversized {
            report.note(NeedsReview, name, loc, "line_limit");
            continue;
        }
        if !line.terminated {
            report.note(Recoverable, name, loc, "unterminated_tail")
        }
        if line.bytes.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Value>(line.bytes) {
            Ok(v) if v.is_object() => visit(report, count, v),
            Err(_) if !line.terminated => {}
            _ => report.note(Corrupt, name, loc, "invalid_record"),
        }
    }
    Ok(count)
}

// An independent balance check, deliberately separate from the FIFO repair code.
#[derive(Default)]
struct History {
    addresses: crate::session::projection::TurnAddressTracker,
    messages: usize,
    calls: HashMap<String, VecDeque<bool>>,
    inputs: HashMap<String, String>,
    plans: HashSet<String>,
    transitions: HashSet<String>,
    revision: u64,
}
impl History {
    fn row(&mut self, r: &mut IntegrityReport, n: usize, msg: Value, state: &CompactionState) {
        let idx = self.messages;
        self.messages += 1;
        let active = idx >= state.active_start
            && !state
                .omitted_ranges
                .iter()
                .any(|range| range.start <= idx && idx < range.end);
        let loc = Some(n);
        if !msg["role"].is_string() || !(msg["content"].is_array() || msg["content"].is_string()) {
            r.note(Corrupt, HISTORY, loc, "message_shape");
        }
        if self.addresses.validate(&msg).is_err() {
            r.note(Corrupt, HISTORY, loc, "message_address");
        }
        let meta = &msg["_mink"];
        if let Some(id) = meta["input_id"].as_str()
            && self
                .inputs
                .insert(
                    id.into(),
                    meta["turn_id"].as_str().unwrap_or_default().into(),
                )
                .is_some()
        {
            r.note(Corrupt, HISTORY, loc, "duplicate_input");
        }
        if let Some(id) = meta["plan_transaction_id"].as_str()
            && (!self.plans.contains(id) || !self.transitions.insert(id.into()))
        {
            r.note(Corrupt, HISTORY, loc, "plan_transition");
        }
        for item in std::iter::once(&msg).chain(msg["content"].as_array().into_iter().flatten()) {
            if let Some(value) = item["_mink"].get("todo_revision") {
                if let Some(v) = value.as_u64() {
                    self.revision = self.revision.max(v)
                } else {
                    r.note(Corrupt, HISTORY, loc, "todo_revision")
                }
            }
            let (call, key) = match item["type"].as_str() {
                Some("tool_use") => (true, "id"),
                Some("tool_result") => (false, "tool_use_id"),
                _ => continue,
            };
            let Some(id) = item[key].as_str().filter(|s| !s.is_empty()) else {
                r.note(Corrupt, HISTORY, loc, "tool_id");
                continue;
            };
            if item["_mink"]["execution_outcome"] == "outcome_unknown" {
                r.note(NeedsReview, HISTORY, loc, "outcome_unknown");
            }
            if !call
                && let Some(tx) = item["_mink"]["plan_transaction_id"].as_str()
                && !self.plans.insert(tx.into())
            {
                r.note(Corrupt, HISTORY, loc, "duplicate_plan_result");
            }
            if call {
                self.calls.entry(id.into()).or_default().push_back(active);
            } else if let Some(queue) = self.calls.get_mut(id) {
                if queue.pop_front() != Some(active) {
                    r.note(Corrupt, HISTORY, loc, "projection_split")
                }
                if queue.is_empty() {
                    self.calls.remove(id);
                }
            } else {
                r.note(Corrupt, HISTORY, loc, "unmatched_result")
            }
        }
    }
    fn verify(&self, dir: &Path, r: &mut IntegrityReport, state: &CompactionState) -> Result<()> {
        if !self.calls.is_empty() {
            r.note(NeedsReview, HISTORY, None, "unfinished_calls")
        }
        if state.active_start > self.messages
            || state
                .omitted_ranges
                .iter()
                .any(|range| range.end > self.messages || range.start >= range.end)
        {
            r.note(Corrupt, "context-state.json", None, "projection_range")
        }
        let todos = snapshot::<TodoSnapshot>(dir, "todos.json", r)?.unwrap_or_default();
        if todo::validate_snapshot(&todos).is_err() || self.revision > todos.revision {
            r.note(Corrupt, "todos.json", None, "todo_revision")
        } else if self.revision < todos.revision {
            r.note(NeedsReview, "todos.json", None, "todo_not_visible")
        }
        let journal = "plan-transaction.json";
        let mut pending = HashSet::new();
        if let Some(log) = snapshot::<PlanTransactionJournal>(dir, journal, r)? {
            for id in log.ids() {
                if id.is_empty() || !pending.insert(id.to_owned()) {
                    r.note(Corrupt, journal, None, "transaction_id")
                }
            }
            if !pending.is_empty() {
                r.note(NeedsReview, journal, None, "pending_transaction")
            }
        }
        if self
            .plans
            .difference(&self.transitions)
            .any(|id| !pending.contains(id))
        {
            r.note(Corrupt, HISTORY, None, "missing_transition");
        }
        #[derive(Deserialize)]
        struct Inputs {
            entries: Vec<InputReceipt>,
        }
        let mut ids = HashSet::new();
        if let Some(inputs) = snapshot::<Inputs>(dir, "inputs.json", r)? {
            for e in inputs.entries {
                let applied = self.inputs.get(&e.input_id);
                if e.input_id.is_empty()
                    || !ids.insert(e.input_id)
                    || applied.is_some_and(|turn| turn != &e.turn_id)
                    || matches!(e.status, InputStatus::Withdrawn | InputStatus::Unapplied)
                        && applied.is_some()
                    || e.status == InputStatus::Applied && applied.is_none()
                {
                    r.note(Corrupt, "inputs.json", None, "receipt_mismatch")
                } else if matches!(e.status, InputStatus::Applying | InputStatus::Pending) {
                    r.note(Recoverable, "inputs.json", None, "pending_input")
                }
            }
        }
        Ok(())
    }
}

fn collection(dir: &Path, name: &str, r: &mut IntegrityReport) -> Result<bool> {
    match fs::symlink_metadata(dir.join(name)) {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => {
            r.note(Corrupt, name, None, "invalid_directory");
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn logs(dir: &Path, r: &mut IntegrityReport, lines: usize) -> Result<()> {
    let mut turns = HashSet::new();
    let file = "turns.jsonl";
    scan(dir, file, r, |r, n, v| {
        match serde_json::from_value::<TurnRecord>(v) {
            Ok(t) if t.version != turns::TURN_RECORD_VERSION => {
                r.note(Unsupported, file, Some(n), "turn_version")
            }
            Ok(t)
                if t.start_seq <= t.end_seq
                    && t.end_seq <= lines
                    && !t.billing_turn_id.is_empty()
                    && turns.insert(t.billing_turn_id.clone()) => {}
            _ => r.note(Corrupt, file, Some(n), "invalid_turn"),
        }
    })?;
    let mut requests = HashSet::new();
    let file = "usage.jsonl";
    scan(dir, file, r, |r, n, v| {
        match serde_json::from_value::<UsageRecord>(v) {
            Ok(u) if u.version != usage::USAGE_RECORD_VERSION => {
                r.note(Unsupported, file, Some(n), "usage_version")
            }
            Ok(u)
                if !u.request_id.is_empty()
                    && requests.insert(u.request_id.clone())
                    && !u.billing_turn_id.is_empty()
                    && (u.status == UsageStatus::Reported) == u.tokens.is_some() =>
            {
                if u.billing_turn_id.starts_with(BILLING_TURN_ID_PREFIX)
                    && !turns.contains(&u.billing_turn_id)
                {
                    r.note(NeedsReview, file, Some(n), "unlinked_usage")
                }
            }
            _ => r.note(Corrupt, file, Some(n), "invalid_usage"),
        }
    })?;
    let file = "events.jsonl";
    scan(dir, file, r, |r, n, v| {
        if serde_json::from_value::<crate::events::EventLog>(v).is_err() {
            r.note(NeedsReview, file, Some(n), "unrecognized_event")
        }
    })?;
    if collection(dir, "artifacts", r)? {
        let file = "artifacts/index.jsonl";
        let mut ids = HashSet::new();
        scan(dir, file, r, |r, n, v| {
            if let Ok(a) = serde_json::from_value::<ArtifactRecord>(v)
                && !a.id.is_empty()
                && a.path == format!("{}.txt", a.id)
                && Path::new(&a.path).file_name() == Some(a.path.as_ref())
                && ids.insert(a.id)
                && fs::symlink_metadata(dir.join("artifacts").join(&a.path))
                    .is_ok_and(|m| m.is_file() && m.len() == a.bytes)
            {
                return;
            }
            r.note(Corrupt, file, Some(n), "invalid_artifact")
        })?;
        for entry in fs::read_dir(dir.join("artifacts"))? {
            let name = entry?.file_name();
            if let Some(id) = name.to_str().and_then(|s| s.strip_suffix(".txt"))
                && !ids.contains(id)
            {
                r.note(NeedsReview, file, None, "unindexed_body")
            }
        }
    }
    Ok(())
}
fn inspect(
    root: &Path,
    dir: &Path,
    depth: usize,
    parent: Option<&str>,
    r: &mut IntegrityReport,
) -> Result<()> {
    r.sessions += 1;
    let start = r.findings.len();
    let mut supported = true;
    for (name, version) in format::HEADERS {
        match format::supported(dir, name, version) {
            Ok(true) => continue,
            Ok(false) => r.note(Unsupported, name, None, "unsupported_format"),
            Err(_) => r.note(Corrupt, name, None, "invalid_header"),
        }
        supported = false;
    }
    let meta = snapshot::<SessionMetadata>(dir, "session.json", r)?;
    if meta
        .as_ref()
        .is_none_or(|m| m.id.is_empty() || parent.is_some() && m.parent.as_deref() != parent)
    {
        r.note(Corrupt, "session.json", None, "session_identity")
    }
    if let Some(selection) = meta.as_ref().and_then(|m| m.provider_selection.as_ref()) {
        if selection.version != 1 {
            r.note(
                Unsupported,
                "session.json",
                None,
                "unsupported_provider_selection",
            );
        } else if selection.revision == 0
            || mink_config::ProviderId::new(&selection.provider).is_err()
        {
            r.note(Corrupt, "session.json", None, "invalid_provider_selection");
        }
    }
    if supported {
        let state = snapshot::<CompactionState>(dir, "context-state.json", r)?.unwrap_or_default();
        let mut history = History::default();
        let lines = scan(dir, HISTORY, r, |r, n, v| history.row(r, n, v, &state))?;
        if depth == 0 {
            r.physical_lines = lines;
            r.messages = history.messages
        }
        history.verify(dir, r, &state)?;
        logs(dir, r, lines)?;
    }
    let children = collection(dir, "subagents", r)?;
    if depth != 0 {
        let prefix = dir.strip_prefix(root)?;
        for finding in &mut r.findings[start..] {
            finding.file = prefix.join(&finding.file).to_string_lossy().into_owned();
        }
    }
    if children {
        for entry in fs::read_dir(dir.join("subagents"))? {
            if depth >= MAX_SESSION_TREE_DEPTH || r.sessions >= MAX_SESSION_TREE_NODES {
                r.note(NeedsReview, "subagents", None, "tree_limit");
                break;
            }
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                inspect(
                    root,
                    &entry.path(),
                    depth + 1,
                    meta.as_ref().map(|m| m.id.as_str()),
                    r,
                )?;
            } else if entry.file_type()?.is_symlink() {
                r.note(NeedsReview, "subagents", None, "skipped_link")
            }
        }
    }
    Ok(())
}

#[test]
fn provider_metadata_versions_and_revisions_are_checked_offline() -> Result<()> {
    let root = std::env::temp_dir().join(format!("mink-provider-integrity-{}", std::process::id()));
    fs::create_dir_all(&root)?;
    fs::write(root.join("session-format.json"), r#"{"version":2}"#)?;
    fs::write(root.join(HISTORY), b"")?;
    for (version, revision, name, expected) in [
        (2, 1, "a", Unsupported),
        (1, 0, "b", Corrupt),
        (1, 1, "bad id", Corrupt),
    ] {
        let bytes = serde_json::to_vec(&serde_json::json!({
            "id":"a", "created_at":"", "updated_at":"", "cwd":".",
            "provider_selection":{"version":version, "revision":revision, "provider":name},
        }))?;
        let path = root.join("session.json");
        fs::write(&path, &bytes)?;
        let report = SessionReader::new(root.clone()).integrity_check()?;
        assert_eq!(report.status, expected, "{report:?}");
        assert_eq!(fs::read(&path)?, bytes);
    }
    fs::remove_dir_all(root)?;
    Ok(())
}
