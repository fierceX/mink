//! Process-wide notification hub shared by the web API, peer aggregator, and
//! embedded mobile hosts (`libmink_mobile.so` with `default-features = false`).
//!
//! All notification payloads follow Mink's public display-field invariant:
//! short sanitized titles and summaries only — never raw tool output, secrets,
//! or untrusted file contents.

use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;

const MAX_HISTORY: usize = 80;
const MAX_DEDUP: usize = 256;
const BROADCAST_CAPACITY: usize = 128;
const MAX_TITLE_CHARS: usize = 80;
const MAX_BODY_CHARS: usize = 160;

/// Event categories surfaced as desktop / mobile notifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    TurnCompleted,
    TurnFailed,
    GoalNeedsReview,
    GoalCompleted,
    GoalFailed,
    PeerPairPending,
}

/// One compact, redacted notification suitable for browser Notification API,
/// in-app notification center, and native mobile notification banners.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationEvent {
    pub id: String,
    pub ts: u64,
    pub kind: NotificationKind,
    pub title: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_peer_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_peer_name: Option<String>,
}

struct HubState {
    ring: VecDeque<NotificationEvent>,
    seen_order: VecDeque<String>,
    seen_set: HashSet<String>,
}

impl HubState {
    fn new() -> Self {
        Self {
            ring: VecDeque::with_capacity(MAX_HISTORY),
            seen_order: VecDeque::with_capacity(MAX_DEDUP),
            seen_set: HashSet::with_capacity(MAX_DEDUP),
        }
    }

    fn record(&mut self, event: NotificationEvent) -> bool {
        if !self.seen_set.insert(event.id.clone()) {
            return false;
        }
        self.seen_order.push_back(event.id.clone());
        while self.seen_order.len() > MAX_DEDUP {
            if let Some(evicted) = self.seen_order.pop_front() {
                self.seen_set.remove(&evicted);
            }
        }
        self.ring.push_back(event);
        while self.ring.len() > MAX_HISTORY {
            self.ring.pop_front();
        }
        true
    }
}

/// In-memory notification bus aggregating local runtime events and remote peer
/// events.
///
/// Embedded hosts (e.g. HarmonyOS `libmink_mobile.so`) can call
/// [`NotificationHub::subscribe`] directly in Rust so background OS
/// notifications keep working even when WebView JS is suspended.
pub struct NotificationHub {
    boot_id: String,
    seq: AtomicU64,
    state: Mutex<HubState>,
    tx: broadcast::Sender<NotificationEvent>,
}

impl Default for NotificationHub {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            boot_id: generate_boot_id(),
            seq: AtomicU64::new(1),
            state: Mutex::new(HubState::new()),
            tx,
        }
    }

    /// Subscribe to all notifications (local + aggregated remote peer events).
    pub fn subscribe(&self) -> broadcast::Receiver<NotificationEvent> {
        self.tx.subscribe()
    }

    /// Publish a notification originating on this server.
    pub fn publish_local(
        &self,
        kind: NotificationKind,
        title: impl AsRef<str>,
        body: impl AsRef<str>,
        session_id: Option<String>,
        project_key: Option<String>,
    ) -> NotificationEvent {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let event = NotificationEvent {
            id: format!("n-{}-{seq}", self.boot_id),
            ts: now_millis(),
            kind,
            title: sanitize_snippet(title.as_ref(), MAX_TITLE_CHARS),
            body: sanitize_snippet(body.as_ref(), MAX_BODY_CHARS),
            session_id,
            project_key,
            source_peer_id: None,
            source_peer_name: None,
        };
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.record(event.clone()) {
            let _ = self.tx.send(event.clone());
        }
        event
    }

    /// Ingest a notification received from a remote peer. Returns `None` if
    /// an event with the same deduplication ID was already processed.
    pub fn publish_remote(
        &self,
        peer_id: &str,
        peer_name: &str,
        mut event: NotificationEvent,
    ) -> Option<NotificationEvent> {
        // Scope remote ID by peer_id so two independent peers can never collide
        // and reconnects/relay switches dedupe deterministically.
        let scoped_id = if event.id.starts_with(&format!("p-{peer_id}-")) {
            event.id.clone()
        } else {
            format!("p-{peer_id}-{}", event.id)
        };
        event.id = scoped_id;
        event.title = sanitize_snippet(&event.title, MAX_TITLE_CHARS);
        event.body = sanitize_snippet(&event.body, MAX_BODY_CHARS);
        event.source_peer_id = Some(peer_id.to_string());
        event.source_peer_name = Some(sanitize_snippet(peer_name, MAX_TITLE_CHARS));
        if event.ts == 0 {
            event.ts = now_millis();
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.record(event.clone()) {
            return None;
        }
        let _ = self.tx.send(event.clone());
        Some(event)
    }

    /// Recent notifications (local + remote), optionally resuming strictly
    /// after `since_id`.
    pub fn recent(&self, since_id: Option<&str>, limit: usize) -> Vec<NotificationEvent> {
        self.recent_filtered(since_id, limit, false)
    }

    /// Recent local-only notifications (`source_peer_id.is_none()`), used when
    /// streaming to a remote peer so aggregated remote events are never
    /// re-broadcast in a loop.
    pub fn recent_local(&self, since_id: Option<&str>, limit: usize) -> Vec<NotificationEvent> {
        self.recent_filtered(since_id, limit, true)
    }

    fn recent_filtered(
        &self,
        since_id: Option<&str>,
        limit: usize,
        local_only: bool,
    ) -> Vec<NotificationEvent> {
        let cap = limit.clamp(1, MAX_HISTORY);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let items: Vec<NotificationEvent> = guard
            .ring
            .iter()
            .filter(|ev| !local_only || ev.source_peer_id.is_none())
            .cloned()
            .collect();
        if let Some(since) = since_id
            && !since.is_empty()
            && let Some(pos) = items.iter().position(|ev| ev.id == since)
        {
            return items.into_iter().skip(pos + 1).take(cap).collect();
        }
        let skip = items.len().saturating_sub(cap);
        items.into_iter().skip(skip).collect()
    }
}

