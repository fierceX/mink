use crate::identity::{API_MUX, PAIR, PeerId, PeerIdentity, random};
use crate::mux::{MuxHandle, MuxSession};
use crate::store::{RelaySettings, validate_relay_url};
use crate::transport::{
    BackendStatus, BoxedIo, ChannelPurpose, DialError, DialRequest, DisconnectScope, DynPolicy,
    InboundChannel, InboundPacket, RouteKind, TransportBackend, VerifiedStream,
};
use crate::ws::{WsMessage, WsStream, ws_client_handshake};
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
use aws_lc_rs::constant_time::verify_slices_are_equal;
use rustls_platform_verifier::BuilderVerifierExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, Notify, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{self, ClientConfig, DigitallySignedStruct, SignatureScheme};
use url::Url;

const PAIRING_EKM_LABEL: &[u8] = b"EXPORTER-mink-pair-v1";

#[derive(Clone, Debug)]
struct ParsedEndpoint {
    canonical: String,
    host: String,
    port: u16,
    host_header: String,
    base_path: String,
    is_tls: bool,
}

impl ParsedEndpoint {
    fn parse(raw: &str) -> Result<Self> {
        let canonical = validate_relay_url(raw)?;
        let u = Url::parse(&canonical)?;
        let is_tls = u.scheme() == "wss";
        let host = u
            .host_str()
            .context("relay url missing host")?
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned();
        let port = u.port_or_known_default().context("missing port")?;
        let host_header = match u.port() {
            Some(p) => {
                if host.contains(':') {
                    format!("[{host}]:{p}")
                } else {
                    format!("{host}:{p}")
                }
            }
            None => {
                if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.clone()
                }
            }
        };
        let base_path = u.path().trim_end_matches('/').to_owned();
        Ok(Self {
            canonical,
            host,
            port,
            host_header,
            base_path,
            is_tls,
        })
    }

    fn path(&self, suffix: &str) -> String {
        if self.base_path.is_empty() || self.base_path == "/" {
            suffix.to_owned()
        } else {
            format!("{}{suffix}", self.base_path)
        }
    }
}

fn extract_spki_from_cert_der(cert: &[u8]) -> Result<&[u8]> {
    fn read_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8])> {
        ensure!(!input.is_empty(), "truncated DER");
        let tag = input[0];
        ensure!(tag & 0x1F != 0x1F, "unsupported high-tag DER");
        ensure!(input.len() >= 2, "truncated DER length");
        let (len, hdr) = if input[1] & 0x80 == 0 {
            (input[1] as usize, 2)
        } else {
            let count = (input[1] & 0x7F) as usize;
            ensure!(
                count > 0 && count <= 4 && input.len() >= 2 + count,
                "invalid DER length"
            );
            let mut len = 0usize;
            for &b in &input[2..2 + count] {
                len = (len << 8) | (b as usize);
            }
            (len, 2 + count)
        };
        let end = hdr.checked_add(len).context("DER length overflow")?;
        ensure!(input.len() >= end, "truncated DER body");
        Ok((tag, &input[..end], &input[end..]))
    }

    fn read_inner(input: &[u8]) -> Result<(u8, &[u8], &[u8])> {
        ensure!(!input.is_empty(), "truncated DER");
        let tag = input[0];
        ensure!(input.len() >= 2, "truncated DER length");
        let (len, hdr) = if input[1] & 0x80 == 0 {
            (input[1] as usize, 2)
        } else {
            let count = (input[1] & 0x7F) as usize;
            ensure!(
                count > 0 && count <= 4 && input.len() >= 2 + count,
                "invalid DER length"
            );
            let mut len = 0usize;
            for &b in &input[2..2 + count] {
                len = (len << 8) | (b as usize);
            }
            (len, 2 + count)
        };
        let end = hdr.checked_add(len).context("DER length overflow")?;
        ensure!(input.len() >= end, "truncated DER body");
        Ok((tag, &input[hdr..end], &input[end..]))
    }

    let (tag, cert_inner, _) = read_inner(cert)?;
    ensure!(tag == 0x30, "expected Certificate SEQUENCE");
    let (tbs_tag, mut tbs, _) = read_inner(cert_inner)?;
    ensure!(tbs_tag == 0x30, "expected TBSCertificate SEQUENCE");

    // Optional [0] EXPLICIT version
    if tbs.first().copied() == Some(0xA0) {
        let (_, _, rest) = read_tlv(tbs)?;
        tbs = rest;
    }
    // serialNumber, signature, issuer, validity, subject -> 5 elements before SPKI
    for _ in 0..5 {
        let (_, _, rest) = read_tlv(tbs)?;
        tbs = rest;
    }
    let (spki_tag, spki_full, _) = read_tlv(tbs)?;
    ensure!(spki_tag == 0x30, "expected SubjectPublicKeyInfo SEQUENCE");
    Ok(spki_full)
}

