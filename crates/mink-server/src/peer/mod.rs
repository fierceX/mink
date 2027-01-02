//! A loopback-only management API and a separate authenticated LAN listener.
pub(crate) mod exec_dispatcher;
pub(crate) mod exec_protocol;
pub(crate) mod exec_server;
pub(crate) mod mount_tools;
pub mod notifications;
pub(crate) mod relays;

use crate::api::{self, ApiResponse, ApiState};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{
        Method,
        header::{CONTENT_TYPE, HOST},
    },
    response::{IntoResponse, Response},
    routing::{get, patch, post},
};
use hyper_util::rt::TokioIo;
use mink_peer::{
    DialError, MAX_SHARED_WORKSPACES, PeerHub, PeerTransport, RelaySelectionMode, RoutePolicy,
    SharedWorkspace, default_share_id, random, sanitize_alias, validate_relay_url,
    validate_spki_pin_sha256,
};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::time::timeout;

fn deserialize_nullable<'de, D, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[derive(Clone)]
struct Local {
    hub: PeerHub,
    changes: Arc<tokio::sync::Mutex<()>>,
    port: u16,
    home: PathBuf,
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

#[cfg(test)]
pub(crate) fn business(state: Arc<ApiState>, boot: String) -> Router {
    business_with_hub(state, boot, None)
}

#[cfg(test)]
pub(crate) fn business_with_hub(
    state: Arc<ApiState>,
    boot: String,
    hub: Option<PeerHub>,
) -> Router {
    let relay_mgr = hub
        .clone()
        .map(|h| relays::RelayManager::new(h, Default::default()));
    business_with_hub_and_relays(state, boot, hub, relay_mgr)
}

pub(crate) fn business_with_hub_and_relays(
    state: Arc<ApiState>,
    boot: String,
    hub: Option<PeerHub>,
    relay_mgr: Option<relays::RelayManager>,
) -> Router {
    let mut router = api::peer_business(state.clone());
    if let Some(mgr) = relay_mgr {
        let peer_relay_routes = Router::new()
            .route(
                "/api/peer-relays",
                get(relays::get_relays).post(relays::create_relay),
            )
            .route("/api/peer-relays/policy", patch(relays::patch_policy))
            .route("/api/peer-relays/test", post(relays::test_relays))
            .route("/api/peer-relays/upsert", post(relays::upsert_relays))
            .route("/api/peer-relays/commit", post(relays::commit_relay_change))
            .route(
                "/api/peer-relays/{id}",
                patch(relays::update_relay).delete(relays::delete_relay),
            )
            .with_state(mgr);
        router = router.merge(peer_relay_routes);
    }
    if let Some(h) = hub.clone() {
        let exec_pool = exec_server::ExecExecutorPool::with_registry(state.registry.clone());
        exec_pool.spawn_revocation_watcher(h.clone(), state.shutdown.subscribe());
        router = router.merge(exec_server::exec_routes(h, exec_pool));
    }
    router
        .layer(axum::Extension(boot.clone()))
        .layer(axum::middleware::from_fn_with_state(boot.clone(), guard))
        .route(
            "/status",
            get(
                move |control_allowed: Option<
                    axum::Extension<exec_server::StatusControlAllowed>,
                >| async move {
                    let lan_addrs = match &hub {
                        Some(h) => h.local_lan_api_addrs().await,
                        None => Vec::new(),
                    };
                    let expose_cwd = control_allowed.map(|ext| ext.0.0).unwrap_or(true);
                    if expose_cwd {
                        ok(json!({
                            "boot_id": boot,
                            "cwd": state.cwd,
                            "lan_addrs": lan_addrs,
                        }))
                    } else {
                        ok(json!({
                            "boot_id": boot,
                            "lan_addrs": lan_addrs,
                        }))
                    }
                },
            ),
        )
}

pub async fn mount(app: Router, state: Arc<ApiState>, home: PathBuf, port: u16) -> Router {
    mount_managed(app, state, home, port).await.0
}

pub struct PeerShutdown(Option<PeerHub>);
impl PeerShutdown {
    pub fn none() -> Self {
        Self(None)
    }
    pub async fn close(self) {
        if let Some(h) = self.0 {
            h.close().await
        }
    }
}

type NotificationStreamMap = Arc<
    std::sync::Mutex<std::collections::HashMap<String, (u64, tokio::sync::watch::Sender<bool>)>>,
>;

struct NotifSlotGuard {
    map: NotificationStreamMap,
    remote: String,
    generation: u64,
}

impl Drop for NotifSlotGuard {
    fn drop(&mut self) {
        let mut guard = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&self.remote)
            .is_some_and(|(g, _)| *g == self.generation)
        {
            guard.remove(&self.remote);
        }
    }
}

#[derive(Clone)]
struct TieredPool {
    unauth: Arc<tokio::sync::Semaphore>,
    admission: Arc<tokio::sync::Semaphore>,
    business: Arc<tokio::sync::Semaphore>,
    exec_tools: Arc<tokio::sync::Semaphore>,
    peer_admission:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>>,
    peer_business:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>>,
    peer_exec_tools:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>>,
    notification_streams: NotificationStreamMap,
    notification_gen: Arc<std::sync::atomic::AtomicU64>,
}

impl TieredPool {
    fn new() -> Self {
        Self {
            unauth: Arc::new(tokio::sync::Semaphore::new(4)),
            admission: Arc::new(tokio::sync::Semaphore::new(64)),
            business: Arc::new(tokio::sync::Semaphore::new(32)),
            exec_tools: Arc::new(tokio::sync::Semaphore::new(32)),
            peer_admission: Default::default(),
            peer_business: Default::default(),
            peer_exec_tools: Default::default(),
            notification_streams: Default::default(),
            notification_gen: Arc::new(std::sync::atomic::AtomicU64::new(1)),
        }
    }

    fn replace_notification_stream(
        &self,
        remote: &str,
    ) -> (tokio::sync::watch::Receiver<bool>, NotifSlotGuard) {
        let generation = self
            .notification_gen
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = tokio::sync::watch::channel(false);
        let mut map = self
            .notification_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, old_tx)) = map.insert(remote.to_owned(), (generation, tx)) {
            // Immediately terminate any lingering zombie stream for this peer
            // so reconnects after network blips or relay switches recover in
            // milliseconds instead of colliding with stale connections.
            let _ = old_tx.send(true);
        }
        let guard = NotifSlotGuard {
            map: self.notification_streams.clone(),
            remote: remote.to_owned(),
            generation,
        };
        (rx, guard)
    }

    fn peer_sem(
        map: &std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>,
        peer: &str,
        cap: usize,
    ) -> Arc<tokio::sync::Semaphore> {
        let mut g = map.lock().unwrap_or_else(|e| e.into_inner());
        if g.len() > 256 {
            g.retain(|_, sem| Arc::strong_count(sem) > 1);
        }
        g.entry(peer.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(cap)))
            .clone()
    }
}

