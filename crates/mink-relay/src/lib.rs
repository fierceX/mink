#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail, ensure};
use aws_lc_rs::constant_time::verify_slices_are_equal;
use base64::Engine;
use mink_peer::ws::{
    WsMessage, WsStream, write_http_response, ws_server_read_request, ws_server_upgrade,
};
use mink_peer::{BoxedIo, PeerIdentity, is_valid_peer_id, random};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::TcpListener;
#[cfg(test)]
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};

#[derive(Clone)]
pub struct RelayServerConfig {
    pub bind: SocketAddr,
    pub allow_peers: Vec<String>,
    pub tokens: Vec<String>,
    pub unsafe_open_dev: bool,
    pub tls_cert_pem: Option<PathBuf>,
    pub tls_key_pem: Option<PathBuf>,
    pub max_bridges_per_peer: usize,
    pub max_total_bridges: usize,
    pub bridge_idle_timeout: Duration,
    pub rendezvous_timeout: Duration,
    pub max_dials_per_minute: usize,
    pub control_ping_interval: Duration,
    pub control_idle_timeout: Duration,
}

impl Default for RelayServerConfig {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1:8443".parse().unwrap(),
            allow_peers: Vec::new(),
            tokens: Vec::new(),
            unsafe_open_dev: false,
            tls_cert_pem: None,
            tls_key_pem: None,
            max_bridges_per_peer: 8,
            max_total_bridges: 128,
            bridge_idle_timeout: Duration::from_secs(120),
            rendezvous_timeout: Duration::from_secs(10),
            max_dials_per_minute: 60,
            control_ping_interval: Duration::from_secs(30),
            control_idle_timeout: Duration::from_secs(65),
        }
    }
}

struct PairWindowState {
    gate_token: String,
    until: Instant,
}

struct OnlinePeer {
    conn_id: u64,
    accept_api: bool,
    pair_window: Option<PairWindowState>,
    tx: mpsc::Sender<String>,
    dial_times: VecDeque<Instant>,
    active_bridges: usize,
}

enum BridgeSide {
    Waiting {
        tx: oneshot::Sender<WsStream<BoxedIo>>,
    },
    Arrived,
}

struct PendingCall {
    caller_id: String,
    target_id: String,
    caller_token: String,
    target_token: String,
    caller_joined: bool,
    target_joined: bool,
    expires: Instant,
    waiter: Option<BridgeSide>,
    caller_notify: Option<(String, mpsc::Sender<String>)>,
}

struct RelayState {
    config: RelayServerConfig,
    next_conn_id: u64,
    peers: HashMap<String, OnlinePeer>,
    calls: HashMap<String, PendingCall>,
    total_bridges: AtomicUsize,
}

impl RelayState {
    fn verify_bearer(&self, auth_header: Option<&str>) -> bool {
        if self.config.tokens.is_empty() {
            return true;
        }
        let Some(raw) = auth_header else {
            return false;
        };
        let Some(token) = raw.strip_prefix("Bearer ").map(str::trim) else {
            return false;
        };
        if token.is_empty() {
            return false;
        }
        let mut matched = false;
        for allowed in &self.config.tokens {
            if verify_slices_are_equal(token.as_bytes(), allowed.as_bytes()).is_ok() {
                matched = true;
            }
        }
        matched
    }

    fn peer_allowed(&self, peer_id: &str) -> bool {
        self.config.allow_peers.is_empty()
            || self
                .config
                .allow_peers
                .iter()
                .any(|p| p.eq_ignore_ascii_case(peer_id))
    }
}

pub struct RelayServer {
    addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl RelayServer {
    pub async fn bind(config: RelayServerConfig) -> Result<Self> {
        ensure!(
            config.unsafe_open_dev || !config.allow_peers.is_empty() || !config.tokens.is_empty(),
            "refusing open relay startup: configure --allow-peer and/or --token (or --unsafe-open-dev for local testing)"
        );
        for p in &config.allow_peers {
            ensure!(is_valid_peer_id(p), "invalid allow_peer id");
        }
        let tls = match (&config.tls_cert_pem, &config.tls_key_pem) {
            (Some(c), Some(k)) => Some(load_tls_acceptor(c, k)?),
            (None, None) => None,
            _ => bail!("both --tls-cert and --tls-key must be specified together"),
        };

        let listener = TcpListener::bind(config.bind).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(RelayState {
            config,
            next_conn_id: 1,
            peers: HashMap::new(),
            calls: HashMap::new(),
            total_bridges: AtomicUsize::new(0),
        }));
        let (shutdown, mut stop_rx) = watch::channel(false);

        let gc_state = state.clone();
        let mut gc_stop = stop_rx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                tokio::select! {
                    _ = gc_stop.changed() => break,
                    _ = interval.tick() => {
                        let now = Instant::now();
                        let mut g = gc_state.lock().await;
                        g.calls.retain(|_, c| c.expires > now);
                    }
                }
            }
        });

        let task = tokio::spawn(async move {
            let conn_slots = Arc::new(tokio::sync::Semaphore::new(512));
            loop {
                let accepted = tokio::select! {
                    _ = stop_rx.changed() => break,
                    res = listener.accept() => res,
                };
                let Ok((tcp, _)) = accepted else { break };
                let _ = tcp.set_nodelay(true);
                let Ok(permit) = conn_slots.clone().try_acquire_owned() else {
                    continue;
                };
                let st = state.clone();
                let tls = tls.clone();
                let mut conn_stop = stop_rx.clone();
                let conn_stop2 = conn_stop.clone();
                tokio::spawn(async move {
                    let io: BoxedIo = if let Some(acceptor) = tls {
                        let Ok(Ok(t)) =
                            tokio::time::timeout(Duration::from_secs(5), acceptor.accept(tcp))
                                .await
                        else {
                            drop(permit);
                            return;
                        };
                        Box::new(t)
                    } else {
                        Box::new(tcp)
                    };
                    tokio::select! {
                        biased;
                        _ = conn_stop.changed() => {},
                        _ = handle_connection(st, io, conn_stop2) => {},
                    }
                    drop(permit);
                });
            }
        });

        Ok(Self {
            addr,
            shutdown,
            task,
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.task.await;
    }
}

