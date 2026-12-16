//! A loopback-only management API and a separate authenticated LAN listener.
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
    DialError, PeerHub, PeerTransport, RelaySettings, RoutePolicy, random, sanitize_alias,
    validate_relay_url, validate_spki_pin_sha256,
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
}
fn ok(v: Value) -> Response {
    ApiResponse {
        code: 200,
        message: String::new(),
        data: v,
    }
    .into_response()
}
fn err(code: u16, msg: &str) -> Response {
    ApiResponse::err(code, msg).into_response()
}

#[cfg(test)]
pub(crate) fn business(state: Arc<ApiState>, boot: String) -> Router {
    business_with_hub(state, boot, None)
}

pub(crate) fn business_with_hub(
    state: Arc<ApiState>,
    boot: String,
    hub: Option<PeerHub>,
) -> Router {
    api::peer_business(state.clone())
        .layer(axum::Extension(boot.clone()))
        .layer(axum::middleware::from_fn_with_state(boot.clone(), guard))
        .route(
            "/status",
            get(move || async move {
                let lan_addrs = match &hub {
                    Some(h) => h.local_lan_api_addrs().await,
                    None => Vec::new(),
                };
                ok(json!({
                    "boot_id": boot,
                    "cwd": state.cwd,
                    "lan_addrs": lan_addrs,
                }))
            }),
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

#[derive(Clone)]
struct TieredPool {
    unauth: Arc<tokio::sync::Semaphore>,
    admission: Arc<tokio::sync::Semaphore>,
    business: Arc<tokio::sync::Semaphore>,
    peer_admission:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>>,
    peer_business:
        Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>>,
}

impl TieredPool {
    fn new() -> Self {
        Self {
            unauth: Arc::new(tokio::sync::Semaphore::new(4)),
            admission: Arc::new(tokio::sync::Semaphore::new(36)),
            business: Arc::new(tokio::sync::Semaphore::new(32)),
            peer_admission: Default::default(),
            peer_business: Default::default(),
        }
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

pub(crate) fn spawn_inbound(
    hub: PeerHub,
    mut incoming: tokio::sync::mpsc::Receiver<mink_peer::Incoming>,
    state: Arc<ApiState>,
    boot: String,
    close_on_exit: bool,
) {
    let mut shutdown = state.shutdown.subscribe();
    let inbound = business_with_hub(state, boot, Some(hub.clone()));
    tokio::spawn(async move {
        let pool = TieredPool::new();
        loop {
            let (conn, mut stop) = tokio::select! {
                biased;
                _=shutdown.changed()=>break,
                Some(pair)=incoming.recv()=>pair,
            };
            let remote = conn.remote_id;
            let authorized_now = hub.authorized(&remote).await;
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
            let peer_adm = TieredPool::peer_sem(&pool.peer_admission, &remote, 12);
            let Ok(peer_adm_permit) = peer_adm.try_acquire_owned() else {
                drop(adm_permit);
                continue;
            };
            let conn_permits = Arc::new(std::sync::Mutex::new(vec![adm_permit, peer_adm_permit]));
            let gate = hub.clone();
            let pool_ref = pool.clone();
            let permits_ref = conn_permits.clone();
            let authorized =
                axum::middleware::from_fn(move |req: Request, next: axum::middleware::Next| {
                    let gate = gate.clone();
                    let remote = remote.clone();
                    let pool_ref = pool_ref.clone();
                    let permits_ref = permits_ref.clone();
                    async move {
                        if !gate.authorized(&remote).await {
                            return err(403, "未获控制权限");
                        }
                        let path = req.uri().path();
                        let is_control = path == "/status" || path.ends_with("/interrupt");
                        if !is_control {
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
            let svc =
                hyper_util::service::TowerToHyperService::new(inbound.clone().layer(authorized));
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
    let boot = random();
    spawn_inbound(hub.clone(), incoming, state, boot, true);
    let mut routes = Router::new()
        .route("/api/peers", get(list))
        .route("/api/peers/local", patch(configure))
        .route("/api/peers/relay/test", post(test_relay))
        .route("/api/peers/invite", post(invite).delete(cancel))
        .route("/api/peers/pair", post(pair))
        .route("/api/peers/pairing", get(list))
        .route("/api/peers/pairing/decision", post(decide))
        .route("/api/peers/{peer}", patch(change).delete(remove))
        .route("/api/peers/{peer}/request", post(request_pair))
        .route("/api/peers/{peer}/proxy/api/model-options", get(proxy))
        .route("/api/peers/{peer}/status", get(proxy));
    for (suffix, read, write) in [
        ("", true, true),
        ("/{id}", true, false),
        ("/{id}/model", true, true),
        ("/{id}/provider", true, true),
        ("/{id}/files", true, false),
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
    let handle = PeerShutdown(Some(hub.clone()));
    let local = Local {
        hub,
        changes: Default::default(),
        port,
    };
    (
        app.merge(
            routes
                .layer(axum::middleware::from_fn_with_state(
                    local.clone(),
                    local_guard,
                ))
                .with_state(local),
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
        if let Some(v) = r.url {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                s.relay.url.clear();
            } else {
                match validate_relay_url(trimmed) {
                    Ok(canonical) => s.relay.url = canonical,
                    Err(e) => return err(400, &format!("中继地址无效：{e}")),
                }
            }
        }
        if let Some(v) = r.token {
            // Empty string clears stored token; omitted field keeps existing token.
            s.relay.token = v.trim().to_owned();
        }
        if let Some(v) = r.spki_pin_sha256 {
            s.relay.spki_pin_sha256 = match v.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
                Some(raw) => match validate_spki_pin_sha256(raw) {
                    Ok(clean) => Some(clean),
                    Err(e) => return err(400, &format!("SPKI 指纹无效：{e}")),
                },
                None => None,
            };
        }
    }
    if s.relay.enabled
        && let Err(e) = validate_relay_url(&s.relay.url)
    {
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
    let mut cfg: RelaySettings = l.hub.settings().await.relay;
    if let Some(Json(b)) = body {
        if let Some(u) = b.url {
            cfg.url = u;
        }
        if let Some(t) = b.token {
            cfg.token = t;
        }
        if let Some(pin) = b.spki_pin_sha256 {
            cfg.spki_pin_sha256 = match pin.as_deref().map(str::trim).filter(|x| !x.is_empty()) {
                Some(raw) => match validate_spki_pin_sha256(raw) {
                    Ok(clean) => Some(clean),
                    Err(e) => return err(400, &format!("SPKI 指纹无效：{e}")),
                },
                None => None,
            };
        }
    }
    match validate_relay_url(&cfg.url) {
        Ok(canonical) => cfg.url = canonical,
        Err(e) => return err(400, &format!("中继地址无效：{e}")),
    }
    match l.hub.test_relay(Some(cfg)).await {
        Ok(latency_ms) => ok(json!({ "ok": true, "latency_ms": latency_ms })),
        Err(e) => err(502, &format!("中继连接测试失败：{e}")),
    }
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
    if let Some(a) = v.allow_relay {
        p.allow_relay = a
    }
    if l.hub.configure(Some(s)).await.is_err() {
        return err(503, "设置未保存，请检查后再重启");
    }
    ok(Value::Null)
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
    if req.method() == Method::POST
        && req
            .headers()
            .get("x-mink-boot")
            .is_none_or(|v| v != boot.as_str())
    {
        return err(409, "stale boot");
    }
    if !matches!(req.uri().path(), "/api/sessions" | "/api/model-options") {
        let Ok(Query(q)) = Query::<Scope>::try_from_uri(req.uri()) else {
            return err(400, "query");
        };
        if q.project.is_none_or(|p| p.is_empty())
            || (req.uri().path().ends_with("/stream") && q.snapshot != Some(true))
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
    let wait = if method == Method::POST && path.ends_with("/attachments") {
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