#[cfg(test)]
pub(crate) fn spawn_inbound(
    hub: PeerHub,
    incoming: tokio::sync::mpsc::Receiver<mink_peer::Incoming>,
    state: Arc<ApiState>,
    boot: String,
    close_on_exit: bool,
) {
    let relay_mgr = relays::RelayManager::new(hub.clone(), Default::default());
    spawn_inbound_with_relays(hub, incoming, state, boot, relay_mgr, close_on_exit);
}

pub(crate) fn spawn_inbound_with_relays(
    hub: PeerHub,
    mut incoming: tokio::sync::mpsc::Receiver<mink_peer::Incoming>,
    state: Arc<ApiState>,
    boot: String,
    relay_mgr: relays::RelayManager,
    close_on_exit: bool,
) {
    let mut shutdown = state.shutdown.subscribe();
    let inbound = business_with_hub_and_relays(state, boot, Some(hub.clone()), Some(relay_mgr));
    tokio::spawn(async move {
        let pool = TieredPool::new();
        loop {
            let (conn, mut stop) = tokio::select! {
                biased;
                _=shutdown.changed()=>break,
                Some(pair)=incoming.recv()=>pair,
            };
            let remote = conn.remote_id;
            let route_kind = conn.route.clone();
            let inbound_route = relays::InboundRoute(conn.route);
            let authorized_now = hub.authorized_any(&remote, route_kind.clone()).await;
            if !authorized_now {
                let Ok(permit) = pool.unauth.clone().try_acquire_owned() else {
                    continue;
                };
                let svc = hyper_util::service::TowerToHyperService::new(
                    Router::new().fallback(|| async { err(403, "未获控制权限") }),
                );
                tokio::spawn(async move {
                    let mut http = hyper::server::conn::http1::Builder::new();
                    http.keep_alive(false)
                        .timer(hyper_util::rt::TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(2));
                    tokio::select! {
                        biased;
                        _=stop.changed()=>{},
                        _=http.serve_connection(TokioIo::new(conn.io),svc)=>{}
                    }
                    drop(permit);
                });
                continue;
            }
            let Ok(adm_permit) = pool.admission.clone().try_acquire_owned() else {
                continue;
            };
            let peer_adm = TieredPool::peer_sem(&pool.peer_admission, &remote, 24);
            let Ok(peer_adm_permit) = peer_adm.try_acquire_owned() else {
                drop(adm_permit);
                continue;
            };
            let conn_permits = Arc::new(std::sync::Mutex::new(vec![adm_permit, peer_adm_permit]));
            let notif_slot: Arc<std::sync::Mutex<Option<NotifSlotGuard>>> = Default::default();
            let gate = hub.clone();
            let pool_ref = pool.clone();
            let permits_ref = conn_permits.clone();
            let notif_slot_ref = notif_slot.clone();
            let authorized =
                axum::middleware::from_fn(move |mut req: Request, next: axum::middleware::Next| {
                    let gate = gate.clone();
                    let remote = remote.clone();
                    let route_kind = route_kind.clone();
                    let pool_ref = pool_ref.clone();
                    let permits_ref = permits_ref.clone();
                    let notif_slot_ref = notif_slot_ref.clone();
                    async move {
                        let path = req.uri().path().to_owned();
                        let is_status = path == "/status";
                        let is_exec_route = matches!(
                            path.as_str(),
                            "/api/exec/workspaces" | "/api/exec/tools" | "/api/exec/files"
                        );
                        let is_exec_tool = path == "/api/exec/tools";
                        if is_status {
                            let control_ok = gate.authorized(&remote).await;
                            let exec_ok = gate
                                .authorized_remote_exec(&remote, route_kind.clone())
                                .await;
                            if !control_ok && !exec_ok {
                                return err(403, "未获控制权限");
                            }
                            req.extensions_mut()
                                .insert(exec_server::StatusControlAllowed(control_ok));
                        } else if is_exec_route {
                            if !gate
                                .authorized_remote_exec(&remote, route_kind.clone())
                                .await
                            {
                                return err(403, "未获远程执行权限");
                            }
                        } else if !gate.authorized(&remote).await {
                            return err(403, "未获控制权限");
                        }
                        req.extensions_mut()
                            .insert(exec_server::RemotePeerId(remote.clone()));

                        let is_control = is_status || path.ends_with("/interrupt");
                        let is_notif_stream = path == "/api/notifications/stream";
                        if is_notif_stream {
                            let (replace_rx, slot_guard) =
                                pool_ref.replace_notification_stream(&remote);
                            req.extensions_mut().insert(replace_rx);
                            *notif_slot_ref.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some(slot_guard);
                        } else if is_exec_tool {
                            let Ok(exec_p) = pool_ref.exec_tools.clone().try_acquire_owned() else {
                                return err(429, "远程工具执行并发数已达上限");
                            };
                            let peer_exec =
                                TieredPool::peer_sem(&pool_ref.peer_exec_tools, &remote, 12);
                            let Ok(peer_exec_p) = peer_exec.try_acquire_owned() else {
                                return err(429, "单设备远程工具执行并发数已达上限");
                            };
                            let mut g = permits_ref.lock().unwrap_or_else(|e| e.into_inner());
                            g.push(exec_p);
                            g.push(peer_exec_p);
                        } else if !is_control {
                            let Ok(biz) = pool_ref.business.clone().try_acquire_owned() else {
                                return err(429, "并发连接数已达上限");
                            };
                            let peer_biz =
                                TieredPool::peer_sem(&pool_ref.peer_business, &remote, 8);
                            let Ok(peer_biz_permit) = peer_biz.try_acquire_owned() else {
                                return err(429, "单设备并发连接数已达上限");
                            };
                            let mut g = permits_ref.lock().unwrap_or_else(|e| e.into_inner());
                            g.push(biz);
                            g.push(peer_biz_permit);
                        }
                        next.run(req).await
                    }
                });
            let svc = hyper_util::service::TowerToHyperService::new(
                inbound
                    .clone()
                    .layer(axum::Extension(inbound_route))
                    .layer(authorized),
            );
            tokio::spawn(async move {
                let mut http = hyper::server::conn::http1::Builder::new();
                http.keep_alive(false)
                    .timer(hyper_util::rt::TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(10));
                tokio::select! {
                    biased;
                    _=stop.changed()=>{},
                    _=http.serve_connection(TokioIo::new(conn.io),svc)=>{}
                }
                drop(notif_slot);
                drop(conn_permits);
            });
        }
        if close_on_exit {
            hub.close().await;
        }
    });
}

