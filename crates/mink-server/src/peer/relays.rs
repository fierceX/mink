//! Multi-relay management handlers (local loopback + authorized remote peer)
//! with dual-end intersection anti-lockout and 15-second two-phase commit rollback.

use crate::api::ApiResponse;
use axum::{
    Extension, Json,
    extract::{Path, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};
use mink_peer::{
    MAX_ENABLED_RELAYS, MAX_STORED_RELAYS, PeerHub, RelayEndpoint, RelaySelectionMode, RouteKind,
    RoutePolicy, Settings, canonical_relay_fp, default_relay_id, default_relay_name, random,
    sanitize_alias, validate_relay_url, validate_spki_pin_sha256,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};

pub const DEFAULT_COMMIT_TIMEOUT: Duration = Duration::from_secs(15);

fn deserialize_nullable<'de, D, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn ok(v: Value) -> Response {
    let mut resp = ApiResponse {
        code: 200,
        message: String::new(),
        data: v,
    }
    .into_response();
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    resp
}

fn err(code: u16, msg: &str) -> Response {
    ApiResponse::err(code, msg).into_response()
}

#[derive(Clone, Debug)]
pub(crate) struct InboundRoute(pub(crate) RouteKind);

struct PendingCommit {
    token: String,
    previous: Settings,
    staged: Settings,
    active_fp: String,
    surviving_fps: HashSet<String>,
    applied: bool,
    cancel: watch::Sender<()>,
}

#[derive(Clone)]
pub(crate) struct RelayManager {
    pub(crate) hub: PeerHub,
    pub(crate) changes: Arc<Mutex<()>>,
    pending_commit: Arc<Mutex<Option<PendingCommit>>>,
    commit_timeout: Duration,
}

impl RelayManager {
    pub(crate) fn new(hub: PeerHub, changes: Arc<Mutex<()>>) -> Self {
        Self::with_commit_timeout(hub, changes, DEFAULT_COMMIT_TIMEOUT)
    }

    pub(crate) fn with_commit_timeout(
        hub: PeerHub,
        changes: Arc<Mutex<()>>,
        commit_timeout: Duration,
    ) -> Self {
        Self {
            hub,
            changes,
            pending_commit: Arc::new(Mutex::new(None)),
            commit_timeout,
        }
    }

    pub(crate) async fn relay_view(&self) -> Value {
        let settings = self.hub.settings().await;
        let pub_view = settings.public_view();
        let statuses = self.hub.relay_statuses().await;
        let has_pending = self.pending_commit.lock().await.is_some();
        json!({
            "enabled": settings.enabled,
            "allow_incoming": settings.allow_incoming,
            "route_policy": settings.route_policy,
            "relay": pub_view["relay"],
            "relay_statuses": statuses,
            "pending_commit": has_pending,
            "max_stored": MAX_STORED_RELAYS,
            "max_enabled": MAX_ENABLED_RELAYS,
        })
    }

    async fn has_pending_commit(&self) -> bool {
        self.pending_commit.lock().await.is_some()
    }