/// Stateful per-session filter translating low-level runtime broadcast events
/// into user-facing notifications.
pub(crate) struct SessionNotificationTracker {
    session_id: String,
    project_key: String,
    default_title: String,
    last_text: String,
    last_goal_state: Option<(String, String)>,
}

impl SessionNotificationTracker {
    pub(crate) fn new(session_id: String, project_key: String, default_title: String) -> Self {
        Self {
            session_id,
            project_key,
            default_title,
            last_text: String::new(),
            last_goal_state: None,
        }
    }

    /// Process one serialized runtime event JSON and emit a notification when
    /// a notable transition occurs.
    pub(crate) fn observe(
        &mut self,
        hub: &Arc<NotificationHub>,
        value: &serde_json::Value,
        title_override: Option<&str>,
    ) {
        let Some(kind) = value.get("type").and_then(serde_json::Value::as_str) else {
            return;
        };
        let title = title_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.default_title)
            .to_string();
        match kind {
            "turn_started" | "tool_call" | "retry" => {
                // Reset snippet at turn start, retry, or tool call so intermediate
                // preamble before a tool call is never shown as the final reply.
                self.last_text.clear();
            }
            "text" => {
                if let Some(text) = value.get("content").and_then(serde_json::Value::as_str)
                    && self.last_text.chars().count() < MAX_BODY_CHARS * 2
                {
                    self.last_text.push_str(text);
                }
            }
            "turn_final" => {
                let outcome = &value["outcome"];
                let status = outcome
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                let error = outcome
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if matches!(status, "cancelled" | "interrupted")
                    || matches!(error, Some("cancelled" | "interrupted"))
                {
                    self.last_text.clear();
                    return;
                }
                if status == "failed" || error.is_some() {
                    let body = error.unwrap_or("本轮执行失败");
                    hub.publish_local(
                        NotificationKind::TurnFailed,
                        &title,
                        body,
                        Some(self.session_id.clone()),
                        Some(self.project_key.clone()),
                    );
                } else {
                    let final_text = outcome
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&self.last_text);
                    let snippet = sanitize_snippet(final_text, MAX_BODY_CHARS);
                    let body = if snippet.is_empty() {
                        "本轮回复已完成".to_string()
                    } else {
                        snippet
                    };
                    hub.publish_local(
                        NotificationKind::TurnCompleted,
                        &title,
                        body,
                        Some(self.session_id.clone()),
                        Some(self.project_key.clone()),
                    );
                }
                self.last_text.clear();
            }
            "goal_updated" | "goal_finished" => {
                let goal = &value["goal"];
                let Some(goal_id) = goal.get("id").and_then(serde_json::Value::as_str) else {
                    return;
                };
                let Some(status) = goal.get("status").and_then(serde_json::Value::as_str) else {
                    return;
                };
                let objective = goal
                    .pointer("/spec/objective")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let reason = goal
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let review_failure = goal
                    .get("review_failure_reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty());

                let transition = match status {
                    "completed" => Some((
                        NotificationKind::GoalCompleted,
                        "completed",
                        objective
                            .map(|o| format!("目标已完成：{o}"))
                            .unwrap_or_else(|| "目标已完成".to_string()),
                    )),
                    "failed" | "budget_exhausted" => Some((
                        NotificationKind::GoalFailed,
                        status,
                        reason
                            .or(review_failure)
                            .or(objective)
                            .map(|r| format!("目标未完成：{r}"))
                            .unwrap_or_else(|| "目标执行失败".to_string()),
                    )),
                    "blocked" => {
                        let waiting_human = goal
                            .pointer("/spec/acceptance")
                            .and_then(|a| {
                                a.as_str()
                                    .or_else(|| a.get("mode").and_then(serde_json::Value::as_str))
                            })
                            .is_some_and(|m| matches!(m, "human" | "human_approved"));
                        let msg = if waiting_human {
                            objective
                                .map(|o| format!("目标待人工验收：{o}"))
                                .unwrap_or_else(|| "目标等待人工验收".to_string())
                        } else {
                            reason
                                .or(review_failure)
                                .or(objective)
                                .map(|r| format!("目标需要处理：{r}"))
                                .unwrap_or_else(|| "目标已阻塞，需要人工介入".to_string())
                        };
                        Some((NotificationKind::GoalNeedsReview, "blocked", msg))
                    }
                    _ => None,
                };
                if let Some((notif_kind, bucket, body)) = transition {
                    let key = (goal_id.to_string(), bucket.to_string());
                    if self.last_goal_state.as_ref() == Some(&key) {
                        return;
                    }
                    self.last_goal_state = Some(key);
                    hub.publish_local(
                        notif_kind,
                        &title,
                        body,
                        Some(self.session_id.clone()),
                        Some(self.project_key.clone()),
                    );
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn sanitize_snippet(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        let normalized = if ch.is_whitespace() || ch.is_control() {
            ' '
        } else {
            ch
        };
        if normalized == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(normalized);
        count += 1;
    }
    let trimmed = out.trim_end();
    if truncated {
        format!("{trimmed}…")
    } else {
        trimmed.to_string()
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn generate_boot_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    format!("{:08x}", ((nanos ^ (pid << 16)) & 0xffff_ffff) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_publishes_dedupes_and_filters_local_vs_remote() {
        let hub = Arc::new(NotificationHub::new());
        let mut rx = hub.subscribe();
        let local = hub.publish_local(
            NotificationKind::TurnCompleted,
            "My   Session\nTitle",
            "Done\twith\nresult",
            Some("s1".into()),
            Some("p1".into()),
        );
        assert_eq!(local.title, "My Session Title");
        assert_eq!(local.body, "Done with result");
        assert_eq!(rx.try_recv().unwrap().id, local.id);

        let remote_raw = NotificationEvent {
            id: "n-remote-1".into(),
            ts: 1234,
            kind: NotificationKind::GoalNeedsReview,
            title: "Build".into(),
            body: "Waiting for approval".into(),
            session_id: Some("s2".into()),
            project_key: Some("p2".into()),
            source_peer_id: None,
            source_peer_name: None,
        };
        let first = hub.publish_remote("peerA", "Linux Server", remote_raw.clone());
        assert!(first.is_some());
        // Re-delivering the same remote event (e.g. after relay switch) dedupes.
        assert!(
            hub.publish_remote("peerA", "Linux Server", remote_raw)
                .is_none()
        );

        assert_eq!(hub.recent(None, 10).len(), 2);
        // Remote stream helper must only expose local events to avoid loops.
        let local_only = hub.recent_local(None, 10);
        assert_eq!(local_only.len(), 1);
        assert_eq!(local_only[0].id, local.id);

        // `since_id` resumes strictly after the given event.
        let after = hub.recent(Some(&local.id), 10);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].source_peer_id.as_deref(), Some("peerA"));
    }

    #[test]
    fn tracker_emits_turn_and_goal_transitions_and_skips_cancel() {
        let hub = Arc::new(NotificationHub::new());
        let mut tracker =
            SessionNotificationTracker::new("s1".into(), "p1".into(), "Workspace".into());

        // Cancelled turn must not notify.
        tracker.observe(
            &hub,
            &serde_json::json!({
                "type": "turn_final",
                "outcome": { "status": "cancelled", "error": "cancelled" }
            }),
            None,
        );
        assert!(hub.recent(None, 10).is_empty());

        // Normal completion captures real `text` (`content`) events and clears
        // pre-tool preamble when `tool_call` fires.
        tracker.observe(&hub, &serde_json::json!({ "type": "turn_started" }), None);
        tracker.observe(
            &hub,
            &serde_json::json!({ "type": "text", "content": "Let me run cargo test..." }),
            None,
        );
        tracker.observe(
            &hub,
            &serde_json::json!({ "type": "tool_call", "name": "Bash" }),
            None,
        );
        tracker.observe(
            &hub,
            &serde_json::json!({ "type": "text", "content": "All checks " }),
            None,
        );
        tracker.observe(
            &hub,
            &serde_json::json!({ "type": "text", "content": "passed." }),
            None,
        );
        tracker.observe(
            &hub,
            &serde_json::json!({
                "type": "turn_final",
                "outcome": { "status": "completed", "error": null }
            }),
            Some("Refactor PR"),
        );
        let events = hub.recent(None, 10);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, NotificationKind::TurnCompleted);
        assert_eq!(events[0].title, "Refactor PR");
        assert_eq!(events[0].body, "All checks passed.");

        // Goal blocked / awaiting human approval emits once and dedupes repeats.
        let blocked = serde_json::json!({
            "type": "goal_updated",
            "goal": {
                "id": "g1",
                "status": "blocked",
                "spec": { "objective": "Ship release", "acceptance": { "mode": "human" } }
            }
        });
        tracker.observe(&hub, &blocked, None);
        tracker.observe(&hub, &blocked, None);
        let events = hub.recent(None, 10);
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].kind, NotificationKind::GoalNeedsReview);
        assert!(events[1].body.contains("待人工验收"));
    }
}