#[derive(Debug)]
struct SpkiPinVerifier {
    expected_sha256: [u8; 32],
}

impl ServerCertVerifier for SpkiPinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let spki = extract_spki_from_cert_der(end_entity.as_ref()).map_err(|_| {
            rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding)
        })?;
        let digest = Sha256::digest(spki);
        if verify_slices_are_equal(digest.as_ref(), &self.expected_sha256).is_ok() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &rustls::crypto::aws_lc_rs::default_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn build_wss_client_config(spki_pin_hex: Option<&str>) -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    if let Some(pin) = spki_pin_hex.map(str::trim).filter(|s| !s.is_empty()) {
        let bytes = hex::decode(pin).context("invalid spki_pin_sha256 hex")?;
        ensure!(bytes.len() == 32, "spki_pin_sha256 must be 64 hex chars");
        let mut expected = [0u8; 32];
        expected.copy_from_slice(&bytes);
        let mut cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(SpkiPinVerifier {
                expected_sha256: expected,
            }))
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        return Ok(Arc::new(cfg));
    }

    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_platform_verifier()?
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

async fn connect_ws(
    ep: &ParsedEndpoint,
    suffix: &str,
    extra_headers: &[(&str, &str)],
    spki_pin: Option<&str>,
) -> Result<WsStream<BoxedIo>> {
    let tcp = tokio::time::timeout(
        Duration::from_secs(5),
        TcpStream::connect((ep.host.as_str(), ep.port)),
    )
    .await
    .context("relay TCP timeout")??;
    let _ = tcp.set_nodelay(true);
    let io: BoxedIo = if ep.is_tls {
        let tls_cfg = build_wss_client_config(spki_pin)?;
        let server_name = ServerName::try_from(ep.host.clone())
            .map_err(|_| anyhow::anyhow!("invalid relay TLS host"))?;
        let tls = tokio::time::timeout(
            Duration::from_secs(5),
            TlsConnector::from(tls_cfg).connect(server_name, tcp),
        )
        .await
        .context("relay TLS timeout")??;
        Box::new(tls)
    } else {
        Box::new(tcp)
    };
    ws_client_handshake(io, &ep.host_header, &ep.path(suffix), extra_headers).await
}

async fn connect_and_auth_control(
    ep: &ParsedEndpoint,
    identity: &PeerIdentity,
    token: &str,
    spki_pin: Option<&str>,
    accept_api: bool,
    probe: bool,
) -> Result<WsStream<BoxedIo>> {
    let auth_header = if token.is_empty() {
        None
    } else {
        Some(format!("Bearer {token}"))
    };
    let headers: Vec<(&str, &str)> = auth_header
        .as_deref()
        .map(|v| vec![("Authorization", v)])
        .unwrap_or_default();
    let mut ws = connect_ws(ep, "/v1/control", &headers, spki_pin).await?;
    let challenge_raw =
        match tokio::time::timeout(Duration::from_secs(5), ws.recv_message()).await? {
            Ok(WsMessage::Text(t)) => t,
            _ => bail!("missing relay challenge"),
        };
    let challenge: Value = serde_json::from_str(&challenge_raw)?;
    ensure!(
        challenge["type"].as_str() == Some("challenge"),
        "unexpected relay greeting"
    );
    let nonce = challenge["nonce"].as_str().context("missing nonce")?;
    let ts = challenge["ts"].as_u64().context("missing ts")?;
    let payload = format!("mink-relay-auth-v1\n{nonce}\n{ts}\n{}", identity.id);
    let sig = hex::encode(identity.sign(payload.as_bytes()));
    ws.send_text(
        &json!({
            "type": "auth",
            "peer_id": identity.id,
            "signature": sig,
            "accept_api": accept_api,
            "probe": probe,
        })
        .to_string(),
    )
    .await?;
    let reply_raw = match tokio::time::timeout(Duration::from_secs(5), ws.recv_message()).await? {
        Ok(WsMessage::Text(t)) => t,
        _ => bail!("missing relay auth response"),
    };
    let reply: Value = serde_json::from_str(&reply_raw)?;
    if reply["type"].as_str() == Some("authenticated") {
        Ok(ws)
    } else {
        bail!(
            "{}",
            reply["message"]
                .as_str()
                .unwrap_or("relay authentication failed")
        )
    }
}

#[derive(Default)]
struct StatusCache {
    enabled: bool,
    connected: bool,
    detail: Option<String>,
}

