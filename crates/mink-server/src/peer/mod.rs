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
use mink_peer::{PeerHub, PeerTransport, random};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::time::timeout;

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

pub(crate) fn business(state: Arc<ApiState>, boot: String) -> Router {
    api::peer_business(state.clone())
        .layer(axum::Extension(boot.clone()))
        .layer(axum::middleware::from_fn_with_state(boot.clone(), guard))
        .route(
            "/status",
            get(move || async move { ok(json!({"boot_id":boot,"cwd":state.cwd})) }),
        )
}

pub async fn mount(app: Router, state: Arc<ApiState>, home: PathBuf, port: u16) -> Router {
    mount_managed(app, state, home, port).await.0
}

pub struct PeerShutdown(Option<PeerHub>);
impl PeerShutdown {
    pub async fn close(self) {
        if let Some(h) = self.0 {
            h.close().await
        }
    }
}

pub async fn mount_managed(
    app: Router,
    state: Arc<ApiState>,
    home: PathBuf,
    port: u16,
) -> (Router, PeerShutdown) {
    let Ok((hub, mut incoming)) = PeerHub::new(home.join("peer")) else {
        eprintln!("peer: invalid private storage");
        return (app, PeerShutdown(None));
    };
    if let Err(e) = hub.configure(None).await {
        eprintln!("peer: startup failed: {e}")
    }
    let boot = random();
    let mut shutdown = state.shutdown.subscribe();
    let inbound = business(state, boot);
    let h = hub.clone();
    tokio::spawn(async move {
        let slots = Arc::new(tokio::sync::Semaphore::new(32));
        loop {
            let (conn, mut stop) = tokio::select! {
                biased;
                _=shutdown.changed()=>break,
                Some(pair)=incoming.recv()=>pair,
            };
            let Ok(permit) = slots.clone().try_acquire_owned() else {
                continue;
            };
            let gate = h.clone();
            let remote = conn.remote_id;
            let authorized =
                axum::middleware::from_fn(move |req: Request, next: axum::middleware::Next| {
                    let gate = gate.clone();
                    let remote = remote.clone();
                    async move {
                        if gate.authorized(&remote).await {
                            next.run(req).await
                        } else {
                            err(403, "未获控制权限")
                        }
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
                drop(permit);
            });
        }
        h.close().await;
    });
    let mut routes = Router::new()
        .route("/api/peers", get(list))
        .route("/api/peers/local", patch(configure))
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
struct Config {
    enabled: Option<bool>,
    allow_incoming: Option<bool>,
    discovery: Option<bool>,
    ip: Option<std::net::Ipv4Addr>,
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
        s.ip = Some(v)
    }
    if l.hub.configure(Some(s)).await.is_err() {
        return err(503, "无法保存设置或绑定局域网地址，请检查网络和权限");
    }
    ok(l.hub.list().await)
}
async fn invite(State(l): State<Local>) -> Response {
    match l.hub.invite().await {
        Ok(code) => ok(json!({"code":code})),
        Err(_) => err(409, "请先启用局域网"),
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
    if l.hub.pair(&v.code, v.addr).await.is_err() {
        return err(409, "配对失败，请检查网络并重新邀请");
    }
    ok(Value::Null)
}
#[derive(Deserialize)]
struct Decision {
    id: String,
    approve: bool,
}
async fn decide(State(l): State<Local>, Json(v): Json<Decision>) -> Response {
    if l.hub.decide(&v.id, v.approve).await.is_err() {
        return err(409, "邀请已过期");
    }
    ok(Value::Null)
}
#[derive(Deserialize)]
struct Edit {
    alias: Option<String>,
    allow_control: Option<bool>,
}
async fn change(State(l): State<Local>, Path(id): Path<String>, Json(v): Json<Edit>) -> Response {
    let _lock = l.changes.lock().await;
    let mut s = l.hub.settings().await;
    let Some(p) = s.peers.get_mut(&id) else {
        return err(404, "unknown peer");
    };
    if let Some(a) = v.alias {
        p.alias = a.chars().take(48).collect()
    }
    if let Some(a) = v.allow_control {
        p.allow_control = a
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
    match timeout(Duration::from_secs(60), forward(&l.hub, req)).await {
        Ok(Ok(r)) => r,
        Ok(Err(_)) => err(502, "目标不可达或未授权"),
        Err(_) => err(504, "请求超时，结果待确认"),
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
    let uri = if rest == "status" || rest.starts_with("status?") {
        "/status"
    } else {
        rest.strip_prefix("proxy")
            .ok_or_else(|| anyhow::anyhow!("path"))?
    };
    let file = uri
        .split('?')
        .next()
        .is_some_and(|path| path.ends_with("/files"));
    let (conn, mut stop) = transport.open_stream(peer).await?;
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
