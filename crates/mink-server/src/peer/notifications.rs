//! Background aggregator that subscribes to paired remote peers'
//! `/api/notifications/stream` over `PeerHub` (reusing LAN and multi-relay mux)
//! and republishes events into the local [`NotificationHub`].
//!
//! Because this runs inside `mink-server` (not per browser tab), all open
//! desktop tabs and embedded mobile Rust subscribers share a single connection
//! per remote peer, and one-way control setups (where the controller has
//! `allow_incoming = false`) receive remote server notifications seamlessly.

use crate::notifications::{NotificationEvent, NotificationHub, NotificationKind};
use axum::http::{Method, Request};
use http_body_util::{BodyExt, Empty};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use mink_peer::{PeerHub, PeerTransport};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

const SYNC_INTERVAL: Duration = Duration::from_secs(3);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Server sends `: ping` every 20s; 3 missed keep-alive intervals indicate a
/// half-open TCP/mux stream (e.g. laptop sleep, Wi-Fi switch, or NAT drop).
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const REJECTED_INITIAL_BACKOFF: Duration = Duration::from_secs(30);
const REJECTED_MAX_BACKOFF: Duration = Duration::from_secs(300);
const MAX_SSE_LINE_BYTES: usize = 64 * 1024;

struct PeerWorker {
    cancel: watch::Sender<bool>,
    name: Arc<Mutex<String>>,
}

/// Spawn the background remote-peer notification aggregator.
///
/// Terminates cleanly when `shutdown` flips to `true`.
pub fn spawn_remote_notification_aggregator(
    hub: PeerHub,
    notifications: Arc<NotificationHub>,
    mut shutdown: watch::Receiver<bool>,
) {
    tokio::spawn(async move {
        let mut workers: HashMap<String, PeerWorker> = HashMap::new();
        let mut seen_pending_ids: HashSet<String> = HashSet::new();

        loop {
            if *shutdown.borrow() {
                break;
            }
            reconcile_peers(&hub, &notifications, &mut workers, &mut seen_pending_ids).await;

            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = sleep(SYNC_INTERVAL) => {}
            }
        }

        for (_, worker) in workers.drain() {
            let _ = worker.cancel.send(true);
        }
    });
}