    /// Evaluates anti-lockout rules and either applies immediately (persisted) or
    /// stages a 15-second two-phase commit with automatic rollback.
    async fn apply_change(
        &self,
        previous: Settings,
        next: Settings,
        inbound_route: Option<&RouteKind>,
        caller_fps: &[String],
    ) -> Result<Value, (u16, String)> {
        if self.has_pending_commit().await {
            return Err((
                409,
                "存在待确认的中继变更，请等待确认完成或自动回滚后再试".into(),
            ));
        }

        let active_relay_fp = match inbound_route {
            Some(RouteKind::Relay { endpoint, .. }) => canonical_relay_fp(endpoint),
            _ => None,
        };

        let destructive = active_relay_fp
            .as_deref()
            .is_some_and(|fp| is_destructive_to_active_relay(&previous, &next, fp));

        if !destructive {
            self.hub
                .configure(Some(next))
                .await
                .map_err(|e| (503, format!("无法保存中继设置：{e}")))?;
            let mut view = self.relay_view().await;
            view["committed"] = json!(true);
            return Ok(view);
        }

        // Destructive remote change over a relay stream:
        // 1) Require non-empty intersection of (remote surviving connected relays ∩ caller connected relays).
        let remote_statuses = self.hub.relay_statuses().await;
        let surviving_fps = surviving_connected_fps(&previous, &next, &remote_statuses);
        let caller_set: HashSet<&str> = caller_fps.iter().map(String::as_str).collect();
        let has_common = surviving_fps
            .iter()
            .any(|fp| caller_set.contains(fp.as_str()));
        if !has_common {
            return Err((
                409,
                "为防止远端失联，操作已拒绝：变更后两端没有共同的已连接备用中继（请先确保两端同时连通另一组中继，或在局域网直连下操作）".into(),
            ));
        }

        // 2) Arm the dead-man's switch and apply the staged config right after this HTTP
        // response flushes over the soon-to-be-closed active relay stream.
        let active_fp = active_relay_fp.unwrap_or_default();
        let surviving_set: HashSet<String> = surviving_fps.into_iter().collect();
        let commit_token = random();
        let (cancel_tx, mut cancel_rx) = watch::channel(());
        let staged_pub = next.public_view();
        let staged_route_policy = next.route_policy;
        let staged_enabled = next.enabled;
        let staged_allow_incoming = next.allow_incoming;
        {
            let mut guard = self.pending_commit.lock().await;
            *guard = Some(PendingCommit {
                token: commit_token.clone(),
                previous,
                staged: next,
                active_fp,
                surviving_fps: surviving_set,
                applied: false,
                cancel: cancel_tx,
            });
        }

        let mgr = self.clone();
        let token_for_timer = commit_token.clone();
        let timeout = self.commit_timeout;
        tokio::spawn(async move {
            // Brief grace delay so the HTTP 200 carrying `commit_token` flushes cleanly
            // before the active relay's inbound mux is torn down.
            tokio::select! {
                _ = cancel_rx.changed() => return,
                _ = tokio::time::sleep(Duration::from_millis(80)) => {}
            }
            {
                let _lock = mgr.changes.lock().await;
                let staged_pair = {
                    let guard = mgr.pending_commit.lock().await;
                    guard
                        .as_ref()
                        .filter(|p| p.token == token_for_timer && !p.applied)
                        .map(|p| (p.staged.clone(), p.previous.clone()))
                };
                let Some((staged, previous)) = staged_pair else {
                    return;
                };
                match mgr.hub.configure_staged(staged).await {
                    Ok(()) => {
                        let mut guard = mgr.pending_commit.lock().await;
                        if let Some(p) = guard.as_mut()
                            && p.token == token_for_timer
                        {
                            p.applied = true;
                        } else {
                            return;
                        }
                    }
                    Err(_) => {
                        {
                            let mut guard = mgr.pending_commit.lock().await;
                            if guard.as_ref().is_some_and(|p| p.token == token_for_timer) {
                                guard.take();
                            }
                        }
                        let _ = mgr.hub.configure_staged(previous).await;
                        return;
                    }
                }
            }

            tokio::select! {
                _ = cancel_rx.changed() => return,
                _ = tokio::time::sleep(timeout) => {}
            }
            let _lock = mgr.changes.lock().await;
            let rollback = {
                let mut guard = mgr.pending_commit.lock().await;
                if guard.as_ref().is_some_and(|p| p.token == token_for_timer) {
                    guard.take().map(|p| p.previous)
                } else {
                    None
                }
            };
            if let Some(prev) = rollback {
                let _ = mgr.hub.configure_staged(prev).await;
            }
        });

        let statuses = self.hub.relay_statuses().await;
        Ok(json!({
            "committed": false,
            "commit_token": commit_token,
            "expires_in_secs": self.commit_timeout.as_secs().max(1),
            "enabled": staged_enabled,
            "allow_incoming": staged_allow_incoming,
            "route_policy": staged_route_policy,
            "relay": staged_pub["relay"],
            "relay_statuses": statuses,
            "pending_commit": true,
            "max_stored": MAX_STORED_RELAYS,
            "max_enabled": MAX_ENABLED_RELAYS,
        }))
    }