pub async fn mount_managed(
    app: Router,
    state: Arc<ApiState>,
    home: PathBuf,
    port: u16,
) -> (Router, PeerShutdown) {
    let Ok((hub, incoming)) = PeerHub::new(home.join("peer")) else {
        eprintln!("peer: invalid private storage");
        return (app, PeerShutdown(None));
    };
    if let Err(e) = hub.configure(None).await {
        eprintln!("peer: startup failed: {e}")
    }
    state.registry.attach_peer_hub(hub.clone());
    let boot = random();
    let changes: Arc<tokio::sync::Mutex<()>> = Default::default();
    let relay_mgr = relays::RelayManager::new(hub.clone(), changes.clone());
    spawn_inbound_with_relays(
        hub.clone(),
        incoming,
        state.clone(),
        boot,
        relay_mgr.clone(),
        true,
    );
    notifications::spawn_remote_notification_aggregator(
        hub.clone(),
        state.registry.notifications().clone(),
        state.shutdown.subscribe(),
    );
    let mut routes = Router::new()
        .route("/api/peers", get(list))
        .route("/api/peers/local", patch(configure))
        .route(
            "/api/peers/local/workspaces",
            get(list_local_workspaces).post(create_local_workspace),
        )
        .route(
            "/api/peers/local/workspaces/{id}",
            patch(update_local_workspace).delete(delete_local_workspace),
        )
        .route("/api/peers/relay/test", post(test_relay))
        .route("/api/peers/relays/sync", post(sync_relays_to_peers))
        .route("/api/peers/invite", post(invite).delete(cancel))
        .route("/api/peers/pair", post(pair))
        .route("/api/peers/pairing", get(list))
        .route("/api/peers/pairing/decision", post(decide))
        .route("/api/peers/{peer}", patch(change).delete(remove))
        .route("/api/peers/{peer}/request", post(request_pair))
        .route(
            "/api/peers/{peer}/exec/workspaces",
            get(list_peer_exec_workspaces),
        )
        .route("/api/peers/{peer}/proxy/api/model-options", get(proxy))
        .route("/api/peers/{peer}/status", get(proxy))
        .route(
            "/api/peers/{peer}/proxy/api/peer-relays",
            get(proxy).post(proxy),
        )
        .route(
            "/api/peers/{peer}/proxy/api/peer-relays/policy",
            patch(proxy),
        )
        .route("/api/peers/{peer}/proxy/api/peer-relays/test", post(proxy))
        .route(
            "/api/peers/{peer}/proxy/api/peer-relays/upsert",
            post(proxy),
        )
        .route(
            "/api/peers/{peer}/proxy/api/peer-relays/commit",
            post(proxy),
        )
        .route(
            "/api/peers/{peer}/proxy/api/peer-relays/{id}",
            patch(proxy).delete(proxy),
        );
    for (suffix, read, write) in [
        ("", true, true),
        ("/{id}", true, false),
        ("/{id}/model", true, true),
        ("/{id}/provider", true, true),
        ("/{id}/files", true, false),
        ("/{id}/mounts", true, true),
        ("/{id}/mounts/{mount_id}/files", true, true),
        ("/{id}/plan", true, false),
        ("/{id}/todo", true, false),
        ("/{id}/goal", true, false),
        ("/{id}/artifacts", true, false),
        ("/{id}/artifacts/{name}", true, false),
        ("/{id}/open", false, true),
        ("/{id}/inputs", true, true),
        ("/{id}/interrupt", false, true),
        ("/{id}/stream", true, false),
        ("/{id}/conversation", true, false),
        ("/{id}/attachments", false, true),
        ("/{id}/attachments/{attachment}", true, false),
    ] {
        let path = format!("/api/peers/{{peer}}/proxy/api/sessions{suffix}");
        if read {
            routes = routes.route(&path, get(proxy))
        }
        if write {
            routes = routes.route(&path, post(proxy))
        }
    }
    routes = routes.route(
        "/api/peers/{peer}/proxy/api/sessions/{id}/mounts/{mount_id}",
        axum::routing::delete(proxy),
    );
    let handle = PeerShutdown(Some(hub.clone()));
    let local = Local {
        hub,
        changes,
        port,
        home,
    };
    let local_relay_routes = Router::new()
        .route(
            "/api/peers/relays",
            get(relays::get_relays).post(relays::create_relay),
        )
        .route("/api/peers/relays/policy", patch(relays::patch_policy))
        .route("/api/peers/relays/test", post(relays::test_relays))
        .route("/api/peers/relays/upsert", post(relays::upsert_relays))
        .route(
            "/api/peers/relays/{id}",
            patch(relays::update_relay).delete(relays::delete_relay),
        )
        .with_state(relay_mgr);
    (
        app.merge(
            routes
                .with_state(local.clone())
                .merge(local_relay_routes)
                .layer(axum::middleware::from_fn_with_state(local, local_guard)),
        ),
        handle,
    )
}
async fn request_pair(State(l): State<Local>, Path(peer): Path<String>) -> Response {
    match l.hub.request_pair(&peer).await {
        Ok(()) => ok(Value::Null),
        Err(_) => err(409, "未完成配对，请检查网络、双方确认状态和有效期"),
    }
}
async fn local_guard(
    State(l): State<Local>,
    req: Request,
    next: axum::middleware::Next,
) -> Response {
    let headers = req.headers();
    let host = headers
        .get(HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");
    if !["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|ip| host == format!("{ip}:{}", l.port))
        || headers
            .get("sec-fetch-site")
            .is_some_and(|s| s != "same-origin" && s != "none")
        || headers
            .get("origin")
            .is_some_and(|s| s != format!("http://{host}").as_str())
        || headers.contains_key("forwarded")
        || headers.contains_key("x-forwarded-for")
        || req.method() == Method::HEAD
    {
        return err(403, "loopback only");
    }
    next.run(req).await
}
async fn list(State(l): State<Local>) -> Response {
    ok(l.hub.list().await)
}
#[derive(Deserialize)]
struct RelayPatch {
    enabled: Option<bool>,
    provider: Option<String>,
    allow_incoming: Option<bool>,
    mode: Option<RelaySelectionMode>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    preferred_id: Option<Option<String>>,
    url: Option<String>,
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    spki_pin_sha256: Option<Option<String>>,
}

#[derive(Deserialize)]
struct Config {
    enabled: Option<bool>,
    allow_incoming: Option<bool>,
    discovery: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    ip: Option<Option<std::net::Ipv4Addr>>,
    route_policy: Option<RoutePolicy>,
    relay: Option<RelayPatch>,
}

async fn configure(State(l): State<Local>, Json(c): Json<Config>) -> Response {
    let _lock = l.changes.lock().await;
    let mut s = l.hub.settings().await;
    s.relay.normalize();
    if let Some(v) = c.enabled {
        s.enabled = v
    }
    if let Some(v) = c.allow_incoming {
        s.allow_incoming = v
    }
    if let Some(v) = c.discovery {
        s.discovery = v
    }
    if let Some(v) = c.ip {
        s.ip = v
    }
    if let Some(v) = c.route_policy {
        s.route_policy = v
    }
    if let Some(r) = c.relay {
        if let Some(v) = r.enabled {
            s.relay.enabled = v
        }
        if let Some(v) = r.provider {
            let p = v.trim();
            if !p.is_empty() {
                s.relay.provider = p.to_owned();
            }
        }
        if let Some(v) = r.allow_incoming {
            s.relay.allow_incoming = v
        }
        if let Some(v) = r.mode {
            s.relay.mode = v
        }
        if let Some(pref) = r.preferred_id {
            s.relay.preferred_id = pref
                .as_deref()
                .map(str::trim)
                .filter(|x| !x.is_empty())
                .map(str::to_owned);
        }
        // Backward-compatible single-relay field patching against the primary endpoint.
        let legacy_pin = match r.spki_pin_sha256 {
            Some(v) => match v.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
                Some(raw) => match validate_spki_pin_sha256(raw) {
                    Ok(clean) => Some(Some(clean)),
                    Err(e) => return err(400, &format!("SPKI 指纹无效：{e}")),
                },
                None => Some(None),
            },
            None => None,
        };
        let legacy_url = match r.url {
            Some(v) => {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    Some(String::new())
                } else {
                    match validate_relay_url(trimmed) {
                        Ok(canonical) => Some(canonical),
                        Err(e) => return err(400, &format!("中继地址无效：{e}")),
                    }
                }
            }
            None => None,
        };
        if legacy_url.is_some() || r.token.is_some() || legacy_pin.is_some() {
            let target_idx = s
                .relay
                .preferred_id
                .as_deref()
                .and_then(|pid| s.relay.endpoints.iter().position(|e| e.id == pid))
                .or_else(|| s.relay.endpoints.iter().position(|e| e.enabled))
                .or_else(|| (!s.relay.endpoints.is_empty()).then_some(0));
            if let Some(idx) = target_idx {
                let mut removed_target = false;
                if let Some(u) = legacy_url {
                    if u.is_empty() {
                        let removed_id = s.relay.endpoints[idx].id.clone();
                        s.relay.endpoints.remove(idx);
                        if s.relay.preferred_id.as_deref() == Some(removed_id.as_str()) {
                            s.relay.preferred_id = None;
                        }
                        removed_target = true;
                    } else {
                        s.relay.endpoints[idx].url = u;
                    }
                }
                if !removed_target && let Some(ep) = s.relay.endpoints.get_mut(idx) {
                    if let Some(tok) = r.token {
                        ep.token = tok.trim().to_owned();
                    }
                    if let Some(pin) = legacy_pin {
                        ep.spki_pin_sha256 = pin;
                    }
                }
            } else if let Some(u) = legacy_url
                && !u.is_empty()
            {
                let pin_ref = legacy_pin.as_ref().map(|inner| inner.as_deref());
                if let Err(e) =
                    s.relay
                        .upsert_by_url(None, &u, Some(true), r.token.as_deref(), pin_ref)
                {
                    return err(400, &format!("中继设置无效：{e}"));
                }
            }
        }
    }
    if let Err(e) = s.relay.validate_and_canonicalize() {
        return err(400, &format!("请配置有效的 wss:// 中继地址：{e}"));
    }
    if let Err(e) = l.hub.configure(Some(s)).await {
        return err(503, &format!("无法保存设备互控设置：{e}"));
    }
    ok(l.hub.list().await)
}