async fn reconcile_peers(
    hub: &PeerHub,
    notifications: &Arc<NotificationHub>,
    workers: &mut HashMap<String, PeerWorker>,
    seen_pending_ids: &mut HashSet<String>,
) {
    // 1. Detect newly arrived incoming pairing requests and notify locally.
    let snapshot = hub.list().await;
    if let Some(pending) = snapshot.get("pending").filter(|v| v.is_object()) {
        let role = pending
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if role == "responder"
            && let Some(req_id) = pending.get("id").and_then(serde_json::Value::as_str)
            && seen_pending_ids.insert(req_id.to_string())
        {
            let peer_name = pending
                .get("peer_name")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("新设备");
            let digits = pending
                .get("digits")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let body = if digits.is_empty() {
                "收到新的设备互控配对请求，请确认".to_string()
            } else {
                format!("验证码 {digits}，请在设备管理中确认")
            };
            notifications.publish_local(
                NotificationKind::PeerPairPending,
                format!("配对请求：{peer_name}"),
                body,
                None,
                None,
            );
            if seen_pending_ids.len() > 64 {
                seen_pending_ids.clear();
                seen_pending_ids.insert(req_id.to_string());
            }
        }
    }

    // 2. Reconcile per-peer background SSE workers against paired peers.
    let settings = hub.settings().await;
    let active_ids: HashSet<String> = settings.peers.keys().cloned().collect();
    workers.retain(|peer_id, worker| {
        if active_ids.contains(peer_id) {
            true
        } else {
            let _ = worker.cancel.send(true);
            false
        }
    });

    for (peer_id, peer) in settings.peers {
        let display_name = if peer.alias.trim().is_empty() {
            peer_id.chars().take(8).collect()
        } else {
            peer.alias.clone()
        };
        if let Some(existing) = workers.get(&peer_id) {
            *existing.name.lock().unwrap_or_else(|e| e.into_inner()) = display_name;
            continue;
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let shared_name = Arc::new(Mutex::new(display_name));
        let worker_hub = hub.clone();
        let worker_notifs = notifications.clone();
        let worker_peer_id = peer_id.clone();
        let worker_name = shared_name.clone();
        tokio::spawn(async move {
            run_peer_stream_loop(
                worker_hub,
                worker_notifs,
                worker_peer_id,
                worker_name,
                cancel_rx,
            )
            .await;
        });
        workers.insert(
            peer_id,
            PeerWorker {
                cancel: cancel_tx,
                name: shared_name,
            },
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamExit {
    Disconnected,
    Rejected,
    Cancelled,
}

fn next_backoff_delay(
    exit: StreamExit,
    disconnect_backoff: &mut Duration,
    rejected_backoff: &mut Duration,
) -> Option<Duration> {
    match exit {
        StreamExit::Cancelled => None,
        StreamExit::Rejected => {
            let wait = *rejected_backoff;
            *rejected_backoff = (*rejected_backoff * 2).min(REJECTED_MAX_BACKOFF);
            Some(wait)
        }
        StreamExit::Disconnected => {
            let wait = *disconnect_backoff;
            *disconnect_backoff = (*disconnect_backoff * 2).min(MAX_BACKOFF);
            Some(wait)
        }
    }
}

async fn run_peer_stream_loop(
    hub: PeerHub,
    notifications: Arc<NotificationHub>,
    peer_id: String,
    peer_name: Arc<Mutex<String>>,
    mut cancel: watch::Receiver<bool>,
) {
    let mut last_event_id: Option<String> = None;
    let mut disconnect_backoff = INITIAL_BACKOFF;
    let mut rejected_backoff = REJECTED_INITIAL_BACKOFF;

    loop {
        if *cancel.borrow() {
            break;
        }
        let exit = stream_once(
            &hub,
            &notifications,
            &peer_id,
            &peer_name,
            &mut last_event_id,
            &mut cancel,
            &mut disconnect_backoff,
            &mut rejected_backoff,
        )
        .await;
        let Some(wait) = next_backoff_delay(exit, &mut disconnect_backoff, &mut rejected_backoff)
        else {
            break;
        };
        tokio::select! {
            biased;
            _ = cancel.changed() => {
                if *cancel.borrow() {
                    break;
                }
            }
            _ = sleep(wait) => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_once(
    hub: &PeerHub,
    notifications: &Arc<NotificationHub>,
    peer_id: &str,
    peer_name: &Arc<Mutex<String>>,
    last_event_id: &mut Option<String>,
    cancel: &mut watch::Receiver<bool>,
    disconnect_backoff: &mut Duration,
    rejected_backoff: &mut Duration,
) -> StreamExit {
    let opened = tokio::select! {
        biased;
        _ = cancel.changed() => return StreamExit::Cancelled,
        res = timeout(CONNECT_TIMEOUT, hub.open_stream(peer_id)) => res,
    };
    let (conn, mut stop) = match opened {
        Ok(Ok(pair)) => pair,
        Ok(Err(mink_peer::DialError::Unauthorized(_))) => return StreamExit::Rejected,
        Ok(Err(_)) | Err(_) => return StreamExit::Disconnected,
    };

    let handshake = timeout(
        CONNECT_TIMEOUT,
        hyper::client::conn::http1::handshake(TokioIo::new(conn.io)),
    )
    .await;
    let (mut sender, io) = match handshake {
        Ok(Ok(pair)) => pair,
        _ => return StreamExit::Disconnected,
    };
    let io_task = tokio::spawn(async move {
        let _ = io.await;
    });

    let mut req_builder = Request::builder()
        .method(Method::GET)
        .uri("/api/notifications/stream")
        .header("host", "mink.peer")
        .header("accept", "text/event-stream");
    if let Some(id) = last_event_id.as_deref() {
        req_builder = req_builder.header("last-event-id", id);
    }
    let Ok(req) = req_builder.body(Empty::<Bytes>::new()) else {
        io_task.abort();
        return StreamExit::Disconnected;
    };

    let resp = tokio::select! {
        biased;
        _ = cancel.changed() => {
            io_task.abort();
            return StreamExit::Cancelled;
        }
        _ = stop.changed() => {
            io_task.abort();
            return StreamExit::Disconnected;
        }
        res = timeout(CONNECT_TIMEOUT, sender.send_request(req)) => match res {
            Ok(Ok(resp)) => resp,
            _ => {
                io_task.abort();
                return StreamExit::Disconnected;
            }
        }
    };

    if !resp.status().is_success() {
        io_task.abort();
        return if matches!(resp.status().as_u16(), 403 | 404) {
            StreamExit::Rejected
        } else {
            StreamExit::Disconnected
        };
    }

    // Connected successfully: reset both backoff schedules for future reconnects.
    *disconnect_backoff = INITIAL_BACKOFF;
    *rejected_backoff = REJECTED_INITIAL_BACKOFF;
    let mut body = resp.into_body();
    let mut parser = SseFrameParser::default();

    loop {
        let next_frame = tokio::select! {
            biased;
            _ = cancel.changed() => {
                io_task.abort();
                return StreamExit::Cancelled;
            }
            _ = stop.changed() => {
                io_task.abort();
                return StreamExit::Disconnected;
            }
            frame = timeout(STREAM_IDLE_TIMEOUT, body.frame()) => frame,
        };
        match next_frame {
            Ok(Some(Ok(frame))) => {
                if let Ok(chunk) = frame.into_data() {
                    for ev in parser.push(&chunk) {
                        *last_event_id = Some(ev.id.clone());
                        let name = peer_name.lock().unwrap_or_else(|e| e.into_inner()).clone();
                        notifications.publish_remote(peer_id, &name, ev);
                    }
                }
            }
            Ok(Some(Err(_))) | Ok(None) | Err(_) => {
                io_task.abort();
                return StreamExit::Disconnected;
            }
        }
    }
}

/// Minimal incremental SSE frame parser for `notification` events.
#[derive(Default)]
struct SseFrameParser {
    line_buf: Vec<u8>,
    event_data: String,
    event_id: Option<String>,
}

impl SseFrameParser {
    fn push(&mut self, chunk: &[u8]) -> Vec<NotificationEvent> {
        let mut out = Vec::new();
        for &byte in chunk {
            if byte == b'\n' {
                if self.line_buf.last() == Some(&b'\r') {
                    self.line_buf.pop();
                }
                let line = String::from_utf8_lossy(&self.line_buf).into_owned();
                self.line_buf.clear();
                if let Some(ev) = self.process_line(&line) {
                    out.push(ev);
                }
            } else if self.line_buf.len() < MAX_SSE_LINE_BYTES {
                self.line_buf.push(byte);
            }
        }
        out
    }

    fn process_line(&mut self, line: &str) -> Option<NotificationEvent> {
        if line.is_empty() {
            let data = std::mem::take(&mut self.event_data);
            let id = self.event_id.take();
            if data.is_empty() {
                return None;
            }
            let mut ev: NotificationEvent = serde_json::from_str(&data).ok()?;
            if ev.id.is_empty()
                && let Some(sse_id) = id
            {
                ev.id = sse_id;
            }
            return Some(ev);
        }
        if line.starts_with(':') {
            return None;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            if !self.event_data.is_empty() {
                self.event_data.push('\n');
            }
            self.event_data.push_str(value);
        } else if let Some(rest) = line.strip_prefix("id:") {
            let value = rest.strip_prefix(' ').unwrap_or(rest).trim();
            if !value.is_empty() {
                self.event_id = Some(value.to_string());
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_parser_handles_chunked_frames_and_comments() {
        let ev = NotificationEvent {
            id: "n-1".into(),
            ts: 42,
            kind: NotificationKind::TurnCompleted,
            title: "Demo".into(),
            body: "Done".into(),
            session_id: Some("s1".into()),
            project_key: Some("p1".into()),
            source_peer_id: None,
            source_peer_name: None,
        };
        let frame = format!(
            ": ready\n\nid: n-1\nevent: notification\ndata: {}\n\n: ping\n\n",
            serde_json::to_string(&ev).unwrap()
        );
        let bytes = frame.as_bytes();
        let mut parser = SseFrameParser::default();
        let mut parsed = Vec::new();
        for chunk in bytes.chunks(7) {
            parsed.extend(parser.push(chunk));
        }
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0], ev);
    }

    #[test]
    fn rejected_backoff_grows_exponentially_up_to_five_minutes() {
        let mut disconnect = INITIAL_BACKOFF;
        let mut rejected = REJECTED_INITIAL_BACKOFF;
        let seq: Vec<u64> = (0..6)
            .map(|_| {
                next_backoff_delay(StreamExit::Rejected, &mut disconnect, &mut rejected)
                    .unwrap()
                    .as_secs()
            })
            .collect();
        assert_eq!(seq, vec![30, 60, 120, 240, 300, 300]);
        assert_eq!(disconnect, INITIAL_BACKOFF);
        assert_eq!(
            next_backoff_delay(StreamExit::Cancelled, &mut disconnect, &mut rejected),
            None
        );
    }

    #[tokio::test]
    async fn replace_notification_stream_evicts_old_and_keeps_new_slot() {
        let pool = crate::peer::TieredPool::new();
        let (rx1, guard1) = pool.replace_notification_stream("peer-1");
        assert!(!*rx1.borrow());

        // Second stream for the same peer immediately evicts the stale first stream.
        let (rx2, guard2) = pool.replace_notification_stream("peer-1");
        assert!(*rx1.borrow(), "stale stream must be cancelled on reconnect");
        assert!(!*rx2.borrow(), "replacement stream must remain active");

        // Dropping the old guard must not remove the replacement slot.
        drop(guard1);
        let (rx3, _guard3) = pool.replace_notification_stream("peer-1");
        assert!(
            *rx2.borrow(),
            "dropping stale guard must not break tracking of active replacement stream"
        );
        assert!(!*rx3.borrow());
        drop(guard2);
    }

    #[tokio::test]
    async fn peer_business_allows_notifications_stream_and_filters_remote_events() {
        use crate::api::ApiState;
        use crate::session::registry::Registry;
        use axum::body::Body;
        use tower::ServiceExt;

        let dir = std::env::temp_dir().join(format!(
            "mink-peer-notif-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let registry = Arc::new(Registry::new(dir.clone(), "flash".into(), 2));
        let (shutdown, _) = watch::channel(false);
        let state = Arc::new(ApiState {
            registry: registry.clone(),
            cwd: dir.clone(),
            shutdown: shutdown.clone(),
        });
        let router = crate::peer::business(state, "boot-1".into());
        let (replace_tx, replace_rx) = watch::channel(false);

        let mut req = Request::builder()
            .method(Method::GET)
            .uri("/api/notifications/stream")
            .body(Body::empty())
            .unwrap();
        req.extensions_mut().insert(replace_rx);

        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);

        // Publish one remote event (must be filtered out) and one local event (must be delivered).
        registry.notifications().publish_remote(
            "other-peer",
            "Other",
            NotificationEvent {
                id: "n-other".into(),
                ts: 1,
                kind: NotificationKind::TurnCompleted,
                title: "LoopTest".into(),
                body: "Must not rebroadcast".into(),
                session_id: Some("s-other".into()),
                project_key: Some("p-other".into()),
                source_peer_id: None,
                source_peer_name: None,
            },
        );
        let local_ev = registry.notifications().publish_local(
            NotificationKind::TurnCompleted,
            "LocalTask",
            "Finished",
            Some("s-local".into()),
            Some("p-local".into()),
        );

        let mut body = resp.into_body();
        let mut collected = String::new();
        while let Ok(Some(Ok(frame))) = timeout(Duration::from_secs(2), body.frame()).await {
            if let Ok(chunk) = frame.into_data() {
                collected.push_str(&String::from_utf8_lossy(&chunk));
                if collected.contains(&local_ev.id) {
                    // Trigger replacement cancellation and ensure stream ends immediately.
                    let _ = replace_tx.send(true);
                    break;
                }
            }
        }
        assert!(
            collected.contains(&local_ev.id),
            "expected local event in stream: {collected}"
        );
        assert!(
            !collected.contains("LoopTest"),
            "remote aggregated events must never be re-broadcast: {collected}"
        );
        let tail = timeout(Duration::from_secs(2), body.frame()).await;
        assert!(
            matches!(tail, Ok(None)),
            "stream must terminate promptly after replacement cancellation"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
