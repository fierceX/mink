//! REST + SSE notification endpoints.
//!
//! - `GET /api/notifications`: recent notifications (local + remote peers).
//! - `GET /api/notifications/stream`: live SSE stream for local web clients.
//! - `peer_notifications_stream`: local-only SSE stream exposed to authorized
//!   remote peers, with replacement cancellation so reconnects evict stale
//!   streams instead of hitting a 429 deadlock.

use super::*;
use crate::notifications::NotificationEvent;
use axum::http::HeaderMap;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures::stream::Stream;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;

#[derive(Default, Deserialize)]
pub(super) struct NotificationsQuery {
    since: Option<String>,
    limit: Option<usize>,
}

fn since_from_req(headers: &HeaderMap, query: &NotificationsQuery) -> Option<String> {
    query
        .since
        .as_deref()
        .or_else(|| headers.get("last-event-id").and_then(|v| v.to_str().ok()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn to_sse_event(ev: &NotificationEvent) -> Option<Event> {
    let json = serde_json::to_string(ev).ok()?;
    Some(
        Event::default()
            .id(ev.id.clone())
            .event("notification")
            .data(json),
    )
}

pub(super) async fn list_notifications(
    State(state): State<Arc<ApiState>>,
    Query(query): Query<NotificationsQuery>,
) -> ApiResponse {
    let limit = query.limit.unwrap_or(50);
    let items = state
        .registry
        .notifications()
        .recent(query.since.as_deref(), limit);
    ApiResponse::ok(json!({ "notifications": items }))
}

pub(super) async fn stream_notifications(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    Query(query): Query<NotificationsQuery>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let since = since_from_req(&headers, &query);
    build_sse_stream(state, since, false, None)
}

/// Remote-peer notification stream: emits **local-only** events (`source_peer_id.is_none()`)
/// so peer-to-peer aggregation never creates broadcast loops, and honors an
/// optional replacement cancellation channel so a reconnecting peer immediately
/// closes any lingering zombie stream.
#[cfg(feature = "peer")]
pub(crate) async fn peer_notifications_stream(
    State(state): State<Arc<ApiState>>,
    headers: HeaderMap,
    Query(query): Query<NotificationsQuery>,
    replace_rx: Option<axum::Extension<tokio::sync::watch::Receiver<bool>>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let since = since_from_req(&headers, &query);
    build_sse_stream(state, since, true, replace_rx.map(|e| e.0))
}

fn build_sse_stream(
    state: Arc<ApiState>,
    since: Option<String>,
    local_only: bool,
    mut replace_rx: Option<tokio::sync::watch::Receiver<bool>>,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let hub = state.registry.notifications().clone();
    // Subscribe BEFORE reading backlog so events published during handshake are
    // never lost (duplicate IDs are filtered below).
    let mut rx = hub.subscribe();
    let mut shutdown = state.shutdown.subscribe();
    let backlog = if since.is_some() {
        if local_only {
            hub.recent_local(since.as_deref(), 50)
        } else {
            hub.recent(since.as_deref(), 50)
        }
    } else {
        Vec::new()
    };

    let stream = async_stream::stream! {
        let mut sent_ids = std::collections::HashSet::with_capacity(backlog.len() + 8);
        // Send an initial comment immediately so HTTP response headers flush
        // right away (preventing reverse proxy / peer forward 60s header timeout).
        yield Ok(Event::default().comment("ready"));
        for ev in backlog {
            sent_ids.insert(ev.id.clone());
            if let Some(frame) = to_sse_event(&ev) {
                yield Ok(frame);
            }
        }
        loop {
            if *shutdown.borrow() {
                break;
            }
            if let Some(ref rx_cancel) = replace_rx
                && *rx_cancel.borrow()
            {
                break;
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                _ = async {
                    if let Some(ref mut rx_cancel) = replace_rx {
                        let _ = rx_cancel.changed().await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    if replace_rx.as_ref().is_some_and(|r| *r.borrow()) {
                        break;
                    }
                }
                received = rx.recv() => {
                    match received {
                        Ok(ev) => {
                            if local_only && ev.source_peer_id.is_some() {
                                continue;
                            }
                            if !sent_ids.insert(ev.id.clone()) {
                                continue;
                            }
                            if sent_ids.len() > 256 {
                                sent_ids.clear();
                                sent_ids.insert(ev.id.clone());
                            }
                            if let Some(frame) = to_sse_event(&ev) {
                                yield Ok(frame);
                            }
                        }
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break,
                    }
                }
            }
        }
    };

    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(20))
            .text("ping"),
    )
}