    pub(crate) async fn commit_staged(
        &self,
        token: &str,
        inbound_route: Option<&RouteKind>,
    ) -> Result<Value, (u16, String)> {
        let _lock = self.changes.lock().await;
        // Validate token, applied state, and inbound route BEFORE consuming pending_commit
        // so early or old-relay commits cannot bypass the dead-man's switch and can be retried.
        {
            let guard = self.pending_commit.lock().await;
            let Some(p) = guard.as_ref().filter(|p| p.token == token) else {
                return Err((409, "确认令牌无效或已超时自动回滚".into()));
            };
            if !p.applied {
                return Err((409, "变更尚未切换生效，请稍候经由备用链路重试确认".into()));
            }
            if let Some(RouteKind::Relay { endpoint, .. }) = inbound_route {
                let commit_fp = canonical_relay_fp(endpoint);
                let allowed = commit_fp
                    .as_deref()
                    .is_some_and(|fp| fp != p.active_fp && p.surviving_fps.contains(fp));
                if !allowed {
                    return Err((
                        409,
                        "确认请求必须经由局域网或存活的备用中继到达，不能复用即将断开的旧中继"
                            .into(),
                    ));
                }
            }
        }
        let Some(pending) = self.pending_commit.lock().await.take() else {
            return Err((409, "确认令牌无效或已超时自动回滚".into()));
        };
        pending.cancel.send_replace(());
        if let Err(e) = self.hub.persist_current_settings().await {
            let _ = self.hub.configure_staged(pending.previous).await;
            return Err((503, format!("无法持久化中继配置，已回滚：{e}")));
        }
        let mut view = self.relay_view().await;
        view["committed"] = json!(true);
        Ok(view)
    }
}

fn endpoint_conn_unchanged(a: &RelayEndpoint, b: &RelayEndpoint) -> bool {
    a.url == b.url && a.token == b.token && a.spki_pin_sha256 == b.spki_pin_sha256
}

fn is_destructive_to_active_relay(previous: &Settings, next: &Settings, active_fp: &str) -> bool {
    if !next.enabled
        || !next.allow_incoming
        || !next.relay.enabled
        || !next.relay.allow_incoming
        || next.route_policy == RoutePolicy::LanOnly
    {
        return true;
    }
    let prev_norm = previous.relay.normalized();
    let next_norm = next.relay.normalized();
    let Some(old_ep) = prev_norm
        .endpoints
        .iter()
        .find(|e| canonical_relay_fp(&e.url).as_deref() == Some(active_fp))
    else {
        return true;
    };
    let Some(new_ep) = next_norm
        .endpoints
        .iter()
        .find(|e| canonical_relay_fp(&e.url).as_deref() == Some(active_fp))
    else {
        return true;
    };
    !new_ep.enabled || !endpoint_conn_unchanged(old_ep, new_ep)
}

fn surviving_connected_fps(
    previous: &Settings,
    next: &Settings,
    statuses: &[mink_peer::RelayNodeStatus],
) -> Vec<String> {
    if !next.enabled
        || !next.allow_incoming
        || !next.relay.enabled
        || !next.relay.allow_incoming
        || next.route_policy == RoutePolicy::LanOnly
    {
        return Vec::new();
    }
    let prev_norm = previous.relay.normalized();
    let next_norm = next.relay.normalized();
    let mut surviving = Vec::new();
    for st in statuses {
        if !st.enabled || !st.connected {
            continue;
        }
        let Some(fp) = &st.fp else { continue };
        let Some(old_ep) = prev_norm
            .endpoints
            .iter()
            .find(|e| canonical_relay_fp(&e.url).as_deref() == Some(fp.as_str()))
        else {
            continue;
        };
        let Some(new_ep) = next_norm
            .endpoints
            .iter()
            .find(|e| canonical_relay_fp(&e.url).as_deref() == Some(fp.as_str()))
        else {
            continue;
        };
        if new_ep.enabled && endpoint_conn_unchanged(old_ep, new_ep) {
            surviving.push(fp.clone());
        }
    }
    surviving
}