#[derive(Deserialize, Default)]
struct TestRelayBody {
    url: Option<String>,
    token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    spki_pin_sha256: Option<Option<String>>,
}

async fn test_relay(State(l): State<Local>, body: Option<Json<TestRelayBody>>) -> Response {
    let stored = l.hub.settings().await.relay.normalized();
    let primary = stored.primary_endpoint().cloned();
    let req = body.map(|Json(b)| b).unwrap_or_default();
    let url_raw = req
        .url
        .or_else(|| primary.as_ref().map(|e| e.url.clone()))
        .unwrap_or_default();
    let canonical = match validate_relay_url(&url_raw) {
        Ok(u) => u,
        Err(e) => return err(400, &format!("中继地址无效：{e}")),
    };
    let matched = stored
        .endpoints
        .iter()
        .find(|e| e.url == canonical)
        .or(primary.as_ref());
    let token = match req.token {
        Some(t) => t.trim().to_owned(),
        None => matched.map(|e| e.token.clone()).unwrap_or_default(),
    };
    let pin = match req.spki_pin_sha256 {
        Some(Some(raw)) if !raw.trim().is_empty() => match validate_spki_pin_sha256(&raw) {
            Ok(clean) => Some(clean),
            Err(e) => return err(400, &format!("SPKI 指纹无效：{e}")),
        },
        Some(_) => None,
        None => matched.and_then(|e| e.spki_pin_sha256.clone()),
    };
    match l
        .hub
        .test_relay_endpoint(&canonical, &token, pin.as_deref())
        .await
    {
        Ok(latency_ms) => ok(json!({ "ok": true, "latency_ms": latency_ms })),
        Err(e) => err(502, &format!("中继连接测试失败：{e}")),
    }
}