type PendingDialTx = oneshot::Sender<std::result::Result<(String, String), DialError>>;

struct RelayState {
    identity: Option<PeerIdentity>,
    policy: Option<DynPolicy>,
    inbound_tx: Option<mpsc::Sender<InboundPacket>>,
    settings: RelaySettings,
    endpoint: Option<ParsedEndpoint>,
    global_enabled: bool,
    global_allow_incoming: bool,
    control_tx: Option<mpsc::Sender<String>>,
    pending_dials: HashMap<String, PendingDialTx>,
    outbound_mux: HashMap<PeerId, MuxHandle>,
    inbound_mux: HashMap<PeerId, Vec<MuxHandle>>,
    pair_window: Option<(String, Instant)>,
    stop_tx: watch::Sender<()>,
    loop_handle: Option<JoinHandle<()>>,
}

impl Default for RelayState {
    fn default() -> Self {
        Self {
            identity: None,
            policy: None,
            inbound_tx: None,
            settings: RelaySettings::default(),
            endpoint: None,
            global_enabled: false,
            global_allow_incoming: false,
            control_tx: None,
            pending_dials: HashMap::new(),
            outbound_mux: HashMap::new(),
            inbound_mux: HashMap::new(),
            pair_window: None,
            stop_tx: watch::channel(()).0,
            loop_handle: None,
        }
    }
}

pub struct MinkRelayBackend {
    status_cache: StdMutex<StatusCache>,
    state: Mutex<RelayState>,
    dial_locks: Mutex<HashMap<PeerId, Arc<Mutex<()>>>>,
    reconnect_notify: Arc<Notify>,
}