fn parse_caller_fps(headers: &HeaderMap, body_fps: Option<&[String]>) -> Vec<String> {
    if let Some(hdr) = headers
        .get("x-mink-caller-relay-fps")
        .and_then(|v| v.to_str().ok())
    {
        let parsed: Vec<String> = hdr
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    body_fps.map(|s| s.to_vec()).unwrap_or_default()
}

pub(crate) async fn get_relays(State(m): State<RelayManager>) -> Response {
    ok(m.relay_view().await)
}

#[derive(Deserialize)]
pub(crate) struct PolicyPatch {
    pub(crate) enabled: Option<bool>,
    pub(crate) allow_incoming: Option<bool>,
    pub(crate) route_policy: Option<RoutePolicy>,
    pub(crate) mode: Option<RelaySelectionMode>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub(crate) preferred_id: Option<Option<String>>,
    pub(crate) order: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) caller_relay_fps: Option<Vec<String>>,
}

pub(crate) async fn patch_policy(
    State(m): State<RelayManager>,
    headers: HeaderMap,
    route: Option<Extension<InboundRoute>>,
    Json(body): Json<PolicyPatch>,
) -> Response {
    let _lock = m.changes.lock().await;
    let previous = m.hub.settings().await;
    let mut next = previous.clone();
    next.relay.normalize();

    if let Some(v) = body.enabled {
        next.relay.enabled = v;
        if v && !next.enabled {
            next.enabled = true;
        }
    }
    if let Some(v) = body.allow_incoming {
        next.relay.allow_incoming = v;
    }
    if let Some(v) = body.route_policy {
        next.route_policy = v;
    }
    if let Some(v) = body.mode {
        next.relay.mode = v;
    }
    if let Some(pref) = body.preferred_id {
        match pref.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => {
                if !next.relay.endpoints.iter().any(|e| e.id == id) {
                    return err(400, "指定的优先中继不存在");
                }
                next.relay.preferred_id = Some(id.to_owned());
            }
            None => next.relay.preferred_id = None,
        }
    }
    if let Some(order) = body.order {
        let mut by_id: BTreeMap<String, RelayEndpoint> = next
            .relay
            .endpoints
            .drain(..)
            .map(|e| (e.id.clone(), e))
            .collect();
        let mut reordered = Vec::with_capacity(by_id.len());
        for id in order {
            if let Some(ep) = by_id.remove(&id) {
                reordered.push(ep);
            }
        }
        // Keep any unspecified endpoints at the tail so reorder never silently drops entries.
        reordered.extend(by_id.into_values());
        next.relay.endpoints = reordered;
    }

    if let Err(e) = next.relay.validate_and_canonicalize() {
        return err(400, &format!("{e}"));
    }
    let caller_fps = parse_caller_fps(&headers, body.caller_relay_fps.as_deref());
    match m
        .apply_change(previous, next, route.as_ref().map(|r| &r.0.0), &caller_fps)
        .await
    {
        Ok(v) => ok(v),
        Err((code, msg)) => err(code, &msg),
    }
}

#[derive(Deserialize)]
pub(crate) struct CreateRelayBody {
    pub(crate) name: Option<String>,
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
    #[serde(default)]
    pub(crate) token: Option<String>,
    #[serde(default)]
    pub(crate) spki_pin_sha256: Option<String>,
    #[serde(default)]
    pub(crate) set_preferred: Option<bool>,
}