#[derive(Deserialize)]
struct SyncRelaysBody {
    target_peer_ids: Vec<String>,
    relay_ids: Vec<String>,
    #[serde(default)]
    enable_relay: Option<bool>,
}

/// Pushes selected local relay endpoints (including tokens server-side over E2E RPK TLS 1.3)
/// to authorized remote peers using URL-based incremental Upsert.
async fn sync_relays_to_peers(
    State(l): State<Local>,
    Json(body): Json<SyncRelaysBody>,
) -> Response {
    if body.target_peer_ids.is_empty() || body.relay_ids.is_empty() {
        return err(400, "请选择需要同步的目标设备和中继配置");
    }
    let stored = l.hub.settings().await.relay.normalized();
    let selected: Vec<Value> = stored
        .endpoints
        .iter()
        .filter(|e| body.relay_ids.iter().any(|id| id == &e.id))
        .map(|e| {
            let mut obj = serde_json::Map::new();
            obj.insert("name".into(), json!(e.name));
            obj.insert("url".into(), json!(e.url));
            obj.insert("enabled".into(), json!(e.enabled));
            if !e.token.is_empty() {
                obj.insert("token".into(), json!(e.token));
            }
            if let Some(pin) = &e.spki_pin_sha256 {
                obj.insert("spki_pin_sha256".into(), json!(pin));
            }
            Value::Object(obj)
        })
        .collect();
    if selected.is_empty() {
        return err(400, "未找到选中的本机中继配置");
    }
    let hub = &l.hub;
    let selected_ref = &selected;
    let enable_relay = body.enable_relay;
    let results =
        futures::future::join_all(body.target_peer_ids.into_iter().map(|peer_id| async move {
            sync_one_peer(hub, &peer_id, selected_ref, enable_relay).await
        }))
        .await;
    ok(json!({ "results": results }))
}

async fn sync_one_peer(
    hub: &PeerHub,
    peer_id: &str,
    endpoints: &[Value],
    enable_relay: Option<bool>,
) -> Value {
    use http_body_util::BodyExt;
    let status_req = match Request::builder()
        .method(Method::GET)
        .uri(format!("/api/peers/{peer_id}/status"))
        .body(Body::empty())
    {
        Ok(r) => r,
        Err(e) => return json!({ "peer_id": peer_id, "ok": false, "error": e.to_string() }),
    };
    let status_resp = match timeout(Duration::from_secs(15), forward(hub, status_req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "peer_id": peer_id, "ok": false, "error": e.to_string() }),
        Err(_) => return json!({ "peer_id": peer_id, "ok": false, "error": "连接目标设备超时" }),
    };
    let status_code = status_resp.status();
    let status_bytes = match status_resp.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => return json!({ "peer_id": peer_id, "ok": false, "error": e.to_string() }),
    };
    let status_json: Value = serde_json::from_slice(&status_bytes).unwrap_or(Value::Null);
    if !status_code.is_success() {
        let msg = status_json["message"]
            .as_str()
            .unwrap_or("无法连接目标设备")
            .to_owned();
        return json!({ "peer_id": peer_id, "ok": false, "error": msg });
    }
    let Some(boot_id) = status_json["data"]["boot_id"].as_str() else {
        return json!({ "peer_id": peer_id, "ok": false, "error": "目标设备状态无效" });
    };

    let payload = json!({
        "endpoints": endpoints,
        "enable_relay": enable_relay,
    });
    let upsert_req = match Request::builder()
        .method(Method::POST)
        .uri(format!("/api/peers/{peer_id}/proxy/api/peer-relays/upsert"))
        .header(CONTENT_TYPE, "application/json")
        .header("x-mink-boot", boot_id)
        .body(Body::from(payload.to_string()))
    {
        Ok(r) => r,
        Err(e) => return json!({ "peer_id": peer_id, "ok": false, "error": e.to_string() }),
    };
    let upsert_resp = match timeout(Duration::from_secs(15), forward(hub, upsert_req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "peer_id": peer_id, "ok": false, "error": e.to_string() }),
        Err(_) => return json!({ "peer_id": peer_id, "ok": false, "error": "同步请求超时" }),
    };
    let upsert_status = upsert_resp.status();
    let upsert_bytes = match upsert_resp.into_body().collect().await {
        Ok(b) => b.to_bytes(),
        Err(e) => return json!({ "peer_id": peer_id, "ok": false, "error": e.to_string() }),
    };
    let upsert_json: Value = serde_json::from_slice(&upsert_bytes).unwrap_or(Value::Null);
    if !upsert_status.is_success() {
        let raw_msg = upsert_json["message"].as_str().unwrap_or("同步失败");
        let msg = if upsert_status == axum::http::StatusCode::NOT_FOUND
            || raw_msg == "project or snapshot required"
        {
            "目标设备版本过旧，不支持远程中继同步，请先升级并重启目标端服务".to_owned()
        } else {
            raw_msg.to_owned()
        };
        return json!({ "peer_id": peer_id, "ok": false, "error": msg });
    }
    if !upsert_json["data"]["added"].is_u64() || !upsert_json["data"]["updated"].is_u64() {
        return json!({
            "peer_id": peer_id,
            "ok": false,
            "error": "目标设备返回格式异常或版本不兼容，请先升级目标端服务",
        });
    }

    // Complete two-phase commit automatically if the upsert modified the active relay.
    // Wait briefly for the remote 80ms grace teardown of the old relay, then retry over
    // the surviving backup relay with backoff (matching frontend relayApi.ts).
    if upsert_json["data"]["committed"] == false
        && let Some(commit_token) = upsert_json["data"]["commit_token"].as_str()
    {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let mut last_err: Option<String> = None;
        let mut confirmed = false;
        for attempt in 0..4u64 {
            let commit_req = match Request::builder()
                .method(Method::POST)
                .uri(format!("/api/peers/{peer_id}/proxy/api/peer-relays/commit"))
                .header(CONTENT_TYPE, "application/json")
                .header("x-mink-boot", boot_id)
                .body(Body::from(
                    json!({ "commit_token": commit_token }).to_string(),
                )) {
                Ok(r) => r,
                Err(e) => {
                    return json!({ "peer_id": peer_id, "ok": false, "error": e.to_string() });
                }
            };
            match timeout(Duration::from_secs(5), forward(hub, commit_req)).await {
                Ok(Ok(resp)) if resp.status().is_success() => {
                    confirmed = true;
                    break;
                }
                Ok(Ok(resp)) => {
                    let status = resp.status();
                    let body_bytes = resp
                        .into_body()
                        .collect()
                        .await
                        .map(|b| b.to_bytes())
                        .unwrap_or_default();
                    let msg = serde_json::from_slice::<Value>(&body_bytes)
                        .ok()
                        .and_then(|v| v["message"].as_str().map(str::to_owned))
                        .unwrap_or_else(|| format!("HTTP {status}"));
                    last_err = Some(msg);
                }
                Ok(Err(e)) => {
                    last_err = Some(e.to_string());
                }
                Err(_) => {
                    last_err = Some("确认同步超时".into());
                }
            }
            if attempt < 3 {
                tokio::time::sleep(Duration::from_millis(350 * (attempt + 1))).await;
            }
        }
        if !confirmed {
            let reason = last_err.unwrap_or_else(|| "确认失败".into());
            return json!({
                "peer_id": peer_id,
                "ok": false,
                "error": format!("远端确认同步失败（将自动回滚）：{reason}"),
            });
        }
    }

    json!({
        "peer_id": peer_id,
        "ok": true,
        "added": upsert_json["data"]["added"],
        "updated": upsert_json["data"]["updated"],
    })
}