impl MinkRelayBackend {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            status_cache: StdMutex::new(StatusCache::default()),
            state: Mutex::new(RelayState::default()),
            dial_locks: Mutex::new(HashMap::new()),
            reconnect_notify: Arc::new(Notify::new()),
        })
    }

    pub async fn test_connection(
        identity: &PeerIdentity,
        settings: &RelaySettings,
        accept_api: bool,
    ) -> Result<u64> {
        let ep = ParsedEndpoint::parse(&settings.url)?;
        let started = Instant::now();
        let mut ws = connect_and_auth_control(
            &ep,
            identity,
            &settings.token,
            settings.spki_pin_sha256.as_deref(),
            accept_api,
            true,
        )
        .await?;
        let elapsed = started.elapsed().as_millis() as u64;
        let _ = ws.send_close().await;
        Ok(elapsed)
    }

    pub async fn sync_state(
        self: &Arc<Self>,
        identity: Option<PeerIdentity>,
        policy: DynPolicy,
        inbound_tx: mpsc::Sender<InboundPacket>,
        relay_settings: RelaySettings,
        global_enabled: bool,
        global_allow_incoming: bool,
    ) -> Result<()> {
        let active = global_enabled && relay_settings.enabled && identity.is_some();
        let parsed = if active {
            Some(ParsedEndpoint::parse(&relay_settings.url)?)
        } else {
            None
        };
        let accept_api = active && global_allow_incoming && relay_settings.allow_incoming;

        let mut old_handle = None;
        let mut send_state_update = None;
        {
            let mut st = self.state.lock().await;
            let same_conn_cfg = st.endpoint.as_ref().map(|e| &e.canonical)
                == parsed.as_ref().map(|e| &e.canonical)
                && st.settings.token == relay_settings.token
                && st.settings.spki_pin_sha256 == relay_settings.spki_pin_sha256
                && st.identity.as_ref().map(|i| &i.id) == identity.as_ref().map(|i| &i.id);

            st.identity = identity;
            st.policy = Some(policy);
            st.inbound_tx = Some(inbound_tx);
            st.settings = relay_settings;
            st.endpoint = parsed;
            st.global_enabled = global_enabled;
            st.global_allow_incoming = global_allow_incoming;

            if !active {
                st.stop_tx.send_replace(());
                st.stop_tx = watch::channel(()).0;
                old_handle = st.loop_handle.take();
                st.control_tx = None;
                Self::close_all_mux_locked(&mut st);
                let mut sc = self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
                sc.enabled = false;
                sc.connected = false;
                sc.detail = None;
            } else if same_conn_cfg && st.loop_handle.is_some() {
                if let Some(tx) = &st.control_tx {
                    send_state_update = Some((
                        tx.clone(),
                        json!({"type":"update_state","accept_api":accept_api}).to_string(),
                    ));
                }
                if !accept_api {
                    for handles in st.inbound_mux.drain().map(|(_, v)| v) {
                        for h in handles {
                            h.close();
                        }
                    }
                }
                let mut sc = self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
                sc.enabled = true;
            } else {
                st.stop_tx.send_replace(());
                st.stop_tx = watch::channel(()).0;
                old_handle = st.loop_handle.take();
                st.control_tx = None;
                Self::close_all_mux_locked(&mut st);
                let stop_rx = st.stop_tx.subscribe();
                {
                    let mut sc = self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
                    sc.enabled = true;
                    sc.connected = false;
                    sc.detail = Some("正在连接中继…".into());
                }
                st.loop_handle = Some(self.clone().spawn_control_loop(stop_rx));
            }
        }

        if let Some(h) = old_handle {
            let _ = h.await;
        }
        if let Some((tx, msg)) = send_state_update {
            let _ = tx.try_send(msg);
        }
        Ok(())
    }

    pub async fn set_pair_window(&self, open: bool, gate_token: Option<String>, ttl_secs: u64) {
        let msg = {
            let mut st = self.state.lock().await;
            if open {
                if let Some(tok) = &gate_token {
                    st.pair_window =
                        Some((tok.clone(), Instant::now() + Duration::from_secs(ttl_secs)));
                }
            } else {
                st.pair_window = None;
            }
            st.control_tx.as_ref().map(|tx| {
                (
                    tx.clone(),
                    json!({
                        "type": "pair_window",
                        "open": open,
                        "gate_token": gate_token,
                        "ttl_secs": ttl_secs,
                    })
                    .to_string(),
                )
            })
        };
        if let Some((tx, payload)) = msg {
            let _ = tx.try_send(payload);
        }
    }

    fn close_all_mux_locked(st: &mut RelayState) {
        for (_, h) in st.outbound_mux.drain() {
            h.close();
        }
        for (_, list) in st.inbound_mux.drain() {
            for h in list {
                h.close();
            }
        }
        for (_, tx) in st.pending_dials.drain() {
            let _ = tx.send(Err(DialError::Unreachable("relay stopped".into())));
        }
    }

    fn spawn_control_loop(self: Arc<Self>, mut stop: watch::Receiver<()>) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut backoff_secs = 1u64;
            loop {
                if stop.has_changed().unwrap_or(true) {
                    break;
                }
                let (identity, ep, token, spki, accept_api, pair_win) = {
                    let st = self.state.lock().await;
                    let (Some(id), Some(ep)) = (st.identity.clone(), st.endpoint.clone()) else {
                        break;
                    };
                    let accept_api = st.global_enabled
                        && st.settings.enabled
                        && st.global_allow_incoming
                        && st.settings.allow_incoming;
                    let pair_win = st
                        .pair_window
                        .as_ref()
                        .filter(|(_, until)| *until > Instant::now())
                        .map(|(tok, until)| {
                            (
                                tok.clone(),
                                until
                                    .saturating_duration_since(Instant::now())
                                    .as_secs()
                                    .max(1),
                            )
                        });
                    (
                        id,
                        ep,
                        st.settings.token.clone(),
                        st.settings.spki_pin_sha256.clone(),
                        accept_api,
                        pair_win,
                    )
                };

                match connect_and_auth_control(
                    &ep,
                    &identity,
                    &token,
                    spki.as_deref(),
                    accept_api,
                    false,
                )
                .await
                {
                    Ok(ws) => {
                        backoff_secs = 1;
                        {
                            let mut sc =
                                self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
                            sc.connected = true;
                            sc.detail = Some(ep.canonical.clone());
                        }
                        self.run_control_session(ws, pair_win, &mut stop).await;
                        let mut st = self.state.lock().await;
                        st.control_tx = None;
                        for (_, tx) in st.pending_dials.drain() {
                            let _ = tx.send(Err(DialError::Unreachable("中继连接已断开".into())));
                        }
                    }
                    Err(e) => {
                        let mut sc = self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
                        sc.connected = false;
                        sc.detail = Some(format!("中继未连接：{e}"));
                    }
                }

                if stop.has_changed().unwrap_or(true) {
                    break;
                }
                {
                    let mut sc = self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
                    sc.connected = false;
                }
                let sleep_dur = Duration::from_secs(backoff_secs);
                backoff_secs = (backoff_secs * 2).min(30);
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = self.reconnect_notify.notified() => { backoff_secs = 1; }
                    _ = tokio::time::sleep(sleep_dur) => {}
                }
            }
        })
    }

    async fn run_control_session(
        self: &Arc<Self>,
        ws: WsStream<BoxedIo>,
        pair_win: Option<(String, u64)>,
        stop: &mut watch::Receiver<()>,
    ) {
        let (mut reader, mut writer) = ws.split_control();
        let (out_tx, mut out_rx) = mpsc::channel::<String>(64);
        let (pong_tx, mut pong_rx) = mpsc::channel::<Vec<u8>>(8);
        let (in_tx, mut in_rx) = mpsc::channel::<String>(64);

        {
            let mut st = self.state.lock().await;
            st.control_tx = Some(out_tx.clone());
        }
        if let Some((tok, ttl)) = pair_win {
            let _ = out_tx.try_send(
                json!({"type":"pair_window","open":true,"gate_token":tok,"ttl_secs":ttl})
                    .to_string(),
            );
        }

        let r_task = tokio::spawn(async move {
            while let Ok(Some(msg)) = reader
                .recv_text_with_timeout(&pong_tx, Duration::from_secs(65))
                .await
            {
                if in_tx.send(msg).await.is_err() {
                    break;
                }
            }
        });

        let mut ping = tokio::time::interval(Duration::from_secs(30));
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping.tick().await;

        loop {
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                _ = self.reconnect_notify.notified() => break,
                pong = pong_rx.recv() => {
                    let Some(p) = pong else { break };
                    if writer.send_pong(&p).await.is_err() { break; }
                }
                msg = out_rx.recv() => {
                    let Some(txt) = msg else { break };
                    if writer.send_text(&txt).await.is_err() { break; }
                }
                incoming = in_rx.recv() => {
                    let Some(raw) = incoming else { break };
                    self.handle_control_event(&out_tx, &raw).await;
                }
                _ = ping.tick() => {
                    if writer.send_ping(b"r").await.is_err() { break; }
                }
            }
        }
        r_task.abort();
        let _ = writer.send_close().await;
    }

    async fn handle_control_event(self: &Arc<Self>, out_tx: &mpsc::Sender<String>, raw: &str) {
        let Ok(v) = serde_json::from_str::<Value>(raw) else {
            return;
        };
        match v["type"].as_str() {
            Some("dial_ok") => {
                let (Some(req_id), Some(call_id), Some(tok)) = (
                    v["req_id"].as_str(),
                    v["call_id"].as_str(),
                    v["bridge_token"].as_str(),
                ) else {
                    return;
                };
                if let Some(tx) = self.state.lock().await.pending_dials.remove(req_id) {
                    let _ = tx.send(Ok((call_id.to_owned(), tok.to_owned())));
                }
            }
            Some("dial_err") => {
                let Some(req_id) = v["req_id"].as_str() else {
                    return;
                };
                let code = v["code"].as_str().unwrap_or("unreachable");
                let msg = v["message"]
                    .as_str()
                    .unwrap_or("relay dial failed")
                    .to_owned();
                let err = match code {
                    "unauthorized" | "rejected" => DialError::Unauthorized(msg),
                    _ => DialError::Unreachable(msg),
                };
                if let Some(tx) = self.state.lock().await.pending_dials.remove(req_id) {
                    let _ = tx.send(Err(err));
                }
            }
            Some("incoming") => {
                let (Some(call_id), Some(from_id), Some(purpose), Some(bridge_token)) = (
                    v["call_id"].as_str().map(str::to_owned),
                    v["from_id"].as_str().map(str::to_owned),
                    v["purpose"].as_str().map(str::to_owned),
                    v["bridge_token"].as_str().map(str::to_owned),
                ) else {
                    return;
                };
                let backend = self.clone();
                let out_tx = out_tx.clone();
                tokio::spawn(async move {
                    backend
                        .handle_incoming_bridge(out_tx, call_id, from_id, purpose, bridge_token)
                        .await;
                });
            }
            _ => {}
        }
    }

    async fn handle_incoming_bridge(
        self: &Arc<Self>,
        out_tx: mpsc::Sender<String>,
        call_id: String,
        from_id: String,
        purpose: String,
        bridge_token: String,
    ) {
        let (identity, policy, inbound_tx, ep, token, spki, accept_relay_incoming) = {
            let st = self.state.lock().await;
            let (Some(id), Some(pol), Some(tx), Some(ep)) = (
                st.identity.clone(),
                st.policy.clone(),
                st.inbound_tx.clone(),
                st.endpoint.clone(),
            ) else {
                return;
            };
            (
                id,
                pol,
                tx,
                ep,
                st.settings.token.clone(),
                st.settings.spki_pin_sha256.clone(),
                st.global_enabled
                    && st.settings.enabled
                    && st.global_allow_incoming
                    && st.settings.allow_incoming,
            )
        };

        if purpose == "api" {
            if !accept_relay_incoming
                || !policy.is_paired(&from_id)
                || !policy.allows_relay(&from_id)
            {
                let _ = out_tx.try_send(
                    json!({"type":"reject","call_id":call_id,"reason":"unauthorized"}).to_string(),
                );
                return;
            }
        } else if purpose == "pair" {
            if !policy.has_active_pair_window() {
                let _ = out_tx.try_send(
                    json!({"type":"reject","call_id":call_id,"reason":"closed"}).to_string(),
                );
                return;
            }
        } else {
            return;
        }

        let mut headers = Vec::with_capacity(2);
        let auth_hdr = if token.is_empty() {
            None
        } else {
            Some(format!("Bearer {token}"))
        };
        if let Some(a) = &auth_hdr {
            headers.push(("Authorization", a.as_str()));
        }
        headers.push(("X-Mink-Bridge-Token", bridge_token.as_str()));
        let Ok(ws) = connect_ws(
            &ep,
            &format!("/v1/bridge/{call_id}"),
            &headers,
            spki.as_deref(),
        )
        .await
        else {
            return;
        };
        let bridge_io = ws.into_byte_stream();

        if purpose == "pair" {
            let Ok((remote_id, tls)) = identity
                .server_handshake(bridge_io, None, PAIR, Duration::from_secs(5))
                .await
            else {
                return;
            };
            let Ok(ekm) = PeerIdentity::export_keying_material(&tls, PAIRING_EKM_LABEL, None)
            else {
                return;
            };
            let _ = inbound_tx.try_send(InboundPacket {
                channel: InboundChannel::Invite,
                stream: VerifiedStream {
                    remote_id,
                    purpose: ChannelPurpose::Pair,
                    route: RouteKind::Relay {
                        provider: "mink-relay".into(),
                        endpoint: ep.canonical,
                    },
                    pairing_ekm: Some(ekm),
                    io: Box::new(tls),
                },
            });
            return;
        }

        let Ok((remote_id, tls)) = identity
            .server_handshake(
                bridge_io,
                Some(policy.paired_ids()),
                API_MUX,
                Duration::from_secs(5),
            )
            .await
        else {
            return;
        };
        if remote_id != from_id || !policy.is_paired(&remote_id) || !policy.allows_relay(&remote_id)
        {
            return;
        }
        let (mux_handle, mut accept_rx) = MuxSession::new(Box::new(tls), false);
        {
            let mut st = self.state.lock().await;
            let list = st.inbound_mux.entry(remote_id.clone()).or_default();
            list.retain(|h| !h.is_closed());
            list.push(mux_handle.clone());
        }
        let endpoint = ep.canonical;
        while let Some(mux_stream) = accept_rx.recv().await {
            let pkt = InboundPacket {
                channel: InboundChannel::Api,
                stream: VerifiedStream {
                    remote_id: remote_id.clone(),
                    purpose: ChannelPurpose::Api,
                    route: RouteKind::Relay {
                        provider: "mink-relay".into(),
                        endpoint: endpoint.clone(),
                    },
                    pairing_ekm: None,
                    io: Box::new(mux_stream),
                },
            };
            if inbound_tx.send(pkt).await.is_err() {
                break;
            }
        }
        mux_handle.close();
    }

    async fn peer_dial_lock(&self, peer_id: &str) -> Arc<Mutex<()>> {
        let mut g = self.dial_locks.lock().await;
        if g.len() > 256 {
            g.retain(|_, l| Arc::strong_count(l) > 1);
        }
        g.entry(peer_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn relay_dial(
        &self,
        target_id: &str,
        purpose: &str,
        gate_token: Option<&str>,
        timeout: Duration,
    ) -> std::result::Result<(ParsedEndpoint, String, String, BoxedIo), DialError> {
        let (ep, identity, token, spki, control_tx) = {
            let st = self.state.lock().await;
            if !st.global_enabled || !st.settings.enabled {
                return Err(DialError::Unreachable("跨网中继未启用".into()));
            }
            let Some(ep) = st.endpoint.clone() else {
                return Err(DialError::Unreachable("中继地址未配置".into()));
            };
            let Some(id) = st.identity.clone() else {
                return Err(DialError::Unreachable("设备身份未初始化".into()));
            };
            let Some(tx) = st.control_tx.clone() else {
                return Err(DialError::Unreachable("尚未连接到中继服务器".into()));
            };
            (
                ep,
                id,
                st.settings.token.clone(),
                st.settings.spki_pin_sha256.clone(),
                tx,
            )
        };

        let req_id = random();
        let (rx_tx, rx) = oneshot::channel();
        {
            self.state
                .lock()
                .await
                .pending_dials
                .insert(req_id.clone(), rx_tx);
        }
        let msg = json!({
            "type": "dial",
            "req_id": req_id,
            "target_id": target_id,
            "purpose": purpose,
            "gate_token": gate_token,
        })
        .to_string();
        if control_tx.send(msg).await.is_err() {
            self.state.lock().await.pending_dials.remove(&req_id);
            return Err(DialError::Unreachable("中继控制通道已关闭".into()));
        }
        let (call_id, bridge_token) = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(pair))) => pair,
            Ok(Ok(Err(e))) => return Err(e),
            Ok(Err(_)) => return Err(DialError::Unreachable("中继拨号已取消".into())),
            Err(_) => {
                self.state.lock().await.pending_dials.remove(&req_id);
                return Err(DialError::Unreachable("中继响应超时".into()));
            }
        };

        let mut headers = Vec::with_capacity(2);
        let auth_hdr = if token.is_empty() {
            None
        } else {
            Some(format!("Bearer {token}"))
        };
        if let Some(a) = &auth_hdr {
            headers.push(("Authorization", a.as_str()));
        }
        headers.push(("X-Mink-Bridge-Token", bridge_token.as_str()));
        let ws = connect_ws(
            &ep,
            &format!("/v1/bridge/{call_id}"),
            &headers,
            spki.as_deref(),
        )
        .await
        .map_err(|e| DialError::Unreachable(e.to_string()))?;
        let endpoint_str = ep.canonical.clone();
        Ok((ep, endpoint_str, identity.id, ws.into_byte_stream()))
    }
}