pub(crate) async fn create_relay(
    State(m): State<RelayManager>,
    headers: HeaderMap,
    route: Option<Extension<InboundRoute>>,
    Json(body): Json<CreateRelayBody>,
) -> Response {
    let _lock = m.changes.lock().await;
    let previous = m.hub.settings().await;
    let mut next = previous.clone();
    next.relay.normalize();

    let canonical = match validate_relay_url(&body.url) {
        Ok(u) => u,
        Err(e) => return err(400, &format!("中继地址无效：{e}")),
    };
    if next.relay.endpoints.iter().any(|e| e.url == canonical) {
        return err(409, "该中继地址已存在");
    }
    if next.relay.endpoints.len() >= MAX_STORED_RELAYS {
        return err(400, &format!("中继配置最多保存 {MAX_STORED_RELAYS} 组"));
    }
    let pin = match body
        .spki_pin_sha256
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match validate_spki_pin_sha256(raw) {
            Ok(clean) => Some(clean),
            Err(e) => return err(400, &format!("SPKI 指纹无效：{e}")),
        },
        None => None,
    };
    let enabled = body.enabled.unwrap_or(true);
    let mut id = default_relay_id(&canonical);
    while next.relay.endpoints.iter().any(|e| e.id == id) {
        id = format!("r_{}", &random()[..12]);
    }
    let name = body
        .name
        .as_deref()
        .and_then(sanitize_alias)
        .unwrap_or_else(|| default_relay_name(&canonical));

    next.relay.endpoints.push(RelayEndpoint {
        id: id.clone(),
        name,
        enabled,
        provider: "mink-relay".into(),
        url: canonical,
        token: body.token.unwrap_or_default().trim().to_owned(),
        spki_pin_sha256: pin,
        extra: BTreeMap::new(),
    });
    if body.set_preferred == Some(true) {
        next.relay.preferred_id = Some(id.clone());
    }
    if let Err(e) = next.relay.validate_and_canonicalize() {
        return err(400, &format!("{e}"));
    }
    let caller_fps = parse_caller_fps(&headers, None);
    match m
        .apply_change(previous, next, route.as_ref().map(|r| &r.0.0), &caller_fps)
        .await
    {
        Ok(mut v) => {
            v["created_id"] = json!(id);
            ok(v)
        }
        Err((code, msg)) => err(code, &msg),
    }
}

#[derive(Deserialize)]
pub(crate) struct UpdateRelayBody {
    pub(crate) name: Option<String>,
    pub(crate) url: Option<String>,
    pub(crate) enabled: Option<bool>,
    pub(crate) token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub(crate) spki_pin_sha256: Option<Option<String>>,
    #[serde(default)]
    pub(crate) caller_relay_fps: Option<Vec<String>>,
}

pub(crate) async fn update_relay(
    State(m): State<RelayManager>,
    Path(id): Path<String>,
    headers: HeaderMap,
    route: Option<Extension<InboundRoute>>,
    Json(body): Json<UpdateRelayBody>,
) -> Response {
    let _lock = m.changes.lock().await;
    let previous = m.hub.settings().await;
    let mut next = previous.clone();
    next.relay.normalize();

    let Some(ep) = next.relay.endpoints.iter_mut().find(|e| e.id == id) else {
        return err(404, "中继配置不存在");
    };
    if let Some(raw_name) = body.name {
        let Some(clean) = sanitize_alias(&raw_name) else {
            return err(400, "中继名称不能为空");
        };
        ep.name = clean;
    }
    if let Some(raw_url) = body.url {
        match validate_relay_url(&raw_url) {
            Ok(canonical) => ep.url = canonical,
            Err(e) => return err(400, &format!("中继地址无效：{e}")),
        }
    }
    if let Some(en) = body.enabled {
        ep.enabled = en;
    }
    if let Some(tok) = body.token {
        ep.token = tok.trim().to_owned();
    }
    if let Some(pin_opt) = body.spki_pin_sha256 {
        ep.spki_pin_sha256 = match pin_opt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => match validate_spki_pin_sha256(raw) {
                Ok(clean) => Some(clean),
                Err(e) => return err(400, &format!("SPKI 指纹无效：{e}")),
            },
            None => None,
        };
    }
    if body.enabled == Some(false) && next.relay.endpoints.iter().all(|e| !e.enabled) {
        next.relay.enabled = false;
    }

    if let Err(e) = next.relay.validate_and_canonicalize() {
        return err(400, &format!("{e}"));
    }
    let caller_fps = parse_caller_fps(&headers, body.caller_relay_fps.as_deref());
    match m
        .apply_change(previous, next, route.as_ref().map(|r| &r.0.0), &caller_fps)
        .await
    {
        Ok(v) => ok(v),
        Err((code, msg)) => err(code, &msg),
    }
}