async fn invite(State(l): State<Local>) -> Response {
    match l.hub.invite().await {
        Ok(code) => ok(json!({"code":code})),
        Err(e) => err(409, &format!("{e}")),
    }
}
async fn cancel(State(l): State<Local>) -> Response {
    l.hub.cancel().await;
    ok(Value::Null)
}
#[derive(Deserialize)]
struct Join {
    code: String,
    addr: Option<std::net::SocketAddr>,
}
async fn pair(State(l): State<Local>, Json(v): Json<Join>) -> Response {
    if let Err(e) = l.hub.pair(&v.code, v.addr).await {
        return err(409, &format!("配对失败：{e}"));
    }
    ok(Value::Null)
}
#[derive(Deserialize)]
struct Decision {
    id: String,
    approve: bool,
    #[serde(default)]
    grant_control: bool,
}
async fn decide(State(l): State<Local>, Json(v): Json<Decision>) -> Response {
    if let Err(error) = l
        .hub
        .decide_with_grant(&v.id, v.approve, v.grant_control)
        .await
    {
        return err(409, &format!("配对确认失败：{error}"));
    }
    ok(Value::Null)
}
#[derive(Deserialize)]
struct Edit {
    alias: Option<String>,
    allow_control: Option<bool>,
    allow_remote_exec: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_nullable")]
    allowed_share_ids: Option<Option<Vec<String>>>,
    allow_relay: Option<bool>,
}
async fn change(State(l): State<Local>, Path(id): Path<String>, Json(v): Json<Edit>) -> Response {
    let _lock = l.changes.lock().await;
    let mut s = l.hub.settings().await;
    let Some(p) = s.peers.get_mut(&id) else {
        return err(404, "unknown peer");
    };
    if let Some(a) = v.alias {
        let Some(clean) = sanitize_alias(&a) else {
            return err(400, "设备名称不能为空");
        };
        p.alias = clean;
    }
    if let Some(a) = v.allow_control {
        p.allow_control = a
    }
    if let Some(a) = v.allow_remote_exec {
        p.allow_remote_exec = a
    }
    if let Some(ids) = v.allowed_share_ids {
        p.allowed_share_ids = ids;
    }
    if let Some(a) = v.allow_relay {
        p.allow_relay = a
    }
    if l.hub.configure(Some(s)).await.is_err() {
        return err(503, "设置未保存，请检查后再重启");
    }
    ok(Value::Null)
}

async fn list_local_workspaces(State(l): State<Local>) -> Response {
    let s = l.hub.settings().await;
    ok(json!({
        "workspaces": s.shared_workspaces,
        "max_shared_workspaces": MAX_SHARED_WORKSPACES,
    }))
}

#[derive(Deserialize)]
struct CreateWorkspaceReq {
    path: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    read_only: bool,
    #[serde(default = "default_true_opt")]
    allow_shell: bool,
}

fn default_true_opt() -> bool {
    true
}

async fn create_local_workspace(
    State(l): State<Local>,
    Json(req): Json<CreateWorkspaceReq>,
) -> Response {
    let raw_path = req.path.trim();
    if raw_path.is_empty() {
        return err(400, "共享目录路径不能为空");
    }
    let path_buf = PathBuf::from(raw_path);
    let canon = match tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
        let c = std::fs::canonicalize(&path_buf).map_err(|e| format!("目录不可访问：{e}"))?;
        if !c.is_dir() {
            return Err("共享路径必须是已存在的目录".to_owned());
        }
        Ok(c)
    })
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(msg)) => return err(400, &msg),
        Err(e) => return err(500, &e.to_string()),
    };

    let _lock = l.changes.lock().await;
    let mut s = l.hub.settings().await;
    if s.shared_workspaces.len() >= MAX_SHARED_WORKSPACES {
        return err(400, &format!("共享目录最多配置 {MAX_SHARED_WORKSPACES} 个"));
    }
    if let Some(existing) = s.shared_workspaces.iter().find(|w| {
        std::fs::canonicalize(&w.path)
            .map(|p| p == canon)
            .unwrap_or(w.path == canon)
    }) {
        return err(409, &format!("该目录已在共享列表中（{}）", existing.label));
    }
    let mut id = default_share_id();
    while s.shared_workspaces.iter().any(|w| w.id == id) {
        id = default_share_id();
    }
    let label = req
        .label
        .as_deref()
        .and_then(sanitize_alias)
        .or_else(|| {
            canon
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(sanitize_alias)
        })
        .unwrap_or_else(|| id.clone());
    let ws = SharedWorkspace {
        id: id.clone(),
        label,
        path: canon,
        read_only: req.read_only,
        allow_shell: !req.read_only && req.allow_shell,
    };
    s.shared_workspaces.push(ws.clone());
    if let Err(e) = l.hub.configure(Some(s)).await {
        return err(400, &format!("保存共享目录失败：{e}"));
    }
    ok(json!(ws))
}

#[derive(Deserialize)]
struct UpdateWorkspaceReq {
    label: Option<String>,
    read_only: Option<bool>,
    allow_shell: Option<bool>,
}