#[async_trait]
impl TransportBackend for MinkRelayBackend {
    fn kind(&self) -> &'static str {
        "mink-relay"
    }

    fn status(&self) -> BackendStatus {
        let sc = self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
        BackendStatus {
            kind: "mink-relay".into(),
            enabled: sc.enabled,
            connected: sc.connected,
            detail: sc.detail.clone(),
        }
    }

    async fn open_stream(&self, req: &DialRequest) -> Result<VerifiedStream, DialError> {
        if req.purpose == ChannelPurpose::Pair {
            let identity = {
                let st = self.state.lock().await;
                st.identity
                    .clone()
                    .ok_or_else(|| DialError::Unreachable("身份未初始化".into()))?
            };
            let (_, endpoint, _, bridge_io) = self
                .relay_dial(
                    &req.peer_id,
                    "pair",
                    req.pair_gate_token.as_deref(),
                    req.timeout.max(Duration::from_secs(5)),
                )
                .await?;
            let (remote_id, tls) = identity
                .client_handshake(bridge_io, &req.peer_id, PAIR, Duration::from_secs(5))
                .await?;
            let ekm = PeerIdentity::export_keying_material(&tls, PAIRING_EKM_LABEL, None)
                .map_err(|e| DialError::Protocol(e.to_string()))?;
            return Ok(VerifiedStream {
                remote_id,
                purpose: ChannelPurpose::Pair,
                route: RouteKind::Relay {
                    provider: "mink-relay".into(),
                    endpoint,
                },
                pairing_ekm: Some(ekm),
                io: Box::new(tls),
            });
        }

        // Fast path: reuse live multiplexed tunnel to this peer (0 handshakes!).
        let endpoint = {
            let mut st = self.state.lock().await;
            let endpoint = st
                .endpoint
                .as_ref()
                .map(|e| e.canonical.clone())
                .unwrap_or_default();
            if let Some(mux) = st.outbound_mux.get(&req.peer_id) {
                if !mux.is_closed()
                    && let Ok(stream) = mux.open_stream()
                {
                    return Ok(VerifiedStream {
                        remote_id: req.peer_id.clone(),
                        purpose: ChannelPurpose::Api,
                        route: RouteKind::Relay {
                            provider: "mink-relay".into(),
                            endpoint,
                        },
                        pairing_ekm: None,
                        io: Box::new(stream),
                    });
                }
                st.outbound_mux.remove(&req.peer_id);
            }
            endpoint
        };

        let dial_lock = self.peer_dial_lock(&req.peer_id).await;
        let _guard = dial_lock.lock().await;

        // Re-check cache after acquiring per-peer dial lock.
        {
            let mut st = self.state.lock().await;
            if let Some(mux) = st.outbound_mux.get(&req.peer_id) {
                if !mux.is_closed()
                    && let Ok(stream) = mux.open_stream()
                {
                    return Ok(VerifiedStream {
                        remote_id: req.peer_id.clone(),
                        purpose: ChannelPurpose::Api,
                        route: RouteKind::Relay {
                            provider: "mink-relay".into(),
                            endpoint,
                        },
                        pairing_ekm: None,
                        io: Box::new(stream),
                    });
                }
                st.outbound_mux.remove(&req.peer_id);
            }
        }

        let identity = {
            let st = self.state.lock().await;
            st.identity
                .clone()
                .ok_or_else(|| DialError::Unreachable("身份未初始化".into()))?
        };
        let (_, endpoint, _, bridge_io) = self
            .relay_dial(
                &req.peer_id,
                "api",
                None,
                req.timeout.max(Duration::from_secs(5)),
            )
            .await?;
        let (remote_id, tls) = identity
            .client_handshake(bridge_io, &req.peer_id, API_MUX, Duration::from_secs(5))
            .await?;
        let (mux_handle, mut accept_rx) = MuxSession::new(Box::new(tls), true);
        tokio::spawn(async move { while accept_rx.recv().await.is_some() {} });
        let stream = mux_handle
            .open_stream()
            .map_err(|e| DialError::Unreachable(e.to_string()))?;
        self.state
            .lock()
            .await
            .outbound_mux
            .insert(remote_id.clone(), mux_handle);
        Ok(VerifiedStream {
            remote_id,
            purpose: ChannelPurpose::Api,
            route: RouteKind::Relay {
                provider: "mink-relay".into(),
                endpoint,
            },
            pairing_ekm: None,
            io: Box::new(stream),
        })
    }

    async fn disconnect_peer(&self, peer_id: &str, scope: DisconnectScope) {
        let mut st = self.state.lock().await;
        if let Some(list) = st.inbound_mux.remove(peer_id) {
            for h in list {
                h.close();
            }
        }
        if matches!(scope, DisconnectScope::All)
            && let Some(h) = st.outbound_mux.remove(peer_id)
        {
            h.close();
        }
    }

    async fn release_idle_outbound(&self, peer_id: &str) {
        let mut st = self.state.lock().await;
        if let Some(h) = st.outbound_mux.get(peer_id)
            && (h.is_closed() || h.active_stream_count() == 0)
            && let Some(removed) = st.outbound_mux.remove(peer_id)
        {
            removed.close();
        }
    }

    async fn on_network_changed(&self) {
        {
            let mut st = self.state.lock().await;
            Self::close_all_mux_locked(&mut st);
        }
        self.reconnect_notify.notify_waiters();
    }

    async fn shutdown(&self) {
        let handle = {
            let mut st = self.state.lock().await;
            st.stop_tx.send_replace(());
            st.stop_tx = watch::channel(()).0;
            st.control_tx = None;
            Self::close_all_mux_locked(&mut st);
            st.identity = None;
            st.policy = None;
            st.inbound_tx = None;
            st.loop_handle.take()
        };
        {
            let mut sc = self.status_cache.lock().unwrap_or_else(|e| e.into_inner());
            sc.enabled = false;
            sc.connected = false;
            sc.detail = None;
        }
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wss_client_config_uses_platform_verifier_without_pin() -> Result<()> {
        let cfg = build_wss_client_config(None)?;
        assert_eq!(cfg.alpn_protocols, vec![b"http/1.1".to_vec()]);
        Ok(())
    }

    #[test]
    fn spki_pin_verifier_extracts_valid_ed25519_spki() -> Result<()> {
        // Construct a minimal DER Certificate containing a 44-byte Ed25519 SPKI as element #6.
        fn wrap(tag: u8, body: &[u8]) -> Vec<u8> {
            let mut out = vec![tag];
            if body.len() < 128 {
                out.push(body.len() as u8);
            } else {
                let len_bytes = (body.len() as u16).to_be_bytes();
                out.push(0x82);
                out.extend_from_slice(&len_bytes);
            }
            out.extend_from_slice(body);
            out
        }
        let dummy_spki = wrap(
            0x30,
            &[0x06, 0x03, 0x2B, 0x65, 0x70, 0x03, 0x05, 0x00, 1, 2, 3, 4],
        );
        let mut tbs_body = Vec::new();
        tbs_body.extend_from_slice(&wrap(0xA0, &[0x02, 0x01, 0x02])); // version v3
        tbs_body.extend_from_slice(&[0x02, 0x01, 0x01]); // serial
        tbs_body.extend_from_slice(&wrap(0x30, &[])); // sig alg
        tbs_body.extend_from_slice(&wrap(0x30, &[])); // issuer
        tbs_body.extend_from_slice(&wrap(0x30, &[])); // validity
        tbs_body.extend_from_slice(&wrap(0x30, &[])); // subject
        tbs_body.extend_from_slice(&dummy_spki);
        let tbs = wrap(0x30, &tbs_body);
        let cert = wrap(0x30, &tbs);
        assert_eq!(extract_spki_from_cert_der(&cert)?, dummy_spki.as_slice());
        Ok(())
    }
}