pub(crate) async fn delete_relay(
    State(m): State<RelayManager>,
    Path(id): Path<String>,
    headers: HeaderMap,
    route: Option<Extension<InboundRoute>>,
) -> Response {
    let _lock = m.changes.lock().await;
    let previous = m.hub.settings().await;
    let mut next = previous.clone();
    next.relay.normalize();

    let before = next.relay.endpoints.len();
    next.relay.endpoints.retain(|e| e.id != id);
    if next.relay.endpoints.len() == before {
        return err(404, "中继配置不存在");
    }
    if next.relay.preferred_id.as_deref() == Some(id.as_str()) {
        next.relay.preferred_id = None;
    }
    if next.relay.endpoints.iter().all(|e| !e.enabled) {
        next.relay.enabled = false;
    }
    if let Err(e) = next.relay.validate_and_canonicalize() {
        return err(400, &format!("{e}"));
    }
    let caller_fps = parse_caller_fps(&headers, None);
    match m
        .apply_change(previous, next, route.as_ref().map(|r| &r.0.0), &caller_fps)
        .await
    {
        Ok(v) => ok(v),
        Err((code, msg)) => err(code, &msg),
    }
}

#[derive(Deserialize)]
pub(crate) struct UpsertRelayItem {
    pub(crate) name: Option<String>,
    pub(crate) url: String,
    pub(crate) enabled: Option<bool>,
    pub(crate) token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub(crate) spki_pin_sha256: Option<Option<String>>,
}

#[derive(Deserialize)]
pub(crate) struct UpsertRelaysBody {
    pub(crate) endpoints: Vec<UpsertRelayItem>,
    #[serde(default)]
    pub(crate) enable_relay: Option<bool>,
    #[serde(default)]
    pub(crate) caller_relay_fps: Option<Vec<String>>,
}

/// Incremental merge by canonical URL: inserts new relays and updates non-empty
/// fields of matching URLs without deleting any existing unrelated relays.
pub(crate) async fn upsert_relays(
    State(m): State<RelayManager>,
    headers: HeaderMap,
    route: Option<Extension<InboundRoute>>,
    Json(body): Json<UpsertRelaysBody>,
) -> Response {
    if body.endpoints.is_empty() {
        return err(400, "未提供需要同步的中继配置");
    }
    let _lock = m.changes.lock().await;
    let previous = m.hub.settings().await;
    let mut next = previous.clone();
    next.relay.normalize();

    let mut added = 0usize;
    let mut updated = 0usize;
    for item in &body.endpoints {
        let pin_ref = item.spki_pin_sha256.as_ref().map(|inner| inner.as_deref());
        // Preserve existing token if caller omits or passes None.
        let tok_ref = item.token.as_deref();
        match next.relay.upsert_by_url(
            item.name.as_deref(),
            &item.url,
            item.enabled,
            tok_ref,
            pin_ref,
        ) {
            Ok((_, true)) => added += 1,
            Ok((_, false)) => updated += 1,
            Err(e) => return err(400, &format!("同步中继失败：{e}")),
        }
    }
    if body.enable_relay == Some(true) {
        next.relay.enabled = true;
        if !next.enabled {
            next.enabled = true;
        }
    }
    if let Err(e) = next.relay.validate_and_canonicalize() {
        return err(400, &format!("{e}"));
    }
    let caller_fps = parse_caller_fps(&headers, body.caller_relay_fps.as_deref());
    match m
        .apply_change(previous, next, route.as_ref().map(|r| &r.0.0), &caller_fps)
        .await
    {
        Ok(mut v) => {
            v["added"] = json!(added);
            v["updated"] = json!(updated);
            ok(v)
        }
        Err((code, msg)) => err(code, &msg),
    }
}