async fn update_local_workspace(
    State(l): State<Local>,
    Path(id): Path<String>,
    Json(req): Json<UpdateWorkspaceReq>,
) -> Response {
    let _lock = l.changes.lock().await;
    let mut s = l.hub.settings().await;
    let Some(ws) = s.shared_workspaces.iter_mut().find(|w| w.id == id) else {
        return err(404, "共享目录不存在");
    };
    if let Some(raw_label) = req.label {
        let Some(clean) = sanitize_alias(&raw_label) else {
            return err(400, "共享目录名称不能为空");
        };
        ws.label = clean;
    }
    if let Some(ro) = req.read_only {
        ws.read_only = ro;
    }
    if let Some(shell) = req.allow_shell {
        ws.allow_shell = shell;
    }
    if ws.read_only {
        ws.allow_shell = false;
    }
    let updated = ws.clone();
    if let Err(e) = l.hub.configure(Some(s)).await {
        return err(400, &format!("更新共享目录失败：{e}"));
    }
    ok(json!(updated))
}

async fn delete_local_workspace(State(l): State<Local>, Path(id): Path<String>) -> Response {
    let _lock = l.changes.lock().await;
    let mut s = l.hub.settings().await;
    let before = s.shared_workspaces.len();
    s.shared_workspaces.retain(|w| w.id != id);
    if s.shared_workspaces.len() == before {
        return err(404, "共享目录不存在");
    }
    for peer in s.peers.values_mut() {
        if let Some(ids) = &mut peer.allowed_share_ids {
            ids.retain(|allowed_id| allowed_id != &id);
        }
    }
    if let Err(e) = l.hub.configure(Some(s)).await {
        return err(503, &format!("删除共享目录失败：{e}"));
    }
    ok(json!({ "id": id, "deleted": true }))
}