async fn handle_connection(
    state: Arc<Mutex<RelayState>>,
    mut io: BoxedIo,
    stop: watch::Receiver<bool>,
) {
    let Ok(req) = ws_server_read_request(&mut io).await else {
        return;
    };
    let path = req.path.split('?').next().unwrap_or(&req.path).to_owned();
    if path == "/healthz" {
        let _ = write_http_response(&mut io, 200, "OK", r#"{"ok":true}"#).await;
        return;
    }

    let authorized = {
        let g = state.lock().await;
        g.verify_bearer(req.header("authorization"))
    };
    if !authorized {
        let _ =
            write_http_response(&mut io, 401, "Unauthorized", r#"{"error":"unauthorized"}"#).await;
        return;
    }

    if path == "/v1/control" {
        let Ok(ws) = ws_server_upgrade(io, &req).await else {
            return;
        };
        handle_control(state, ws, stop).await;
        return;
    }

    if let Some(call_id) = path.strip_prefix("/v1/bridge/") {
        let bridge_token = req.header("x-mink-bridge-token").unwrap_or("").to_owned();
        if call_id.is_empty() || bridge_token.is_empty() {
            let _ =
                write_http_response(&mut io, 403, "Forbidden", r#"{"error":"forbidden"}"#).await;
            return;
        }
        handle_bridge(state, io, &req, call_id.to_owned(), bridge_token).await;
        return;
    }

    let _ = write_http_response(&mut io, 404, "Not Found", r#"{"error":"not found"}"#).await;
}

async fn handle_control(
    state: Arc<Mutex<RelayState>>,
    mut ws: WsStream<BoxedIo>,
    mut stop: watch::Receiver<bool>,
) {
    let nonce = random();
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let challenge = json!({
        "type": "challenge",
        "nonce": nonce,
        "ts": ts,
    })
    .to_string();
    if ws.send_text(&challenge).await.is_err() {
        return;
    }

    let auth_msg = match tokio::time::timeout(Duration::from_secs(5), ws.recv_message()).await {
        Ok(Ok(WsMessage::Text(txt))) => txt,
        _ => return,
    };
    let Ok(val) = serde_json::from_str::<Value>(&auth_msg) else {
        return;
    };
    if val["type"].as_str() != Some("auth") {
        return;
    }
    let Some(peer_id) = val["peer_id"].as_str().map(str::to_owned) else {
        return;
    };
    let Some(sig_hex) = val["signature"].as_str() else {
        return;
    };
    let accept_api = val["accept_api"].as_bool().unwrap_or(false);
    let probe = val["probe"].as_bool().unwrap_or(false);
    let Ok(sig) = hex::decode(sig_hex) else {
        return;
    };
    let signed_payload = format!("mink-relay-auth-v1\n{nonce}\n{ts}\n{peer_id}");
    if PeerIdentity::verify(&peer_id, signed_payload.as_bytes(), &sig).is_err() {
        let _ = ws
            .send_text(&json!({"type":"error","message":"invalid signature"}).to_string())
            .await;
        return;
    }

    if probe {
        let allowed = state.lock().await.peer_allowed(&peer_id);
        if !allowed {
            let _ = ws
                .send_text(&json!({"type":"error","message":"peer not allowed"}).to_string())
                .await;
            return;
        }
        let _ = ws
            .send_text(&json!({"type":"authenticated","peer_id":peer_id,"probe":true}).to_string())
            .await;
        let _ = ws.send_close().await;
        return;
    }

    let (tx, mut rx) = mpsc::channel::<String>(64);
    let (conn_id, ping_every, idle_timeout) = {
        let mut g = state.lock().await;
        if !g.peer_allowed(&peer_id) {
            let _ = ws
                .send_text(&json!({"type":"error","message":"peer not allowed"}).to_string())
                .await;
            return;
        }
        let cid = g.next_conn_id;
        g.next_conn_id += 1;
        let ping_every = g.config.control_ping_interval;
        let idle_timeout = g.config.control_idle_timeout;
        g.peers.insert(
            peer_id.clone(),
            OnlinePeer {
                conn_id: cid,
                accept_api,
                pair_window: None,
                tx: tx.clone(),
                dial_times: VecDeque::new(),
                active_bridges: 0,
            },
        );
        (cid, ping_every, idle_timeout)
    };
    if ws
        .send_text(&json!({"type":"authenticated","peer_id":peer_id}).to_string())
        .await
        .is_err()
    {
        cleanup_peer(&state, &peer_id, conn_id).await;
        return;
    }

    let (mut reader, mut writer) = ws.split_control();
    let (pong_tx, mut pong_rx) = mpsc::channel::<Vec<u8>>(8);
    let (in_tx, mut in_rx) = mpsc::channel::<String>(32);

    let reader_task = tokio::spawn(async move {
        while let Ok(Some(msg)) = reader.recv_text_with_timeout(&pong_tx, idle_timeout).await {
            if in_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    let mut ping_interval = tokio::time::interval(ping_every);
    ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ping_interval.tick().await;

    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            pong = pong_rx.recv() => {
                let Some(p) = pong else { break };
                if writer.send_pong(&p).await.is_err() {
                    break;
                }
            }
            out = rx.recv() => {
                let Some(msg) = out else { break };
                if writer.send_text(&msg).await.is_err() {
                    break;
                }
            }
            incoming = in_rx.recv() => {
                let Some(msg) = incoming else { break };
                handle_control_msg(&state, &peer_id, conn_id, &tx, &msg).await;
            }
            _ = ping_interval.tick() => {
                if writer.send_ping(b"k").await.is_err() {
                    break;
                }
            }
        }
    }

    reader_task.abort();
    let _ = writer.send_close().await;
    cleanup_peer(&state, &peer_id, conn_id).await;
}

async fn cleanup_peer(state: &Arc<Mutex<RelayState>>, peer_id: &str, conn_id: u64) {
    let mut g = state.lock().await;
    if g.peers.get(peer_id).is_some_and(|p| p.conn_id == conn_id) {
        g.peers.remove(peer_id);
    }
}

async fn handle_control_msg(
    state: &Arc<Mutex<RelayState>>,
    peer_id: &str,
    conn_id: u64,
    tx: &mpsc::Sender<String>,
    raw: &str,
) {
    let Ok(v) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    match v["type"].as_str() {
        Some("update_state") => {
            if let Some(accept_api) = v["accept_api"].as_bool() {
                let mut g = state.lock().await;
                if let Some(p) = g.peers.get_mut(peer_id)
                    && p.conn_id == conn_id
                {
                    p.accept_api = accept_api;
                }
            }
        }
        Some("pair_window") => {
            let open = v["open"].as_bool().unwrap_or(false);
            let mut g = state.lock().await;
            if let Some(p) = g.peers.get_mut(peer_id)
                && p.conn_id == conn_id
            {
                if open
                    && let Some(gate_token) = v["gate_token"].as_str()
                    && gate_token.len() == 64
                {
                    let ttl = v["ttl_secs"].as_u64().unwrap_or(120).min(180);
                    p.pair_window = Some(PairWindowState {
                        gate_token: gate_token.to_owned(),
                        until: Instant::now() + Duration::from_secs(ttl),
                    });
                } else {
                    p.pair_window = None;
                }
            }
        }
        Some("reject") => {
            let Some(call_id) = v["call_id"].as_str() else {
                return;
            };
            let mut g = state.lock().await;
            if let Some(c) = g.calls.get(call_id)
                && c.target_id == peer_id
                && let Some(call) = g.calls.remove(call_id)
                && let Some((req_id, caller_tx)) = call.caller_notify
            {
                let _ = caller_tx.try_send(
                    json!({
                        "type": "dial_err",
                        "req_id": req_id,
                        "code": "rejected",
                        "message": v["reason"].as_str().unwrap_or("rejected by peer"),
                    })
                    .to_string(),
                );
            }
        }
        Some("dial") => {
            let Some(req_id) = v["req_id"].as_str() else {
                return;
            };
            let Some(target_id) = v["target_id"].as_str() else {
                return;
            };
            let Some(purpose) = v["purpose"].as_str() else {
                return;
            };
            if !matches!(purpose, "api" | "pair") || target_id == peer_id {
                let _ = tx.try_send(
                    json!({
                        "type": "dial_err",
                        "req_id": req_id,
                        "code": "unauthorized",
                        "message": "invalid dial request",
                    })
                    .to_string(),
                );
                return;
            }
            let gate_token = v["gate_token"].as_str().unwrap_or("");
            let now = Instant::now();
            let mut g = state.lock().await;
            let max_dials = g.config.max_dials_per_minute;
            let max_per_peer = g.config.max_bridges_per_peer;
            let max_total = g.config.max_total_bridges;
            let rendezvous_ttl = g.config.rendezvous_timeout;

            let total_now = g.total_bridges.load(Ordering::Relaxed);
            let Some(caller) = g.peers.get_mut(peer_id) else {
                return;
            };
            if caller.conn_id != conn_id {
                return;
            }
            while caller
                .dial_times
                .front()
                .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(60))
            {
                caller.dial_times.pop_front();
            }
            if caller.dial_times.len() >= max_dials {
                let _ = tx.try_send(
                    json!({
                        "type": "dial_err",
                        "req_id": req_id,
                        "code": "rate_limited",
                        "message": "dial rate limit exceeded",
                    })
                    .to_string(),
                );
                return;
            }
            if caller.active_bridges >= max_per_peer || total_now >= max_total {
                let _ = tx.try_send(
                    json!({
                        "type": "dial_err",
                        "req_id": req_id,
                        "code": "busy",
                        "message": "relay bridge capacity exceeded",
                    })
                    .to_string(),
                );
                return;
            }
            caller.dial_times.push_back(now);

            let Some(target) = g.peers.get(target_id) else {
                let _ = tx.try_send(
                    json!({
                        "type": "dial_err",
                        "req_id": req_id,
                        "code": "offline",
                        "message": "target peer offline on relay",
                    })
                    .to_string(),
                );
                return;
            };
            if purpose == "api" && !target.accept_api {
                let _ = tx.try_send(
                    json!({
                        "type": "dial_err",
                        "req_id": req_id,
                        "code": "unauthorized",
                        "message": "target peer does not allow incoming relay connections",
                    })
                    .to_string(),
                );
                return;
            }
            if purpose == "pair" {
                let window_ok = target.pair_window.as_ref().is_some_and(|w| {
                    w.until > now
                        && !gate_token.is_empty()
                        && verify_slices_are_equal(w.gate_token.as_bytes(), gate_token.as_bytes())
                            .is_ok()
                });
                if !window_ok {
                    let _ = tx.try_send(
                        json!({
                            "type": "dial_err",
                            "req_id": req_id,
                            "code": "unauthorized",
                            "message": "pairing window closed or invalid invite secret",
                        })
                        .to_string(),
                    );
                    return;
                }
            }
            if target.active_bridges >= max_per_peer {
                let _ = tx.try_send(
                    json!({
                        "type": "dial_err",
                        "req_id": req_id,
                        "code": "busy",
                        "message": "target bridge capacity exceeded",
                    })
                    .to_string(),
                );
                return;
            }
            let target_tx = target.tx.clone();
            let call_id = random();
            let caller_token = random();
            let target_token = random();
            g.calls.insert(
                call_id.clone(),
                PendingCall {
                    caller_id: peer_id.to_owned(),
                    target_id: target_id.to_owned(),
                    caller_token: caller_token.clone(),
                    target_token: target_token.clone(),
                    caller_joined: false,
                    target_joined: false,
                    expires: now + rendezvous_ttl,
                    waiter: None,
                    caller_notify: Some((req_id.to_owned(), tx.clone())),
                },
            );
            let _ = target_tx.try_send(
                json!({
                    "type": "incoming",
                    "call_id": call_id,
                    "from_id": peer_id,
                    "purpose": purpose,
                    "bridge_token": target_token,
                })
                .to_string(),
            );
            let _ = tx.try_send(
                json!({
                    "type": "dial_ok",
                    "req_id": req_id,
                    "call_id": call_id,
                    "bridge_token": caller_token,
                })
                .to_string(),
            );
        }
        _ => {}
    }
}

enum JoinAction {
    Wait(oneshot::Receiver<WsStream<BoxedIo>>),
    Paired(oneshot::Sender<WsStream<BoxedIo>>),
}

async fn handle_bridge(
    state: Arc<Mutex<RelayState>>,
    mut io: BoxedIo,
    req: &mink_peer::ws::HttpUpgradeRequest,
    call_id: String,
    token: String,
) {
    let (action, caller_id, target_id, rendezvous_timeout, idle_timeout) = {
        let mut g = state.lock().await;
        let rendezvous_timeout = g.config.rendezvous_timeout;
        let idle_timeout = g.config.bridge_idle_timeout;
        let max_per_peer = g.config.max_bridges_per_peer;
        let max_total = g.config.max_total_bridges;
        let total_now = g.total_bridges.load(Ordering::Relaxed);
        let Some(call) = g.calls.get_mut(&call_id) else {
            drop(g);
            let _ =
                write_http_response(&mut io, 404, "Not Found", r#"{"error":"unknown call"}"#).await;
            return;
        };
        if call.expires <= Instant::now() {
            g.calls.remove(&call_id);
            drop(g);
            let _ = write_http_response(&mut io, 410, "Gone", r#"{"error":"expired call"}"#).await;
            return;
        }
        let is_caller =
            verify_slices_are_equal(token.as_bytes(), call.caller_token.as_bytes()).is_ok();
        let is_target =
            verify_slices_are_equal(token.as_bytes(), call.target_token.as_bytes()).is_ok();
        if (!is_caller && !is_target)
            || (is_caller && call.caller_joined)
            || (is_target && call.target_joined)
        {
            drop(g);
            let _ = write_http_response(&mut io, 403, "Forbidden", r#"{"error":"invalid token"}"#)
                .await;
            return;
        }
        if is_caller {
            call.caller_joined = true;
        } else {
            call.target_joined = true;
        }
        let caller_id = call.caller_id.clone();
        let target_id = call.target_id.clone();
        let action = match call.waiter.take() {
            None => {
                if total_now >= max_total {
                    g.calls.remove(&call_id);
                    drop(g);
                    let _ = write_http_response(
                        &mut io,
                        429,
                        "Too Many Requests",
                        r#"{"error":"bridge limit"}"#,
                    )
                    .await;
                    return;
                }
                let (tx, rx) = oneshot::channel();
                call.waiter = Some(BridgeSide::Waiting { tx });
                JoinAction::Wait(rx)
            }
            Some(BridgeSide::Waiting { tx }) => {
                call.waiter = Some(BridgeSide::Arrived);
                g.calls.remove(&call_id);
                if g.peers
                    .get(&caller_id)
                    .is_some_and(|p| p.active_bridges >= max_per_peer)
                    || g.peers
                        .get(&target_id)
                        .is_some_and(|p| p.active_bridges >= max_per_peer)
                {
                    drop(g);
                    let _ = write_http_response(
                        &mut io,
                        429,
                        "Too Many Requests",
                        r#"{"error":"peer bridge limit"}"#,
                    )
                    .await;
                    return;
                }
                JoinAction::Paired(tx)
            }
            Some(BridgeSide::Arrived) => {
                g.calls.remove(&call_id);
                drop(g);
                let _ =
                    write_http_response(&mut io, 409, "Conflict", r#"{"error":"already joined"}"#)
                        .await;
                return;
            }
        };
        (
            action,
            caller_id,
            target_id,
            rendezvous_timeout,
            idle_timeout,
        )
    };

    let Ok(ws) = ws_server_upgrade(io, req).await else {
        let mut g = state.lock().await;
        g.calls.remove(&call_id);
        return;
    };

    match action {
        JoinAction::Wait(rx) => {
            let Ok(Ok(peer_ws)) = tokio::time::timeout(rendezvous_timeout, rx).await else {
                let mut g = state.lock().await;
                g.calls.remove(&call_id);
                return;
            };
            {
                let mut g = state.lock().await;
                g.total_bridges.fetch_add(1, Ordering::Relaxed);
                if let Some(p) = g.peers.get_mut(&caller_id) {
                    p.active_bridges += 1;
                }
                if let Some(p) = g.peers.get_mut(&target_id) {
                    p.active_bridges += 1;
                }
            }
            pump_bridge(ws, peer_ws, idle_timeout).await;
            let mut g = state.lock().await;
            g.total_bridges.fetch_sub(1, Ordering::Relaxed);
            if let Some(p) = g.peers.get_mut(&caller_id) {
                p.active_bridges = p.active_bridges.saturating_sub(1);
            }
            if let Some(p) = g.peers.get_mut(&target_id) {
                p.active_bridges = p.active_bridges.saturating_sub(1);
            }
        }
        JoinAction::Paired(tx) => {
            let _ = tx.send(ws);
        }
    }
}

async fn pump_bridge(a: WsStream<BoxedIo>, b: WsStream<BoxedIo>, idle_timeout: Duration) {
    let (mut ar, mut aw) = a.split_control();
    let (mut br, mut bw) = b.split_control();
    let last_activity = Arc::new(AtomicU64::new(0));
    let start = Instant::now();
    let touch = {
        let last = last_activity.clone();
        move || {
            last.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
        }
    };

    let (a_pong_tx, mut a_pong_rx) = mpsc::channel::<Vec<u8>>(8);
    let (b_pong_tx, mut b_pong_rx) = mpsc::channel::<Vec<u8>>(8);
    let (a_to_b_tx, mut a_to_b_rx) = mpsc::channel::<Vec<u8>>(32);
    let (b_to_a_tx, mut b_to_a_rx) = mpsc::channel::<Vec<u8>>(32);

    let r1 = {
        let touch = touch.clone();
        tokio::spawn(async move {
            while let Ok(Some(data)) = ar.recv_binary_with_activity(&a_pong_tx, &touch).await {
                if a_to_b_tx.send(data).await.is_err() {
                    break;
                }
            }
        })
    };

    let r2 = {
        let touch = touch.clone();
        tokio::spawn(async move {
            while let Ok(Some(data)) = br.recv_binary_with_activity(&b_pong_tx, &touch).await {
                if b_to_a_tx.send(data).await.is_err() {
                    break;
                }
            }
        })
    };

    let mut w1 = tokio::spawn(async move {
        let mut pong_open = true;
        loop {
            tokio::select! {
                biased;
                pong = a_pong_rx.recv(), if pong_open => {
                    match pong {
                        Some(p) => {
                            if aw.send_pong(&p).await.is_err() { break; }
                        }
                        None => pong_open = false,
                    }
                }
                data = b_to_a_rx.recv() => {
                    let Some(d) = data else { break };
                    if aw.send_binary(&d).await.is_err() { break; }
                }
            }
        }
        let _ = aw.send_close().await;
        let _ = aw.shutdown().await;
    });

    let mut w2 = tokio::spawn(async move {
        let mut pong_open = true;
        loop {
            tokio::select! {
                biased;
                pong = b_pong_rx.recv(), if pong_open => {
                    match pong {
                        Some(p) => {
                            if bw.send_pong(&p).await.is_err() { break; }
                        }
                        None => pong_open = false,
                    }
                }
                data = a_to_b_rx.recv() => {
                    let Some(d) = data else { break };
                    if bw.send_binary(&d).await.is_err() { break; }
                }
            }
        }
        let _ = bw.send_close().await;
        let _ = bw.shutdown().await;
    });

    let watchdog = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tick.tick().await;
            let now_ms = start.elapsed().as_millis() as u64;
            let prev = last_activity.load(Ordering::Relaxed);
            if now_ms.saturating_sub(prev) >= idle_timeout.as_millis() as u64 {
                break;
            }
        }
    });

    let r1_h = r1.abort_handle();
    let r2_h = r2.abort_handle();
    let w1_h = w1.abort_handle();
    let w2_h = w2.abort_handle();
    let wd_h = watchdog.abort_handle();

    tokio::select! {
        _ = &mut w1 => {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut w2).await;
        }
        _ = &mut w2 => {
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut w1).await;
        }
        _ = watchdog => {}
    }

    r1_h.abort();
    r2_h.abort();
    w1_h.abort();
    w2_h.abort();
    wd_h.abort();
}

fn parse_pem_blocks(pem: &str) -> Result<Vec<(String, Vec<u8>)>> {
    let mut blocks = Vec::new();
    let mut current_label: Option<String> = None;
    let mut b64 = String::new();
    for line in pem.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("-----BEGIN ")
            && let Some(label) = rest.strip_suffix("-----")
        {
            current_label = Some(label.to_owned());
            b64.clear();
        } else if let Some(rest) = line.strip_prefix("-----END ")
            && let Some(label) = rest.strip_suffix("-----")
        {
            let expected = current_label.take().context("unexpected PEM END")?;
            ensure!(expected == label, "mismatched PEM label");
            let der = base64::engine::general_purpose::STANDARD.decode(&b64)?;
            blocks.push((label.to_owned(), der));
            b64.clear();
        } else if current_label.is_some() {
            b64.push_str(line);
        }
    }
    ensure!(current_label.is_none(), "unterminated PEM block");
    Ok(blocks)
}

fn load_tls_acceptor(cert_path: &Path, key_path: &Path) -> Result<TlsAcceptor> {
    let cert_pem = std::fs::read_to_string(cert_path)?;
    let key_pem = std::fs::read_to_string(key_path)?;
    let certs: Vec<CertificateDer<'static>> = parse_pem_blocks(&cert_pem)?
        .into_iter()
        .filter(|(label, _)| label == "CERTIFICATE")
        .map(|(_, der)| CertificateDer::from(der))
        .collect();
    ensure!(!certs.is_empty(), "no certificates found in PEM file");
    let key_der = parse_pem_blocks(&key_pem)?
        .into_iter()
        .find_map(|(label, der)| match label.as_str() {
            "PRIVATE KEY" | "EC PRIVATE KEY" | "RSA PRIVATE KEY" => {
                PrivateKeyDer::try_from(der).ok()
            }
            _ => None,
        })
        .context("no supported private key found in PEM file")?;
    let cfg = ServerConfig::builder_with_provider(Arc::new(
        tokio_rustls::rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(certs, key_der)?;
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mink_peer::ws::ws_client_handshake;

    async fn auth_peer(
        addr: SocketAddr,
        identity: &PeerIdentity,
        bearer: Option<&str>,
        accept_api: bool,
    ) -> Result<WsStream<BoxedIo>> {
        let tcp: BoxedIo = Box::new(TcpStream::connect(addr).await?);
        let headers: Vec<(&str, &str)> = bearer
            .map(|t| vec![("Authorization", t)])
            .unwrap_or_default();
        let mut ws = ws_client_handshake(tcp, "127.0.0.1", "/v1/control", &headers).await?;
        let WsMessage::Text(challenge_raw) = ws.recv_message().await? else {
            bail!("expected challenge");
        };
        let challenge: Value = serde_json::from_str(&challenge_raw)?;
        let nonce = challenge["nonce"].as_str().unwrap();
        let ts = challenge["ts"].as_u64().unwrap();
        let msg = format!("mink-relay-auth-v1\n{nonce}\n{ts}\n{}", identity.id);
        let sig = hex::encode(identity.sign(msg.as_bytes()));
        ws.send_text(
            &json!({
                "type": "auth",
                "peer_id": identity.id,
                "signature": sig,
                "accept_api": accept_api,
            })
            .to_string(),
        )
        .await?;
        let WsMessage::Text(reply) = ws.recv_message().await? else {
            bail!("expected auth reply");
        };
        let v: Value = serde_json::from_str(&reply)?;
        ensure!(
            v["type"].as_str() == Some("authenticated"),
            "auth failed: {v}"
        );
        Ok(ws)
    }

    #[tokio::test]
    async fn fail_closed_without_auth_policy() {
        let res = RelayServer::bind(RelayServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            ..Default::default()
        })
        .await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn token_rotation_signature_allowlist_and_bridge_work() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a = PeerIdentity::load(&tmp.path().join("a"))?;
        let b = PeerIdentity::load(&tmp.path().join("b"))?;
        let c = PeerIdentity::load(&tmp.path().join("c"))?;

        let server = RelayServer::bind(RelayServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            allow_peers: vec![a.id.clone(), b.id.clone()],
            tokens: vec!["tok-primary".into(), "tok-secondary".into()],
            ..Default::default()
        })
        .await?;
        let addr = server.local_addr();

        // Missing/bad bearer token is rejected pre-upgrade.
        assert!(auth_peer(addr, &a, None, true).await.is_err());
        assert!(
            auth_peer(addr, &a, Some("Bearer wrong"), true)
                .await
                .is_err()
        );

        // Non-allowlisted peer C rejected even with valid token.
        assert!(
            auth_peer(addr, &c, Some("Bearer tok-primary"), true)
                .await
                .is_err()
        );

        // Spoofed signature claiming A's id signed by C is rejected.
        {
            let tcp: BoxedIo = Box::new(TcpStream::connect(addr).await?);
            let mut ws = ws_client_handshake(
                tcp,
                "127.0.0.1",
                "/v1/control",
                &[("Authorization", "Bearer tok-primary")],
            )
            .await?;
            let WsMessage::Text(ch) = ws.recv_message().await? else {
                bail!("expected challenge");
            };
            let v: Value = serde_json::from_str(&ch)?;
            let msg = format!(
                "mink-relay-auth-v1\n{}\n{}\n{}",
                v["nonce"].as_str().unwrap(),
                v["ts"].as_u64().unwrap(),
                a.id
            );
            let bad_sig = hex::encode(c.sign(msg.as_bytes()));
            ws.send_text(
                &json!({"type":"auth","peer_id":a.id,"signature":bad_sig,"accept_api":true})
                    .to_string(),
            )
            .await?;
            let WsMessage::Text(err_msg) = ws.recv_message().await? else {
                bail!("expected error");
            };
            assert!(err_msg.contains("invalid signature"));
        }

        // A connects with primary token; B connects with secondary token.
        let mut ws_a = auth_peer(addr, &a, Some("Bearer tok-primary"), false).await?;
        let mut ws_b = auth_peer(addr, &b, Some("Bearer tok-secondary"), true).await?;

        // Pair dial without gate_token when pair_window closed fails.
        ws_a.send_text(
            &json!({"type":"dial","req_id":"r0","target_id":b.id,"purpose":"pair"}).to_string(),
        )
        .await?;
        let WsMessage::Text(r0) = ws_a.recv_message().await? else {
            bail!("expected dial_err");
        };
        assert!(r0.contains("dial_err"));

        // B opens pair window with gate_token, A dials with matching gate_token -> bridge works!
        let gate = "f".repeat(64);
        ws_b.send_text(
            &json!({"type":"pair_window","open":true,"gate_token":gate,"ttl_secs":30}).to_string(),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        ws_a.send_text(
            &json!({"type":"dial","req_id":"r1","target_id":b.id,"purpose":"pair","gate_token":gate})
                .to_string(),
        )
        .await?;
        let WsMessage::Text(ok_a) = ws_a.recv_message().await? else {
            bail!("expected dial_ok");
        };
        let WsMessage::Text(inc_b) = ws_b.recv_message().await? else {
            bail!("expected incoming");
        };
        let ok_v: Value = serde_json::from_str(&ok_a)?;
        let inc_v: Value = serde_json::from_str(&inc_b)?;
        assert_eq!(ok_v["type"], "dial_ok");
        assert_eq!(inc_v["type"], "incoming");
        let call_id = ok_v["call_id"].as_str().unwrap();
        let bridge_path = format!("/v1/bridge/{call_id}");
        let tok_a = [
            ("Authorization", "Bearer tok-primary"),
            (
                "X-Mink-Bridge-Token",
                ok_v["bridge_token"].as_str().unwrap(),
            ),
        ];
        let tok_b = [
            ("Authorization", "Bearer tok-secondary"),
            (
                "X-Mink-Bridge-Token",
                inc_v["bridge_token"].as_str().unwrap(),
            ),
        ];

        let (bridge_a, bridge_b) = tokio::try_join!(
            ws_client_handshake(
                Box::new(TcpStream::connect(addr).await?) as BoxedIo,
                "127.0.0.1",
                &bridge_path,
                &tok_a,
            ),
            ws_client_handshake(
                Box::new(TcpStream::connect(addr).await?) as BoxedIo,
                "127.0.0.1",
                &bridge_path,
                &tok_b,
            ),
        )?;
        let mut ba = bridge_a;
        let mut bb = bridge_b;
        ba.send_binary(b"end-to-end-cipher").await?;
        assert_eq!(
            bb.recv_message().await?,
            WsMessage::Binary(b"end-to-end-cipher".to_vec())
        );

        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn control_heartbeat_keeps_idle_connection_alive_past_idle_timeout() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a = PeerIdentity::load(&tmp.path().join("a"))?;
        let b = PeerIdentity::load(&tmp.path().join("b"))?;
        let server = RelayServer::bind(RelayServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            allow_peers: vec![a.id.clone(), b.id.clone()],
            tokens: vec!["tok".into()],
            control_ping_interval: Duration::from_millis(40),
            control_idle_timeout: Duration::from_millis(120),
            ..Default::default()
        })
        .await?;
        let addr = server.local_addr();

        let ws_a = auth_peer(addr, &a, Some("Bearer tok"), false).await?;
        let ws_b = auth_peer(addr, &b, Some("Bearer tok"), true).await?;
        let (mut ra, mut wa) = ws_a.split_control();
        let (mut rb, mut wb) = ws_b.split_control();
        let (pa_tx, mut pa_rx) = mpsc::channel::<Vec<u8>>(8);
        let (pb_tx, mut pb_rx) = mpsc::channel::<Vec<u8>>(8);
        let (in_a_tx, mut in_a_rx) = mpsc::channel::<String>(8);
        let (in_b_tx, mut in_b_rx) = mpsc::channel::<String>(8);

        let ta = tokio::spawn(async move {
            while let Ok(Some(msg)) = ra
                .recv_text_with_timeout(&pa_tx, Duration::from_millis(120))
                .await
            {
                let _ = in_a_tx.send(msg).await;
            }
        });
        let tb = tokio::spawn(async move {
            while let Ok(Some(msg)) = rb
                .recv_text_with_timeout(&pb_tx, Duration::from_millis(120))
                .await
            {
                let _ = in_b_tx.send(msg).await;
            }
        });
        let (out_a_tx, mut out_a_rx) = mpsc::channel::<String>(8);
        let pa = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(p) = pa_rx.recv() => {
                        if wa.send_pong(&p).await.is_err() {
                            break;
                        }
                    }
                    Some(txt) = out_a_rx.recv() => {
                        if wa.send_text(&txt).await.is_err() {
                            break;
                        }
                    }
                    else => break,
                }
            }
        });
        let pb = tokio::spawn(async move {
            while let Some(p) = pb_rx.recv().await {
                if wb.send_pong(&p).await.is_err() {
                    break;
                }
            }
        });

        // Stay completely idle for > 2.5x idle_timeout; WS pings must reset the deadline.
        tokio::time::sleep(Duration::from_millis(320)).await;
        assert!(!ta.is_finished(), "peer A reader should still be alive");
        assert!(!tb.is_finished(), "peer B reader should still be alive");

        out_a_tx
            .send(
                json!({"type":"dial","req_id":"r-idle","target_id":b.id,"purpose":"api"})
                    .to_string(),
            )
            .await?;
        let reply: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), in_a_rx.recv())
                .await?
                .context("expected dial_ok after idle period")?,
        )?;
        assert_eq!(reply["type"], "dial_ok", "{reply}");
        let inc: Value = serde_json::from_str(
            &tokio::time::timeout(Duration::from_secs(2), in_b_rx.recv())
                .await?
                .context("expected incoming on peer B after idle period")?,
        )?;
        assert_eq!(inc["type"], "incoming", "{inc}");

        ta.abort();
        tb.abort();
        pa.abort();
        pb.abort();
        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn probe_auth_does_not_evict_live_peer() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a = PeerIdentity::load(&tmp.path().join("a"))?;
        let b = PeerIdentity::load(&tmp.path().join("b"))?;
        let server = RelayServer::bind(RelayServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            allow_peers: vec![a.id.clone(), b.id.clone()],
            tokens: vec!["tok".into()],
            ..Default::default()
        })
        .await?;
        let addr = server.local_addr();

        let mut ws_a = auth_peer(addr, &a, Some("Bearer tok"), true).await?;
        let mut ws_b = auth_peer(addr, &b, Some("Bearer tok"), true).await?;

        // Run a probe auth as Peer A and close it; live ws_a must remain registered.
        {
            let tcp: BoxedIo = Box::new(TcpStream::connect(addr).await?);
            let mut ws_probe = ws_client_handshake(
                tcp,
                "127.0.0.1",
                "/v1/control",
                &[("Authorization", "Bearer tok")],
            )
            .await?;
            let WsMessage::Text(challenge_raw) = ws_probe.recv_message().await? else {
                bail!("expected challenge");
            };
            let challenge: Value = serde_json::from_str(&challenge_raw)?;
            let nonce = challenge["nonce"].as_str().unwrap();
            let ts = challenge["ts"].as_u64().unwrap();
            let msg = format!("mink-relay-auth-v1\n{nonce}\n{ts}\n{}", a.id);
            let sig = hex::encode(a.sign(msg.as_bytes()));
            ws_probe
                .send_text(
                    &json!({
                        "type": "auth",
                        "peer_id": a.id,
                        "signature": sig,
                        "accept_api": false,
                        "probe": true,
                    })
                    .to_string(),
                )
                .await?;
            let WsMessage::Text(reply) = ws_probe.recv_message().await? else {
                bail!("expected probe auth reply");
            };
            let v: Value = serde_json::from_str(&reply)?;
            assert_eq!(v["type"], "authenticated");
            assert_eq!(v["probe"], true);
            ws_probe.send_close().await?;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;

        ws_b.send_text(
            &json!({"type":"dial","req_id":"r-probe","target_id":a.id,"purpose":"api"}).to_string(),
        )
        .await?;
        let WsMessage::Text(dial_res) = ws_b.recv_message().await? else {
            bail!("expected dial_ok");
        };
        let WsMessage::Text(inc_a) = ws_a.recv_message().await? else {
            bail!("expected incoming on live peer A");
        };
        let dv: Value = serde_json::from_str(&dial_res)?;
        let iv: Value = serde_json::from_str(&inc_a)?;
        assert_eq!(dv["type"], "dial_ok", "{dv}");
        assert_eq!(iv["type"], "incoming", "{iv}");

        server.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn bridge_drains_final_binary_frame_when_sender_immediately_closes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a = PeerIdentity::load(&tmp.path().join("a"))?;
        let b = PeerIdentity::load(&tmp.path().join("b"))?;
        let server = RelayServer::bind(RelayServerConfig {
            bind: "127.0.0.1:0".parse().unwrap(),
            allow_peers: vec![a.id.clone(), b.id.clone()],
            tokens: vec!["tok".into()],
            ..Default::default()
        })
        .await?;
        let addr = server.local_addr();

        let mut ws_a = auth_peer(addr, &a, Some("Bearer tok"), false).await?;
        let mut ws_b = auth_peer(addr, &b, Some("Bearer tok"), true).await?;

        ws_a.send_text(
            &json!({"type":"dial","req_id":"r-drain","target_id":b.id,"purpose":"api"}).to_string(),
        )
        .await?;
        let WsMessage::Text(ok_a) = ws_a.recv_message().await? else {
            bail!("expected dial_ok");
        };
        let WsMessage::Text(inc_b) = ws_b.recv_message().await? else {
            bail!("expected incoming");
        };
        let ok_v: Value = serde_json::from_str(&ok_a)?;
        let inc_v: Value = serde_json::from_str(&inc_b)?;
        let call_id = ok_v["call_id"].as_str().unwrap();
        let bridge_path = format!("/v1/bridge/{call_id}");
        let tok_a = [
            ("Authorization", "Bearer tok"),
            (
                "X-Mink-Bridge-Token",
                ok_v["bridge_token"].as_str().unwrap(),
            ),
        ];
        let tok_b = [
            ("Authorization", "Bearer tok"),
            (
                "X-Mink-Bridge-Token",
                inc_v["bridge_token"].as_str().unwrap(),
            ),
        ];

        let (mut bridge_a, mut bridge_b) = tokio::try_join!(
            ws_client_handshake(
                Box::new(TcpStream::connect(addr).await?) as BoxedIo,
                "127.0.0.1",
                &bridge_path,
                &tok_a,
            ),
            ws_client_handshake(
                Box::new(TcpStream::connect(addr).await?) as BoxedIo,
                "127.0.0.1",
                &bridge_path,
                &tok_b,
            ),
        )?;

        // Sender bursts final payload + close and drops socket before slow receiver reads.
        bridge_a.send_binary(b"final-pair-accept-payload").await?;
        bridge_a.send_close().await?;
        drop(bridge_a);

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            bridge_b.recv_message().await?,
            WsMessage::Binary(b"final-pair-accept-payload".to_vec())
        );
        assert_eq!(bridge_b.recv_message().await?, WsMessage::Close);

        server.shutdown().await;
        Ok(())
    }
}