#[derive(Deserialize)]
pub(crate) struct CommitBody {
    pub(crate) commit_token: String,
}

pub(crate) async fn commit_relay_change(
    State(m): State<RelayManager>,
    route: Option<Extension<InboundRoute>>,
    Json(body): Json<CommitBody>,
) -> Response {
    match m
        .commit_staged(body.commit_token.trim(), route.as_ref().map(|r| &r.0.0))
        .await
    {
        Ok(v) => ok(v),
        Err((code, msg)) => err(code, &msg),
    }
}

#[derive(Deserialize, Default)]
pub(crate) struct TestRelaysBody {
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) all: bool,
    pub(crate) url: Option<String>,
    pub(crate) token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    pub(crate) spki_pin_sha256: Option<Option<String>>,
}

pub(crate) async fn test_relays(
    State(m): State<RelayManager>,
    body: Option<Json<TestRelaysBody>>,
) -> Response {
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let stored = m.hub.settings().await.relay.normalized();

    if req.all {
        let mut tasks = Vec::with_capacity(stored.endpoints.len());
        for ep in stored.endpoints {
            let hub = m.hub.clone();
            tasks.push(tokio::spawn(async move {
                match hub
                    .test_relay_endpoint(&ep.url, &ep.token, ep.spki_pin_sha256.as_deref())
                    .await
                {
                    Ok(ms) => json!({
                        "id": ep.id,
                        "ok": true,
                        "latency_ms": ms,
                    }),
                    Err(e) => json!({
                        "id": ep.id,
                        "ok": false,
                        "error": e.to_string(),
                    }),
                }
            }));
        }
        let mut results = Vec::with_capacity(tasks.len());
        for t in tasks {
            if let Ok(r) = t.await {
                results.push(r);
            }
        }
        return ok(json!({ "results": results }));
    }

    let base = if let Some(id) = req.id.as_deref() {
        let Some(ep) = stored.endpoints.iter().find(|e| e.id == id) else {
            return err(404, "中继配置不存在");
        };
        Some(ep.clone())
    } else if req.url.is_none() {
        stored.primary_endpoint().cloned()
    } else {
        None
    };

    let url_raw = req
        .url
        .or_else(|| base.as_ref().map(|e| e.url.clone()))
        .unwrap_or_default();
    let canonical = match validate_relay_url(&url_raw) {
        Ok(u) => u,
        Err(e) => return err(400, &format!("中继地址无效：{e}")),
    };
    let stored_match = base
        .as_ref()
        .or_else(|| stored.endpoints.iter().find(|e| e.url == canonical));
    let token = match req.token {
        Some(t) => t.trim().to_owned(),
        None => stored_match.map(|e| e.token.clone()).unwrap_or_default(),
    };
    let spki = match req.spki_pin_sha256 {
        Some(Some(raw)) if !raw.trim().is_empty() => match validate_spki_pin_sha256(&raw) {
            Ok(clean) => Some(clean),
            Err(e) => return err(400, &format!("SPKI 指纹无效：{e}")),
        },
        Some(_) => None,
        None => stored_match.and_then(|e| e.spki_pin_sha256.clone()),
    };

    match m
        .hub
        .test_relay_endpoint(&canonical, &token, spki.as_deref())
        .await
    {
        Ok(latency_ms) => ok(json!({ "ok": true, "latency_ms": latency_ms })),
        Err(e) => err(502, &format!("中继连接测试失败：{e}")),
    }
}