async fn list_peer_exec_workspaces(State(l): State<Local>, Path(peer): Path<String>) -> Response {
    let remote = match exec_dispatcher::list_remote_workspaces(&l.hub, &peer).await {
        Ok(r) => r,
        Err(e) => {
            let (code, msg) = e.status_and_message();
            return err(code, &msg);
        }
    };
    let workspaces: Vec<Value> = remote
        .workspaces
        .into_iter()
        .map(|ws| {
            let virtual_cwd = crate::session::execution_target::virtual_cwd(&l.home, &peer, &ws.id)
                .ok()
                .map(|p| p.display().to_string());
            let project_key =
                crate::session::execution_target::virtual_project_key(&l.home, &peer, &ws.id).ok();
            json!({
                "id": ws.id,
                "label": ws.label,
                "path": ws.path,
                "read_only": ws.read_only,
                "allow_shell": ws.allow_shell,
                "virtual_cwd": virtual_cwd,
                "project_key": project_key,
            })
        })
        .collect();
    ok(json!({
        "boot_id": remote.boot_id,
        "os": remote.os,
        "arch": remote.arch,
        "workspaces": workspaces,
    }))
}
async fn remove(State(l): State<Local>, Path(id): Path<String>) -> Response {
    let _lock = l.changes.lock().await;
    let mut s = l.hub.settings().await;
    s.peers.remove(&id);
    if l.hub.configure(Some(s)).await.is_err() {
        return err(503, "撤销未保存，请检查后再重启");
    }
    ok(Value::Null)
}
#[derive(Deserialize)]
pub(crate) struct Scope {
    project: Option<String>,
    snapshot: Option<bool>,
}
async fn guard(State(boot): State<String>, req: Request, next: axum::middleware::Next) -> Response {
    if req.method() == Method::HEAD {
        return err(403, "method");
    }
    if matches!(
        req.method(),
        &Method::POST | &Method::PATCH | &Method::DELETE
    ) && req
        .headers()
        .get("x-mink-boot")
        .is_none_or(|v| v != boot.as_str())
    {
        return err(409, "stale boot");
    }
    let path = req.uri().path();
    let is_peer_relay_route = path == "/api/peer-relays" || path.starts_with("/api/peer-relays/");
    let is_notification_stream = path == "/api/notifications/stream";
    let is_exec_route = matches!(
        path,
        "/api/exec/workspaces" | "/api/exec/tools" | "/api/exec/files"
    );
    if !is_peer_relay_route
        && !is_notification_stream
        && !is_exec_route
        && !matches!(path, "/api/sessions" | "/api/model-options")
    {
        let Ok(Query(q)) = Query::<Scope>::try_from_uri(req.uri()) else {
            return err(400, "query");
        };
        if q.project.is_none_or(|p| p.is_empty())
            || (path.ends_with("/stream") && q.snapshot != Some(true))
        {
            return err(400, "project or snapshot required");
        }
    }
    next.run(req).await
}
#[derive(Deserialize)]
pub(crate) struct Stop {
    boot_id: String,
    generation: String,
    target_turn_id: String,
}
pub(crate) async fn interrupt(
    State(s): State<Arc<ApiState>>,
    Path(id): Path<String>,
    axum::Extension(boot): axum::Extension<String>,
    Query(q): Query<Scope>,
    Json(stop): Json<Stop>,
) -> Response {
    if stop.boot_id != boot
        || s.registry
            .interrupt_inner(
                &id,
                q.project.as_deref(),
                Some((&stop.generation, &stop.target_turn_id)),
            )
            .is_err()
    {
        return err(409, "stale turn");
    }
    ok(json!({"interrupted":true}))
}
#[derive(Deserialize)]
pub(crate) struct Create {
    cwd: PathBuf,
    draft_id: String,
    first_prompt: Option<String>,
}
pub(crate) async fn create(State(s): State<Arc<ApiState>>, Json(v): Json<Create>) -> Response {
    if v.draft_id.len() > 256
        || mink::runtime::session::sanitize_alias(&v.draft_id).as_deref()
            != Some(v.draft_id.as_str())
        || v.first_prompt.as_ref().is_some_and(|p| p.len() > 131072)
        || !v.cwd.is_dir()
    {
        return err(400, "invalid draft");
    }
    if v.cwd.as_os_str() != s.cwd.as_os_str()
        && !s.registry.list().await.is_ok_and(|items| {
            items
                .iter()
                .any(|i| !i.corrupt && i.cwd.as_str() == v.cwd.as_os_str())
        })
    {
        return err(403, "unknown workspace");
    }
    match s
        .registry
        .create_draft(&v.draft_id, &v.cwd, v.first_prompt.as_deref())
        .await
    {
        Ok(v) => ok(json!(v)),
        Err(error) => api::registry_error(error).into_response(),
    }
}
async fn proxy(State(l): State<Local>, req: Request) -> Response {
    let path = req.uri().path().to_owned();
    let method = req.method().clone();
    let wait =
        if method == Method::POST && (path.ends_with("/attachments") || path.ends_with("/files")) {
            Duration::from_secs(180)
        } else if path.ends_with("/open") || path.ends_with("/stream") {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(30)
        };
    match timeout(wait, forward(&l.hub, req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => ApiResponse {
            code: 502,
            message: "设备连接中断，操作结果待确认".into(),
            data: json!({"delivery": "unknown", "reason": "transport_interrupted"}),
        }
        .into_response(),
        Err(_) => ApiResponse {
            code: 504,
            message: "请求超时，结果待确认".into(),
            data: json!({"delivery": "unknown", "reason": "timeout"}),
        }
        .into_response(),
    }
}
pub(crate) async fn forward(
    transport: &impl PeerTransport,
    req: Request,
) -> anyhow::Result<Response> {
    let path = req
        .uri()
        .path_and_query()
        .unwrap()
        .as_str()
        .strip_prefix("/api/peers/")
        .unwrap();
    let (peer, rest) = path.split_once('/').unwrap();
    let peer = peer.to_owned();
    let is_status = rest == "status" || rest.starts_with("status?");
    let uri = if is_status {
        "/status"
    } else {
        rest.strip_prefix("proxy")
            .ok_or_else(|| anyhow::anyhow!("path"))?
    };
    let file = uri
        .split('?')
        .next()
        .is_some_and(|path| path.ends_with("/files"));
    let (conn, mut stop) = match transport.open_stream(&peer).await {
        Ok(pair) => pair,
        Err(dial_err) => {
            let (code, reason, msg) = match &dial_err {
                DialError::Unauthorized(_) => (403, "unauthorized", "目标未授权或未启用互控"),
                DialError::IdentityMismatch(_) => (502, "identity_mismatch", "设备公钥校验失败"),
                DialError::Protocol(_) => (502, "protocol", "协议握手失败"),
                DialError::Unreachable(_) => (502, "unreachable", "目标设备离线或不可达"),
            };
            return Ok(ApiResponse {
                code,
                message: msg.into(),
                data: json!({
                    "delivery": "not_sent",
                    "reason": reason,
                    "detail": dial_err.to_string(),
                }),
            }
            .into_response());
        }
    };
    let route = conn.route;
    let mut builder = hyper::Request::builder()
        .method(req.method())
        .uri(uri)
        .header(HOST, "peer");
    for name in ["content-type", "x-mink-boot"] {
        if let Some(v) = req.headers().get(name) {
            builder = builder.header(name, v)
        }
    }
    if uri == "/api/peer-relays" || uri.starts_with("/api/peer-relays/") {
        let caller_fps = transport.connected_relay_fps().await;
        if !caller_fps.is_empty() {
            builder = builder.header("x-mink-caller-relay-fps", caller_fps.join(","));
        }
    }
    let (mut tx, connection) = hyper::client::conn::http1::handshake(TokioIo::new(conn.io)).await?;
    tokio::spawn(async move {
        tokio::select! {_=stop.changed()=>{},_=connection=>{}}
    });
    let response = tx.send_request(builder.body(req.into_body())?).await?;
    if is_status && response.status().is_success() {
        use http_body_util::BodyExt;
        let status = response.status();
        let bytes = response.into_body().collect().await?.to_bytes();
        if let Ok(mut parsed) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(obj) = parsed.get_mut("data").and_then(|d| d.as_object_mut()) {
                if let Some(addrs_val) = obj.get("lan_addrs")
                    && let Ok(addrs) = serde_json::from_value::<Vec<SocketAddr>>(addrs_val.clone())
                    && !addrs.is_empty()
                {
                    transport.record_lan_hints(&peer, addrs).await;
                }
                obj.insert("route".into(), json!(route));
            }
            return Ok(Response::builder()
                .status(status)
                .header(CONTENT_TYPE, "application/json")
                .header("cache-control", "no-store")
                .body(Body::from(serde_json::to_vec(&parsed)?))?);
        }
        return Ok(err(502, "invalid peer status response"));
    }
    let mime = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("");
    let media = file
        && matches!(
            mime,
            "text/plain"
                | "application/pdf"
                | "application/octet-stream"
                | "image/svg+xml"
                | "image/bmp"
                | "image/x-icon"
                | "image/avif"
                | "audio/mpeg"
                | "audio/wav"
                | "audio/ogg"
                | "audio/mp4"
                | "audio/aac"
                | "audio/flac"
                | "video/mp4"
                | "video/webm"
                | "video/quicktime"
                | "video/x-m4v"
        );
    if response.status().is_redirection()
        || !media
            && !matches!(
                mime,
                "application/json"
                    | "text/event-stream"
                    | "image/png"
                    | "image/jpeg"
                    | "image/gif"
                    | "image/webp"
            )
    {
        return Ok(err(502, "invalid peer response"));
    }
    let mut out = Response::builder()
        .status(response.status())
        .header(
            CONTENT_TYPE,
            if mime == "text/event-stream" {
                "text/event-stream; charset=utf-8"
            } else if mime == "text/plain" {
                "text/plain; charset=utf-8"
            } else {
                mime
            },
        )
        .header("cache-control", "no-store");
    if file {
        out = out.header("x-content-type-options", "nosniff");
        if mime == "image/svg+xml" {
            out = out.header("content-security-policy", "sandbox");
        }
        if let Some(disposition) = response.headers().get("content-disposition") {
            out = out.header("content-disposition", disposition);
        }
    }
    if mime == "text/event-stream" {
        out = out.header("x-accel-buffering", "no")
    }
    use http_body_util::BodyExt;
    let mut body = response.into_body().into_data_stream();
    let guarded = async_stream::stream! {
        use futures::StreamExt;
        loop {
            match timeout(Duration::from_secs(90),body.next()).await {
                Ok(Some(chunk))=>yield chunk.map_err(std::io::Error::other),
                Ok(None)=>break,
                Err(e)=>{yield Err(std::io::Error::other(e));break;}
            }
        }
    };
    Ok(out.body(Body::from_stream(guarded))?)
}
