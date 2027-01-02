use crate::identity::{
    PeerId, PeerIdentity, format_fingerprint, is_valid_peer_id, private, random, save,
};
use crate::router::CompositeRouter;
use crate::store::{
    PeerRecord, RelaySettings, Settings, SharedWorkspace, canonical_relay_fp, sanitize_alias,
};
#[cfg(feature = "relay")]
use crate::store::{validate_relay_url, validate_spki_pin_sha256};
use crate::transport::{
    ChannelPurpose, DialError, DialRequest, DisconnectScope, InboundChannel, InboundPacket,
    InboundPolicy, Incoming, PeerTransport, RelayNodeStatus, RouteKind, RoutePolicy,
    VerifiedStream,
};
use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc, oneshot, watch};

#[cfg(feature = "lan")]
use crate::lan::{LanBackend, interfaces};
#[cfg(feature = "relay")]
use crate::relay::MinkRelayBackend;
#[cfg(any(feature = "lan", feature = "relay"))]
use crate::transport::TransportBackend;

#[cfg(not(feature = "lan"))]
fn interfaces() -> Vec<(std::net::Ipv4Addr, std::net::Ipv4Addr)> {
    Vec::new()
}

const MP2_MAGIC: &[u8; 4] = b"MP2\n";

#[derive(Serialize, Deserialize)]
struct InvitationV1 {
    id: String,
    addr: SocketAddr,
    secret: String,
}

#[derive(Serialize, Deserialize)]
struct InvitationV2 {
    v: u8,
    id: PeerId,
    secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lan: Option<SocketAddr>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lan_addrs: Vec<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    relay_fp: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    relay_fps: Vec<String>,
    exp: u64,
}

enum ParsedInvitation {
    V1(InvitationV1),
    V2(InvitationV2),
}

#[derive(Serialize, Deserialize)]
struct PairReqV2 {
    v: u8,
    secret: String,
    #[serde(default)]
    lan_api_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lan_addrs: Vec<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
    #[serde(default)]
    transport_hints: BTreeMap<String, Value>,
}

#[derive(Serialize, Deserialize)]
struct PairAcceptV2 {
    #[serde(default)]
    lan_api_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lan_addrs: Vec<SocketAddr>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
    #[serde(default)]
    transport_hints: BTreeMap<String, Value>,
}

struct Window {
    secret: String,
    until: Instant,
    failures: u8,
    cancel: watch::Sender<()>,
}

#[derive(Clone, Copy, Debug)]
struct PairDecision {
    approve: bool,
    grant_control: bool,
}

struct Pending {
    digits: Option<String>,
    addr: Option<SocketAddr>,
    id: String,
    peer: String,
    peer_name: Option<String>,
    route: String,
    role: String,
    tx: Option<oneshot::Sender<PairDecision>>,
    // Invitations have one local decision. Nearby pairing must allow the
    // two users to confirm independently, without waiting on each other.
    saved: Option<oneshot::Receiver<()>>,
}

fn default_device_name() -> Option<String> {
    for key in ["MINK_DEVICE_NAME", "HOSTNAME", "COMPUTERNAME"] {
        if let Ok(raw) = std::env::var(key)
            && let Some(clean) = sanitize_alias(raw.strip_suffix(".local").unwrap_or(&raw))
        {
            return Some(clean);
        }
    }
    if let Ok(raw) = fs::read_to_string("/etc/hostname")
        && let Some(clean) = sanitize_alias(raw.trim().strip_suffix(".local").unwrap_or(raw.trim()))
    {
        return Some(clean);
    }
    if let Ok(out) = std::process::Command::new("hostname").output()
        && out.status.success()
    {
        let raw = String::from_utf8_lossy(&out.stdout);
        let trimmed = raw.trim();
        let host = trimmed.strip_suffix(".local").unwrap_or(trimmed);
        if let Some(clean) = sanitize_alias(host) {
            return Some(clean);
        }
    }
    None
}

#[derive(Default)]
struct PolicySnapshot {
    enabled: bool,
    allow_incoming: bool,
    paired: BTreeSet<PeerId>,
    control_allowed: BTreeSet<PeerId>,
    relay_allowed: BTreeSet<PeerId>,
    pair_window_active: bool,
}

#[derive(Clone, Default)]
struct HubPolicy(Arc<StdMutex<PolicySnapshot>>);

impl HubPolicy {
    fn sync_from(&self, settings: &Settings, pair_window_active: bool) {
        let mut g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.enabled = settings.enabled;
        g.allow_incoming = settings.allow_incoming;
        g.paired.clear();
        g.control_allowed.clear();
        g.relay_allowed.clear();
        for (id, rec) in &settings.peers {
            g.paired.insert(id.clone());
            if rec.allow_control {
                g.control_allowed.insert(id.clone());
            }
            if rec.allow_relay {
                g.relay_allowed.insert(id.clone());
            }
        }
        g.pair_window_active = pair_window_active;
    }

    fn set_pair_window(&self, active: bool) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pair_window_active = active;
    }
}

impl InboundPolicy for HubPolicy {
    fn is_paired(&self, peer_id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .paired
            .contains(peer_id)
    }

    fn allows_control(&self, peer_id: &str) -> bool {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.enabled && g.allow_incoming && g.control_allowed.contains(peer_id)
    }

    fn allows_relay(&self, peer_id: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .relay_allowed
            .contains(peer_id)
    }

    fn allows_incoming(&self) -> bool {
        let g = self.0.lock().unwrap_or_else(|e| e.into_inner());
        g.enabled && g.allow_incoming
    }

    fn paired_ids(&self) -> Vec<PeerId> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .paired
            .iter()
            .cloned()
            .collect()
    }

    fn has_active_pair_window(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pair_window_active
    }
}

pub fn pair_gate_token(secret: &str) -> String {
    let mut input = Vec::with_capacity(24 + secret.len());
    input.extend_from_slice(b"mink-relay-pair-gate-v1\n");
    input.extend_from_slice(secret.as_bytes());
    hex::encode(Sha256::digest(&input).as_slice())
}

fn derive_v2_digits(ekm: &[u8; 8], secret: &str) -> Result<String> {
    let mut input = Vec::with_capacity(32 + secret.len());
    input.extend_from_slice(b"mink-pair-v2-digits\n");
    input.extend_from_slice(ekm);
    input.extend_from_slice(secret.as_bytes());
    let digest = Sha256::digest(&input);
    let value = u64::from_be_bytes(digest.as_slice()[..8].try_into()?);
    Ok(format!("{:08}", value % 100_000_000))
}

async fn write_mp2_json<S: tokio::io::AsyncWrite + Unpin, T: Serialize>(
    io: &mut S,
    value: &T,
) -> Result<()> {
    let body = serde_json::to_vec(value)?;
    ensure!(body.len() <= 4096, "pairing payload too large");
    io.write_all(MP2_MAGIC).await?;
    io.write_u16(body.len() as u16).await?;
    io.write_all(&body).await?;
    io.flush().await?;
    Ok(())
}

async fn read_mp2_json<S: tokio::io::AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    io: &mut S,
) -> Result<T> {
    let mut magic = [0u8; 4];
    io.read_exact(&mut magic).await?;
    ensure!(&magic == MP2_MAGIC, "invalid v2 pairing framing");
    let len = io.read_u16().await? as usize;
    ensure!(len <= 4096, "pairing payload too large");
    let mut buf = vec![0u8; len];
    io.read_exact(&mut buf).await?;
    Ok(serde_json::from_slice(&buf)?)
}

fn parse_invitation(code: &str) -> Result<ParsedInvitation> {
    let trimmed = code.trim();
    ensure!(trimmed.len() < 2048, "too long");
    if let Some(rest) = trimmed.strip_prefix("mink-pair-v2.") {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(rest)
            .context("invalid base64 invitation")?;
        let inv: InvitationV2 = serde_json::from_slice(&bytes)?;
        ensure!(inv.v == 2, "unsupported invitation version");
        return Ok(ParsedInvitation::V2(inv));
    }
    if let Some(rest) = trimmed.strip_prefix("mink-pair-v1.") {
        let inv: InvitationV1 = serde_json::from_slice(&hex::decode(rest)?)?;
        return Ok(ParsedInvitation::V1(inv));
    }
    bail!("invalid invitation format")
}

struct Inner {
    dir: PathBuf,
    settings: Settings,
    local_device_name: Option<String>,
    identity: Option<PeerIdentity>,
    inbound_streams: BTreeMap<String, watch::Sender<()>>,
    outbound_streams: BTreeMap<String, watch::Sender<()>>,
    closed: bool,
    last_request: Option<Instant>,
    epoch: watch::Sender<()>,
    settings_revision: watch::Sender<u64>,
    invite: Option<Window>,
    pending: Option<Pending>,
    join_cancel: Option<(String, watch::Sender<()>)>,
    _lock: Option<fs::File>,
    policy: HubPolicy,
    router: CompositeRouter,
    #[cfg(feature = "lan")]
    lan: Arc<LanBackend>,
    #[cfg(feature = "relay")]
    relay: Arc<MinkRelayBackend>,
    inbound_pkt_tx: mpsc::Sender<InboundPacket>,
    inbound_pkt_rx: Option<mpsc::Receiver<InboundPacket>>,
    dispatcher: Option<tokio::task::JoinHandle<()>>,
}

// The HTTP request can disappear at any await. Only the owner of the
// registration may remove it, including when cleanup races a replacement.
struct JoinRegistration {
    inner: Arc<Mutex<Inner>>,
    id: Option<String>,
}

impl Drop for JoinRegistration {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else { return };
        if let Ok(mut g) = self.inner.try_lock() {
            g.finish_join(&id);
        } else if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let inner = self.inner.clone();
            runtime.spawn(async move {
                inner.lock().await.finish_join(&id);
            });
        }
    }
}

impl Inner {
    fn finish_join(&mut self, id: &str) -> bool {
        if self.pending.as_ref().is_some_and(|p| p.id == id) {
            self.pending = None;
        }
        if self
            .join_cancel
            .as_ref()
            .is_some_and(|(owner, _)| owner == id)
        {
            self.join_cancel = None;
            return true;
        }
        false
    }

    fn bump_settings_revision(&self) {
        self.settings_revision.send_modify(|v| {
            *v = v.wrapping_add(1);
        });
    }

    fn persist(&self) -> Result<()> {
        save(
            &self.dir.join("peers.json"),
            &serde_json::to_vec(&self.settings)?,
        )?;
        self.policy.sync_from(&self.settings, self.invite.is_some());
        self.bump_settings_revision();
        Ok(())
    }

    fn inbound_stream(&mut self, id: &str) -> watch::Receiver<()> {
        self.inbound_streams
            .entry(id.to_owned())
            .or_insert_with(|| watch::channel(()).0)
            .subscribe()
    }

    fn outbound_stream(&mut self, id: &str) -> watch::Receiver<()> {
        self.outbound_streams
            .entry(id.to_owned())
            .or_insert_with(|| watch::channel(()).0)
            .subscribe()
    }

    fn reset(&mut self) {
        self.inbound_streams.clear();
        self.outbound_streams.clear();
        self.epoch.send_replace(());
        if let Some(w) = self.invite.take() {
            w.cancel.send_replace(());
        }
        if let Some((_, tx)) = self.join_cancel.take() {
            tx.send_replace(());
        }
        self.pending = None;
        self.policy.sync_from(&self.settings, false);
        self.bump_settings_revision();
    }

    fn initialize(&mut self) -> Result<PeerIdentity> {
        if let Some(k) = &self.identity {
            return Ok(k.clone());
        }
        if !self.dir.try_exists()? {
            let mut b = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            b.recursive(true).create(&self.dir)?;
        }
        private(&self.dir)?;
        let lock = fs::File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.dir.join("lock"))?;
        lock.try_lock()?;
        let k = PeerIdentity::load(&self.dir)?;
        ensure!(
            self.settings.self_id.is_empty() || self.settings.self_id == k.id,
            "identity mismatch"
        );
        self._lock = Some(lock);
        self.settings.self_id = k.id.clone();
        self.identity = Some(k.clone());
        Ok(k)
    }

    fn effective_device_name(&self) -> Option<String> {
        self.settings
            .device_name
            .as_deref()
            .and_then(sanitize_alias)
            .or_else(|| self.local_device_name.clone())
    }

    fn remember(
        &mut self,
        id: String,
        addr: Option<SocketAddr>,
        hints: BTreeMap<String, Value>,
        suggested_alias: Option<&str>,
        grant: Option<RouteKind>,
    ) -> Result<()> {
        let mut next = self.settings.clone();
        let grant_control = grant.is_some();
        if let Some(route) = grant {
            next.allow_incoming = true;
            if !matches!(route, RouteKind::LanDirect { .. }) {
                next.relay.allow_incoming = true;
            }
        }
        let default_prefix = &id[..8];
        let clean_alias = suggested_alias.and_then(sanitize_alias);
        let entry = next.peers.entry(id.clone()).or_insert_with(|| PeerRecord {
            alias: clean_alias
                .clone()
                .unwrap_or_else(|| default_prefix.to_owned()),
            allow_control: grant_control,
            allow_remote_exec: false,
            allowed_share_ids: None,
            allow_relay: true,
            addr,
            transport_hints: BTreeMap::new(),
        });
        if entry.alias == default_prefix
            && let Some(name) = clean_alias
        {
            entry.alias = name;
        }
        if grant_control {
            entry.allow_control = true;
        }
        if addr.is_some() {
            entry.addr = addr;
        }
        for (k, v) in hints {
            entry.transport_hints.insert(k, v);
        }
        // Publish the device and both switches together, only after the
        // durable write. A later unrelated save must never inherit a failed grant.
        let path = self.dir.join("peers.json");
        crate::identity::save_pairing(&path, &serde_json::to_vec(&next)?)?;
        self.settings = next;
        self.policy.sync_from(&self.settings, self.invite.is_some());
        self.bump_settings_revision();
        Ok(())
    }
}

#[derive(Clone)]
pub struct PeerHub {
    inner: Arc<Mutex<Inner>>,
    out_api_tx: mpsc::Sender<Incoming>,
}

impl PeerTransport for PeerHub {
    async fn open_stream(&self, peer_id: &str) -> Result<Incoming, DialError> {
        self.dial(peer_id).await
    }

    async fn record_lan_hints(&self, peer_id: &str, addrs: Vec<SocketAddr>) {
        self.record_peer_lan_hints(peer_id, addrs).await;
    }

    async fn connected_relay_fps(&self) -> Vec<String> {
        self.connected_relay_fps().await
    }
}

impl PeerHub {
    pub fn new(dir: PathBuf) -> Result<(Self, mpsc::Receiver<Incoming>)> {
        let path = dir.join("peers.json");
        let mut settings: Settings = if path.try_exists()? {
            private(&dir)?;
            private(&path)?;
            serde_json::from_slice(&fs::read(&path)?)?
        } else {
            Settings::default()
        };
        if settings.migrate_if_needed() && path.try_exists()? {
            let _ = save(&path, &serde_json::to_vec(&settings)?);
        }
        let (tx, rx) = mpsc::channel(64);
        let (pkt_tx, pkt_rx) = mpsc::channel(64);
        let policy = HubPolicy::default();
        policy.sync_from(&settings, false);

        let local_device_name = settings
            .device_name
            .as_deref()
            .and_then(sanitize_alias)
            .or_else(default_device_name);

        #[cfg(feature = "lan")]
        let lan = {
            let lan = LanBackend::new();
            lan.set_device_name(local_device_name.clone());
            lan
        };
        #[cfg(feature = "relay")]
        let relay = MinkRelayBackend::new();

        #[allow(unused_mut)]
        let mut router = CompositeRouter::default();
        #[cfg(feature = "lan")]
        router.set_lan(Some(lan.clone()));
        #[cfg(feature = "relay")]
        router.set_relay(Some(relay.clone()));

        let hub = Self {
            inner: Arc::new(Mutex::new(Inner {
                dir,
                settings,
                local_device_name,
                identity: None,
                inbound_streams: Default::default(),
                outbound_streams: Default::default(),
                closed: false,
                last_request: None,
                epoch: watch::channel(()).0,
                settings_revision: watch::channel(0u64).0,
                invite: None,
                pending: None,
                join_cancel: None,
                _lock: None,
                policy,
                router,
                #[cfg(feature = "lan")]
                lan,
                #[cfg(feature = "relay")]
                relay,
                inbound_pkt_tx: pkt_tx,
                inbound_pkt_rx: Some(pkt_rx),
                dispatcher: None,
            })),
            out_api_tx: tx,
        };
        if tokio::runtime::Handle::try_current().is_ok()
            && let Ok(mut g) = hub.inner.try_lock()
            && let Some(pkt_rx) = g.inbound_pkt_rx.take()
        {
            g.dispatcher = Some(hub.spawn_dispatcher(pkt_rx));
        }
        Ok((hub, rx))
    }

    fn spawn_dispatcher(
        &self,
        mut pkt_rx: mpsc::Receiver<InboundPacket>,
    ) -> tokio::task::JoinHandle<()> {
        // The hub owns the sending end. Never keep it alive across recv().
        let inner = Arc::downgrade(&self.inner);
        let out = self.out_api_tx.downgrade();
        tokio::spawn(async move {
            while let Some(pkt) = pkt_rx.recv().await {
                let (Some(inner), Some(out_api_tx)) = (inner.upgrade(), out.upgrade()) else {
                    break;
                };
                let hub = PeerHub { inner, out_api_tx };
                match pkt.channel {
                    InboundChannel::Api => {
                        let mut g = hub.inner.lock().await;
                        if g.settings.enabled
                            && g.settings.allow_incoming
                            && g.settings.peers.contains_key(&pkt.stream.remote_id)
                        {
                            let end = g.inbound_stream(&pkt.stream.remote_id);
                            let _ = hub.out_api_tx.try_send((pkt.stream, end));
                        }
                    }
                    InboundChannel::Nearby => {
                        let h = hub.clone();
                        tokio::spawn(async move {
                            let _ = tokio::time::timeout(
                                Duration::from_secs(60),
                                h.compare(pkt.stream),
                            )
                            .await;
                        });
                    }
                    InboundChannel::Invite => {
                        let h = hub.clone();
                        tokio::spawn(async move {
                            let _ = h.receive(pkt.stream).await;
                        });
                    }
                }
            }
        })
    }

    async fn ensure_dispatcher(&self) {
        let mut g = self.inner.lock().await;
        if !g.closed
            && let Some(pkt_rx) = g.inbound_pkt_rx.take()
        {
            g.dispatcher = Some(self.spawn_dispatcher(pkt_rx));
        }
    }

    pub async fn close(&self) {
        let (router, dispatcher) = {
            let mut g = self.inner.lock().await;
            g.closed = true;
            g.reset();
            g.settings.enabled = false;
            g.identity = None;
            g._lock = None;
            g.policy.sync_from(&g.settings, false);
            (g.router.clone(), g.dispatcher.take())
        };
        if let Some(task) = dispatcher {
            task.abort();
            let _ = task.await;
        }
        router.shutdown().await;
    }

    pub async fn relay_statuses(&self) -> Vec<RelayNodeStatus> {
        #[cfg(feature = "relay")]
        {
            let relay = self.inner.lock().await.relay.clone();
            relay.node_statuses()
        }
        #[cfg(not(feature = "relay"))]
        {
            Vec::new()
        }
    }

    pub async fn connected_relay_fps(&self) -> Vec<String> {
        #[cfg(feature = "relay")]
        {
            let relay = self.inner.lock().await.relay.clone();
            relay.connected_relay_fps()
        }
        #[cfg(not(feature = "relay"))]
        {
            Vec::new()
        }
    }

    pub async fn list(&self) -> Value {
        let g = self.inner.lock().await;
        #[cfg(feature = "lan")]
        let ((near, nearby), nearby_names) = (g.lan.snapshot(), g.lan.nearby_names_snapshot());
        #[cfg(not(feature = "lan"))]
        let ((near, nearby), nearby_names): (
            (BTreeMap<PeerId, SocketAddr>, BTreeMap<PeerId, SocketAddr>),
            BTreeMap<PeerId, String>,
        ) = ((BTreeMap::new(), BTreeMap::new()), BTreeMap::new());
        #[cfg(feature = "relay")]
        let relay_statuses = g.relay.node_statuses();
        #[cfg(not(feature = "relay"))]
        let relay_statuses: Vec<RelayNodeStatus> = Vec::new();
        json!({
            "settings": g.settings.public_view(),
            "interfaces": interfaces().into_iter().map(|(a, _)| a).collect::<Vec<_>>(),
            "near": near,
            "nearby": nearby,
            "nearby_names": nearby_names,
            "backends": g.router.statuses(),
            "relay_statuses": relay_statuses,
            "pending": g.pending.as_ref().filter(|p| p.tx.as_ref().is_none_or(|tx| !tx.is_closed())).map(|p| json!({
                "id": p.id,
                "peer": p.peer,
                "peer_name": p.peer_name,
                "fingerprint": format_fingerprint(&p.peer),
                "digits": p.digits,
                "addr": p.addr,
                "route": p.route,
                "role": p.role,
            })),
        })
    }

    pub async fn configure(&self, new: Option<Settings>) -> Result<()> {
        self.configure_with_persist(new, true).await
    }

    /// Applies settings to the live runtime without writing `peers.json`.
    /// Used for two-phase commit staging and automatic rollback on timeout.
    pub async fn configure_staged(&self, new: Settings) -> Result<()> {
        self.configure_with_persist(Some(new), false).await
    }

    /// Durably persists the current in-memory settings to `peers.json`.
    pub async fn persist_current_settings(&self) -> Result<()> {
        let g = self.inner.lock().await;
        ensure!(!g.closed, "service stopped");
        g.persist()
    }

    async fn configure_with_persist(&self, mut new: Option<Settings>, persist: bool) -> Result<()> {
        self.ensure_dispatcher().await;
        if let Some(next) = new.as_mut() {
            next.relay.validate_and_canonicalize()?;
            next.validate_shared_workspaces()?;
        }
        let (router, policy, inbound_tx) = {
            let g = self.inner.lock().await;
            ensure!(!g.closed, "service stopped");
            (
                g.router.clone(),
                Arc::new(g.policy.clone()) as Arc<dyn InboundPolicy>,
                g.inbound_pkt_tx.clone(),
            )
        };

        // Fast path for incremental peer / allow_incoming / discovery / allow_relay / relay pool updates.
        {
            let mut g = self.inner.lock().await;
            ensure!(!g.closed, "service stopped");
            let next = new.as_ref().unwrap_or(&g.settings);
            let lan = cfg!(feature = "lan") && next.route_policy != RoutePolicy::RelayOnly;
            let relay = cfg!(feature = "relay")
                && next.route_policy != RoutePolicy::LanOnly
                && next.relay.enabled
                && next.relay.has_enabled_endpoint();
            if next.enabled && !lan && !relay {
                if new.is_none() {
                    g.settings.enabled = false;
                    g.reset();
                    drop(g);
                    router.shutdown().await;
                }
                bail!("当前连接策略没有可用通道，请启用局域网直连或跨网中继");
            }
            if let Some(next) = &new
                && g.identity.is_some()
                && next.enabled
                && g.settings.enabled
                && next.ip == g.settings.ip
                && next.port == g.settings.port
            {
                let removed: Vec<_> = g
                    .settings
                    .peers
                    .keys()
                    .filter(|id| !next.peers.contains_key(*id))
                    .cloned()
                    .collect();
                let revoked_control: Vec<_> = g
                    .settings
                    .peers
                    .iter()
                    .filter(|(id, old)| {
                        next.peers
                            .get(*id)
                            .is_some_and(|p| old.allow_control && !p.allow_control)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                let revoked_remote_exec: Vec<_> = g
                    .settings
                    .peers
                    .iter()
                    .filter(|(id, old)| {
                        next.peers
                            .get(*id)
                            .is_some_and(|p| old.allow_remote_exec && !p.allow_remote_exec)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                let revoked_relay: Vec<_> = g
                    .settings
                    .peers
                    .iter()
                    .filter(|(id, old)| {
                        next.peers
                            .get(*id)
                            .is_some_and(|p| old.allow_relay && !p.allow_relay)
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                let incoming_changed = next.allow_incoming != g.settings.allow_incoming;
                let relay_changed = next.relay != g.settings.relay;
                let relay_incoming_changed =
                    next.relay.allow_incoming != g.settings.relay.allow_incoming;
                let discovery_changed = next.discovery != g.settings.discovery;
                let has_peers_changed = next.peers.is_empty() != g.settings.peers.is_empty();
                let lan_mode_changed = (next.route_policy == RoutePolicy::RelayOnly)
                    != (g.settings.route_policy == RoutePolicy::RelayOnly);
                let has_peers = !next.peers.is_empty();
                let lan_enabled = next.route_policy != RoutePolicy::RelayOnly;
                let previous = std::mem::replace(&mut g.settings, next.clone());
                #[allow(unused_variables)]
                let identity = g.identity.clone();
                #[cfg(feature = "lan")]
                let lan = g.lan.clone();
                #[cfg(feature = "relay")]
                let relay = g.relay.clone();
                let lan_ip = next.ip;
                let lan_port = next.port;
                let allow_incoming = next.allow_incoming;
                #[allow(unused_variables)]
                let discovery = next.discovery;
                let relay_cfg = next.relay.clone();

                let save_res = if persist {
                    g.persist()
                } else {
                    g.policy.sync_from(&g.settings, g.invite.is_some());
                    g.bump_settings_revision();
                    Ok(())
                };
                if let Err(e) = save_res {
                    g.settings = previous;
                    if !removed.is_empty()
                        || !revoked_control.is_empty()
                        || !revoked_remote_exec.is_empty()
                        || !revoked_relay.is_empty()
                        || incoming_changed
                        || relay_incoming_changed
                    {
                        g.reset();
                        g.settings.enabled = false;
                        drop(g);
                        router.shutdown().await;
                    }
                    return Err(e);
                }

                for id in &removed {
                    g.inbound_streams.remove(id);
                    g.outbound_streams.remove(id);
                }
                for id in &revoked_control {
                    g.inbound_streams.remove(id);
                }
                for id in &revoked_remote_exec {
                    g.inbound_streams.remove(id);
                }
                for id in &revoked_relay {
                    g.inbound_streams.remove(id);
                }
                if previous.allow_incoming && !allow_incoming {
                    g.inbound_streams.clear();
                }
                drop(g);

                for id in removed {
                    router.disconnect_peer(&id, DisconnectScope::All).await;
                }
                for id in revoked_control {
                    router
                        .disconnect_peer(&id, DisconnectScope::InboundOnly)
                        .await;
                }
                for id in revoked_remote_exec {
                    router
                        .disconnect_peer(&id, DisconnectScope::InboundOnly)
                        .await;
                }
                #[cfg(feature = "relay")]
                for id in revoked_relay {
                    relay.disconnect_peer(&id, DisconnectScope::All).await;
                }
                #[cfg(not(feature = "relay"))]
                let _ = revoked_relay;

                #[cfg(feature = "lan")]
                if incoming_changed || discovery_changed || has_peers_changed || lan_mode_changed {
                    let (_, actual_port) = lan
                        .sync_state(
                            lan_enabled.then(|| identity.clone()).flatten(),
                            policy.clone(),
                            inbound_tx.clone(),
                            lan_enabled,
                            lan_ip,
                            lan_port,
                            allow_incoming,
                            discovery,
                            has_peers,
                        )
                        .await?;
                    if actual_port != lan_port {
                        let mut g = self.inner.lock().await;
                        g.settings.port = actual_port;
                        if persist {
                            let _ = g.persist();
                        }
                    }
                }
                #[cfg(not(feature = "lan"))]
                let _ = (has_peers_changed, has_peers, lan_enabled, lan_mode_changed);
                #[cfg(feature = "relay")]
                if incoming_changed || relay_changed {
                    relay
                        .sync_state(
                            identity,
                            policy,
                            inbound_tx,
                            relay_cfg.clone(),
                            true,
                            allow_incoming,
                        )
                        .await?;
                }
                let _ = (
                    incoming_changed,
                    relay_changed,
                    relay_incoming_changed,
                    discovery_changed,
                    lan_ip,
                    lan_port,
                    relay_cfg,
                );
                return Ok(());
            }
        }

        // Full reconfigure path.
        let (identity, next_settings) = {
            let mut g = self.inner.lock().await;
            ensure!(!g.closed, "service stopped");
            g.reset();
            if let Some(next) = new {
                g.settings = next;
            }
            if !g.settings.enabled {
                if !g.settings.self_id.is_empty() {
                    g.initialize()?;
                    if persist {
                        g.persist()?;
                    } else {
                        g.policy.sync_from(&g.settings, g.invite.is_some());
                        g.bump_settings_revision();
                    }
                }
                drop(g);
                router.shutdown().await;
                return Ok(());
            }
            g.settings.enabled = false;
            let key = g.initialize()?;
            (key, g.settings.clone())
        };

        #[cfg(feature = "lan")]
        let (chosen_ip, actual_port) = {
            let lan = self.inner.lock().await.lan.clone();
            let lan_enabled = next_settings.route_policy != RoutePolicy::RelayOnly;
            if lan_enabled {
                lan.sync_state(
                    Some(identity.clone()),
                    policy.clone(),
                    inbound_tx.clone(),
                    true,
                    next_settings.ip,
                    next_settings.port,
                    next_settings.allow_incoming,
                    next_settings.discovery,
                    !next_settings.peers.is_empty(),
                )
                .await?
            } else {
                lan.sync_state(
                    None,
                    policy.clone(),
                    inbound_tx.clone(),
                    false,
                    None,
                    0,
                    false,
                    false,
                    false,
                )
                .await?;
                (next_settings.ip, next_settings.port)
            }
        };
        #[cfg(not(feature = "lan"))]
        let (chosen_ip, actual_port) = (next_settings.ip, next_settings.port);
        let _ = chosen_ip;

        #[cfg(feature = "relay")]
        {
            let relay = self.inner.lock().await.relay.clone();
            relay
                .sync_state(
                    Some(identity),
                    policy,
                    inbound_tx,
                    next_settings.relay.clone(),
                    true,
                    next_settings.allow_incoming,
                )
                .await?;
        }
        #[cfg(not(feature = "relay"))]
        let _ = (&identity, &policy, &inbound_tx);

        let mut g = self.inner.lock().await;
        ensure!(!g.closed, "service stopped");
        g.settings.port = actual_port;
        g.settings.enabled = true;
        if persist {
            if let Err(e) = g.persist() {
                g.settings.enabled = false;
                drop(g);
                router.shutdown().await;
                return Err(e);
            }
        } else {
            g.policy.sync_from(&g.settings, g.invite.is_some());
            g.bump_settings_revision();
        }
        Ok(())
    }

    pub async fn settings(&self) -> Settings {
        self.inner.lock().await.settings.clone()
    }

    pub async fn set_local_device_name(&self, name: Option<String>) {
        let mut g = self.inner.lock().await;
        let clean = name.as_deref().and_then(sanitize_alias);
        g.settings.device_name = clean.clone();
        if clean.is_some() {
            g.local_device_name = clean;
        }
        #[cfg(feature = "lan")]
        g.lan.set_device_name(g.effective_device_name());
    }

    async fn sync_incoming_after_grant(&self, sync_lan: bool, sync_relay: bool) -> Result<()> {
        #[cfg(any(feature = "lan", feature = "relay"))]
        {
            let (identity, policy, inbound_tx, settings) = {
                let g = self.inner.lock().await;
                ensure!(!g.closed, "service stopped");
                (
                    g.identity.clone(),
                    Arc::new(g.policy.clone()) as Arc<dyn InboundPolicy>,
                    g.inbound_pkt_tx.clone(),
                    g.settings.clone(),
                )
            };
            #[cfg(feature = "lan")]
            if sync_lan {
                let lan = self.inner.lock().await.lan.clone();
                let lan_enabled = settings.route_policy != RoutePolicy::RelayOnly;
                let (_, actual_port) = lan
                    .sync_state(
                        lan_enabled.then(|| identity.clone()).flatten(),
                        policy.clone(),
                        inbound_tx.clone(),
                        lan_enabled,
                        settings.ip,
                        settings.port,
                        settings.allow_incoming,
                        settings.discovery,
                        !settings.peers.is_empty(),
                    )
                    .await?;
                if actual_port != settings.port {
                    let mut g = self.inner.lock().await;
                    g.settings.port = actual_port;
                    let _ = g.persist();
                }
            }
            #[cfg(not(feature = "lan"))]
            let _ = sync_lan;

            #[cfg(feature = "relay")]
            if sync_relay {
                let relay = self.inner.lock().await.relay.clone();
                relay
                    .sync_state(
                        identity,
                        policy,
                        inbound_tx,
                        settings.relay,
                        settings.enabled,
                        settings.allow_incoming,
                    )
                    .await?;
            }
            #[cfg(not(feature = "relay"))]
            let _ = sync_relay;
        }
        #[cfg(not(any(feature = "lan", feature = "relay")))]
        {
            ensure!(!self.inner.lock().await.closed, "service stopped");
            let _ = (sync_lan, sync_relay);
        }

        Ok(())
    }

    pub async fn local_lan_api_addrs(&self) -> Vec<SocketAddr> {
        #[cfg(feature = "lan")]
        {
            let lan = self.inner.lock().await.lan.clone();
            lan.local_api_addrs()
        }
        #[cfg(not(feature = "lan"))]
        {
            Vec::new()
        }
    }

    pub async fn record_peer_lan_hints(&self, peer_id: &str, addrs: Vec<SocketAddr>) {
        #[cfg(feature = "lan")]
        {
            let lan = self.inner.lock().await.lan.clone();
            lan.record_learned_hints(peer_id, addrs);
        }
        #[cfg(not(feature = "lan"))]
        let _ = (peer_id, addrs);
    }

    pub async fn on_network_changed(&self) {
        let router = self.inner.lock().await.router.clone();
        router.on_network_changed().await;
    }

    #[cfg(feature = "relay")]
    pub async fn test_relay(&self, override_settings: Option<RelaySettings>) -> Result<u64> {
        let (identity, settings, accept_api) = {
            let mut g = self.inner.lock().await;
            ensure!(!g.closed, "service stopped");
            let id = g.initialize()?;
            let mut cfg = override_settings
                .unwrap_or_else(|| g.settings.relay.clone())
                .normalized();
            let stored = g.settings.relay.normalized();
            if let Some(ep) = cfg.endpoints.first_mut()
                && ep.token.is_empty()
                && let Some(prev) = stored.endpoints.iter().find(|s| s.url == ep.url)
            {
                ep.token = prev.token.clone();
            }
            let accept_api = g.settings.enabled && g.settings.allow_incoming && cfg.allow_incoming;
            (id, cfg, accept_api)
        };
        MinkRelayBackend::test_connection(&identity, &settings, accept_api).await
    }

    #[cfg(not(feature = "relay"))]
    pub async fn test_relay(&self, _override_settings: Option<RelaySettings>) -> Result<u64> {
        anyhow::bail!("relay feature not enabled")
    }

    #[cfg(feature = "relay")]
    pub async fn test_relay_endpoint(
        &self,
        url: &str,
        token: &str,
        spki_pin_sha256: Option<&str>,
    ) -> Result<u64> {
        let canonical = validate_relay_url(url)?;
        let pin = match spki_pin_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(validate_spki_pin_sha256(raw)?),
            None => None,
        };
        let (identity, accept_api) = {
            let mut g = self.inner.lock().await;
            ensure!(!g.closed, "service stopped");
            let id = g.initialize()?;
            let accept_api =
                g.settings.enabled && g.settings.allow_incoming && g.settings.relay.allow_incoming;
            (id, accept_api)
        };
        MinkRelayBackend::test_endpoint(&identity, &canonical, token, pin.as_deref(), accept_api)
            .await
    }

    #[cfg(not(feature = "relay"))]
    pub async fn test_relay_endpoint(
        &self,
        _url: &str,
        _token: &str,
        _spki_pin_sha256: Option<&str>,
    ) -> Result<u64> {
        anyhow::bail!("relay feature not enabled")
    }

    pub async fn dial(&self, id: &str) -> Result<Incoming, DialError> {
        let (router, policy, allow_relay, req, end) = {
            let mut g = self.inner.lock().await;
            if !g.settings.enabled {
                return Err(DialError::Unauthorized("disabled".into()));
            }
            let Some(peer) = g.settings.peers.get(id).cloned() else {
                return Err(DialError::Unauthorized("unknown peer".into()));
            };
            let req = DialRequest {
                peer_id: id.to_owned(),
                purpose: ChannelPurpose::Api,
                lan_hints: peer.addr.into_iter().collect(),
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: peer.transport_hints,
                timeout: Duration::from_secs(5),
            };
            (
                g.router.clone(),
                g.settings.route_policy,
                peer.allow_relay,
                req,
                g.outbound_stream(id),
            )
        };
        let stream = router.open_stream(policy, &req, allow_relay).await?;
        Ok((stream, end))
    }

    pub async fn authorized(&self, id: &str) -> bool {
        let g = self.inner.lock().await;
        g.settings.enabled
            && g.settings.allow_incoming
            && g.settings.peers.get(id).is_some_and(|p| p.allow_control)
    }

    pub async fn subscribe_settings(&self) -> watch::Receiver<u64> {
        self.inner.lock().await.settings_revision.subscribe()
    }

    fn authorized_remote_exec_locked(settings: &Settings, id: &str, route: RouteKind) -> bool {
        if !settings.enabled || !settings.allow_incoming {
            return false;
        }
        let Some(peer) = settings.peers.get(id) else {
            return false;
        };
        if !peer.allow_remote_exec {
            return false;
        }
        if !matches!(route, RouteKind::LanDirect { .. })
            && (!settings.relay.allow_incoming || !peer.allow_relay)
        {
            return false;
        }
        true
    }

    /// Returns whether `id` is authorized to invoke `/api/exec/*` over `route`.
    /// Independent of `allow_control` so a peer can share workspaces without granting full machine takeover.
    pub async fn authorized_remote_exec(&self, id: &str, route: RouteKind) -> bool {
        let g = self.inner.lock().await;
        Self::authorized_remote_exec_locked(&g.settings, id, route)
    }

    /// Returns whether `id` holds either full control (`allow_control`) or remote execution
    /// (`allow_remote_exec`) authorization on `route`.
    pub async fn authorized_any(&self, id: &str, route: RouteKind) -> bool {
        let g = self.inner.lock().await;
        let control = g.settings.enabled
            && g.settings.allow_incoming
            && g.settings.peers.get(id).is_some_and(|p| p.allow_control);
        control || Self::authorized_remote_exec_locked(&g.settings, id, route)
    }

    /// Lists currently valid shared workspaces authorized for `id` on `route`.
    pub async fn exec_workspaces_for(&self, id: &str, route: RouteKind) -> Vec<SharedWorkspace> {
        let g = self.inner.lock().await;
        if !Self::authorized_remote_exec_locked(&g.settings, id, route) {
            return Vec::new();
        }
        let Some(peer) = g.settings.peers.get(id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for ws in &g.settings.shared_workspaces {
            let allowed = match &peer.allowed_share_ids {
                None => true,
                Some(ids) => ids.iter().any(|allowed_id| allowed_id == &ws.id),
            };
            if !allowed {
                continue;
            }
            if let Ok(canon) = fs::canonicalize(&ws.path)
                && canon.is_dir()
            {
                let mut resolved = ws.clone();
                resolved.path = canon;
                resolved.allow_shell = ws.effective_allow_shell();
                out.push(resolved);
            }
        }
        out
    }

    /// Checks whether `id` may execute tools/file operations on `share_id` over `route`,
    /// returning the canonicalized `SharedWorkspace` policy if authorized.
    pub async fn can_exec_share(
        &self,
        id: &str,
        share_id: &str,
        route: RouteKind,
    ) -> Option<SharedWorkspace> {
        let g = self.inner.lock().await;
        if !Self::authorized_remote_exec_locked(&g.settings, id, route) {
            return None;
        }
        let peer = g.settings.peers.get(id)?;
        if let Some(ids) = &peer.allowed_share_ids
            && !ids.iter().any(|allowed_id| allowed_id == share_id)
        {
            return None;
        }
        let ws = g
            .settings
            .shared_workspaces
            .iter()
            .find(|ws| ws.id == share_id)?;
        let canon = fs::canonicalize(&ws.path).ok()?;
        if !canon.is_dir() {
            return None;
        }
        let mut resolved = ws.clone();
        resolved.path = canon;
        resolved.allow_shell = ws.effective_allow_shell();
        Some(resolved)
    }

    #[cfg(feature = "lan")]
    pub async fn request_pair(&self, id: &str) -> Result<()> {
        let (lan, addrs, mut stop) = {
            let g = self.inner.lock().await;
            ensure!(
                g.settings.enabled && g.settings.discovery && id != g.settings.self_id,
                "disabled"
            );
            let mut addrs = g.lan.nearby_addrs(id);
            addrs.retain(|a| g.lan.check_nearby_addr(*a).is_ok());
            ensure!(!addrs.is_empty(), "not nearby");
            (g.lan.clone(), addrs, g.epoch.subscribe())
        };
        let req = DialRequest {
            peer_id: id.to_owned(),
            purpose: ChannelPurpose::Pair,
            lan_hints: addrs,
            pair_gate_token: None,
            allowed_relay_fps: None,
            transport_hints: BTreeMap::new(),
            timeout: Duration::from_secs(5),
        };
        tokio::select! {
            _ = stop.changed() => anyhow::bail!("cancelled"),
            result = tokio::time::timeout(Duration::from_secs(60), async {
                let stream = lan.open_stream(&req).await?;
                self.compare(stream).await
            }) => result?
        }
    }

    #[cfg(not(feature = "lan"))]
    pub async fn request_pair(&self, _id: &str) -> Result<()> {
        anyhow::bail!("LAN discovery not enabled")
    }

    async fn compare(&self, mut s: VerifiedStream) -> Result<()> {
        let RouteKind::LanDirect { mut addr } = s.route else {
            anyhow::bail!("nearby comparison requires LAN direct stream");
        };
        let port = {
            let g = self.inner.lock().await;
            ensure!(
                g.settings.enabled && g.settings.discovery && s.remote_id != g.settings.self_id,
                "self or disabled"
            );
            g.settings.port
        };
        let bytes = s.pairing_ekm.context("missing pairing EKM")?;
        let nonce = random();
        let hash = |n: &[u8]| Sha256::digest(n);
        let mut commitment = [0; 32];
        let mut other = [0; 64];
        tokio::time::timeout(Duration::from_secs(5), async {
            let commitment_hash = hash(nonce.as_bytes());
            s.io.write_all(commitment_hash.as_slice()).await?;
            s.io.flush().await?;
            s.io.read_exact(&mut commitment).await?;
            s.io.write_all(nonce.as_bytes()).await?;
            s.io.flush().await?;
            s.io.read_exact(&mut other).await
        })
        .await??;
        let other_hash = hash(&other);
        ensure!(other_hash.as_slice() == commitment, "invalid commitment");
        let mut nonces = [nonce.as_bytes(), &other[..]];
        nonces.sort();
        let digest = hash(&[&bytes[..], nonces[0], nonces[1]].concat());
        let value = u64::from_be_bytes(digest.as_slice()[..8].try_into()?);
        let digits = format!("{:08}", value % 100_000_000);
        s.io.write_u16(port).await?;
        s.io.flush().await?;
        addr.set_port(tokio::time::timeout(Duration::from_secs(4), s.io.read_u16()).await??);
        let rx_tuple = {
            let mut g = self.inner.lock().await;
            #[cfg(feature = "lan")]
            g.lan.check_nearby_addr(addr)?;
            ensure!(
                g.pending
                    .as_ref()
                    .is_none_or(|p| p.tx.as_ref().is_none_or(|tx| tx.is_closed()))
                    && g.last_request
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(3)),
                "busy"
            );
            g.last_request = Some(Instant::now());
            let (tx, rx) = oneshot::channel();
            #[cfg(feature = "lan")]
            let peer_name = g.lan.nearby_name(&s.remote_id);
            #[cfg(not(feature = "lan"))]
            let peer_name = None;
            g.pending = Some(Pending {
                id: random(),
                peer: s.remote_id.clone(),
                peer_name: peer_name.clone(),
                digits: Some(digits),
                addr: Some(addr),
                route: "lan".into(),
                role: "inviter".into(),
                tx: Some(tx),
                saved: None,
            });
            (rx, peer_name, g.epoch.subscribe())
        };
        let (rx, peer_name, stop) = (rx_tuple.0, rx_tuple.1, rx_tuple.2);
        let (mut read, mut write) = tokio::io::split(&mut s.io);
        let (local_decision, _) = tokio::try_join!(
            async {
                let decision = rx.await?;
                ensure!(decision.approve, "declined");
                write.write_u8(1).await?;
                write.flush().await?;
                Ok::<_, anyhow::Error>(decision)
            },
            async {
                ensure!(read.read_u8().await? == 1, "declined");
                Ok::<_, anyhow::Error>(())
            }
        )?;
        let (need_lan_sync, need_relay_sync) = {
            let mut g = self.inner.lock().await;
            ensure!(!stop.has_changed()? && g.settings.discovery, "cancelled");
            let prev_incoming = g.settings.allow_incoming;
            let peers_was_empty = g.settings.peers.is_empty();
            g.remember(
                s.remote_id,
                Some(addr),
                BTreeMap::new(),
                peer_name.as_deref(),
                local_decision.grant_control.then_some(s.route),
            )?;
            let flipped = !prev_incoming && g.settings.allow_incoming;
            let first_peer_added = peers_was_empty && !g.settings.peers.is_empty();
            (
                (flipped || first_peer_added)
                    && cfg!(feature = "lan")
                    && g.settings.route_policy != RoutePolicy::RelayOnly,
                flipped && cfg!(feature = "relay") && g.settings.relay.enabled,
            )
        };
        if (need_lan_sync || need_relay_sync)
            && let Err(e) = self
                .sync_incoming_after_grant(need_lan_sync, need_relay_sync)
                .await
        {
            eprintln!("[mink-peer] sync incoming after grant failed: {e}");
        }
        Ok(())
    }

    pub async fn invite(&self) -> Result<String> {
        let (has_lan, has_relay, relay_fps) = {
            let mut g = self.inner.lock().await;
            ensure!(g.settings.enabled, "disabled");
            if let Some(w) = g.invite.take() {
                w.cancel.send_replace(());
            }
            g.policy.set_pair_window(false);
            let has_lan = cfg!(feature = "lan") && g.lan_ready();
            let norm = g.settings.relay.normalized();
            let relay_fps: Vec<String> = if cfg!(feature = "relay") && norm.enabled {
                norm.endpoints
                    .iter()
                    .filter(|e| e.enabled)
                    .filter_map(|e| canonical_relay_fp(&e.url))
                    .collect()
            } else {
                Vec::new()
            };
            let has_relay = !relay_fps.is_empty();
            ensure!(has_lan || has_relay, "请先启用局域网或跨网中继");
            (has_lan, has_relay, relay_fps)
        };

        #[cfg(feature = "lan")]
        let lan_addrs = if has_lan {
            let lan = self.inner.lock().await.lan.clone();
            lan.start_invite_listener(Duration::from_secs(120))
                .await
                .map(|(_, addrs)| addrs)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        #[cfg(not(feature = "lan"))]
        let lan_addrs: Vec<SocketAddr> = {
            let _ = has_lan;
            Vec::new()
        };

        let secret = random();
        let gate_token = pair_gate_token(&secret);

        #[cfg(feature = "relay")]
        if has_relay {
            let relay = self.inner.lock().await.relay.clone();
            relay.set_pair_window(true, Some(gate_token), 120).await;
        }
        #[cfg(not(feature = "relay"))]
        let _ = (&has_relay, &gate_token);

        let mut g = self.inner.lock().await;
        if !g.settings.enabled {
            drop(g);
            #[cfg(feature = "lan")]
            if !lan_addrs.is_empty() {
                let lan = self.inner.lock().await.lan.clone();
                lan.stop_invite_listener().await;
            }
            #[cfg(feature = "relay")]
            if has_relay {
                let relay = self.inner.lock().await.relay.clone();
                relay.set_pair_window(false, None, 0).await;
            }
            bail!("disabled");
        }
        let relay_fp = relay_fps.first().cloned();
        if lan_addrs.is_empty() && relay_fps.is_empty() {
            drop(g);
            #[cfg(feature = "lan")]
            {
                let lan = self.inner.lock().await.lan.clone();
                lan.stop_invite_listener().await;
            }
            #[cfg(feature = "relay")]
            if has_relay {
                let relay = self.inner.lock().await.relay.clone();
                relay.set_pair_window(false, None, 0).await;
            }
            bail!("无可用配对通道");
        }
        let exp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            + 120;
        let inv = InvitationV2 {
            v: 2,
            id: g.settings.self_id.clone(),
            secret: secret.clone(),
            lan: lan_addrs.first().copied(),
            lan_addrs,
            relay_fp,
            relay_fps,
            exp,
        };
        let code = format!(
            "mink-pair-v2.{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&inv)?)
        );
        let (cancel, mut cancelled) = watch::channel(());
        if g.pending.as_ref().is_some_and(|p| p.tx.is_some()) {
            g.pending = None;
        }
        g.invite = Some(Window {
            secret: secret.clone(),
            until: Instant::now() + Duration::from_secs(120),
            failures: 0,
            cancel: cancel.clone(),
        });
        g.policy.set_pair_window(true);
        let hub = self.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancelled.changed() => return,
                _ = tokio::time::sleep(Duration::from_secs(120)) => {}
            }
            cancel.send_replace(());
            let expired_here = {
                let mut g = hub.inner.lock().await;
                if g.invite.as_ref().is_some_and(|w| w.secret == secret) {
                    g.invite = None;
                    g.policy.set_pair_window(false);
                    true
                } else {
                    false
                }
            };
            #[cfg(feature = "relay")]
            if expired_here {
                let relay = hub.inner.lock().await.relay.clone();
                relay.set_pair_window(false, None, 0).await;
            }
            #[cfg(not(feature = "relay"))]
            let _ = expired_here;
        });
        Ok(code)
    }

    pub async fn cancel(&self) {
        {
            let mut g = self.inner.lock().await;
            if g.pending
                .as_ref()
                .is_some_and(|p| (p.role == "inviter" && p.digits.is_some()) || p.role == "joiner")
                || g.pending.as_ref().is_some_and(|p| p.digits.is_none())
            {
                g.pending = None;
            }
            if let Some(w) = g.invite.take() {
                w.cancel.send_replace(());
            }
            if let Some((_, tx)) = g.join_cancel.take() {
                tx.send_replace(());
            }
            g.policy.set_pair_window(false);
        }
        #[cfg(feature = "lan")]
        {
            let lan = self.inner.lock().await.lan.clone();
            lan.stop_invite_listener().await;
        }
        #[cfg(feature = "relay")]
        {
            let relay = self.inner.lock().await.relay.clone();
            relay.set_pair_window(false, None, 0).await;
        }
    }

    pub async fn decide(&self, id: &str, approve: bool) -> Result<()> {
        self.decide_with_grant(id, approve, false).await
    }

    pub async fn decide_with_grant(
        &self,
        id: &str,
        approve: bool,
        grant_control: bool,
    ) -> Result<()> {
        let mut g = self.inner.lock().await;
        ensure!(
            g.pending
                .as_ref()
                .is_some_and(|p| p.id == id && p.tx.is_some()),
            "expired"
        );
        let pending = g.pending.take().unwrap();
        ensure!(
            pending
                .tx
                .unwrap()
                .send(PairDecision {
                    approve,
                    grant_control: approve && grant_control,
                })
                .is_ok(),
            "expired"
        );
        drop(g);
        if approve && let Some(saved) = pending.saved {
            saved.await.context("配对未保存，请重新发起配对")?;
        }
        Ok(())
    }

    async fn receive(&self, mut s: VerifiedStream) -> Result<()> {
        ensure!(s.remote_id != self.settings().await.self_id, "self pairing");
        let ekm = s.pairing_ekm.context("missing pairing EKM")?;
        let route_label = match &s.route {
            RouteKind::LanDirect { .. } => "lan",
            RouteKind::Relay { .. } | RouteKind::DirectP2p { .. } => "relay",
        };
        let mut head = [0u8; 4];
        tokio::time::timeout(Duration::from_secs(5), s.io.read_exact(&mut head)).await??;

        let is_v2 = &head == MP2_MAGIC;
        let (secret, peer_api_port, peer_lan_addrs, peer_device_name, hints) = if is_v2 {
            let len =
                tokio::time::timeout(Duration::from_secs(5), s.io.read_u16()).await?? as usize;
            ensure!(len <= 4096, "pairing payload too large");
            let mut body = vec![0u8; len];
            tokio::time::timeout(Duration::from_secs(5), s.io.read_exact(&mut body)).await??;
            let req: PairReqV2 = serde_json::from_slice(&body)?;
            ensure!(req.v == 2 && req.secret.len() == 64, "invalid");
            (
                req.secret,
                req.lan_api_port,
                req.lan_addrs,
                req.device_name.as_deref().and_then(sanitize_alias),
                req.transport_hints,
            )
        } else {
            let mut tail = [0u8; 60];
            tokio::time::timeout(Duration::from_secs(5), s.io.read_exact(&mut tail)).await??;
            let mut sec = Vec::with_capacity(64);
            sec.extend_from_slice(&head);
            sec.extend_from_slice(&tail);
            let secret = String::from_utf8(sec).context("invalid secret")?;
            let port = tokio::time::timeout(Duration::from_secs(5), s.io.read_u16()).await??;
            (secret, Some(port), Vec::new(), None, BTreeMap::new())
        };

        let peer_addr = match (&s.route, peer_api_port) {
            (RouteKind::LanDirect { addr }, Some(p)) if p != 0 => {
                let mut a = *addr;
                a.set_port(p);
                Some(a)
            }
            _ => None,
        };

        let digits = if is_v2 {
            Some(derive_v2_digits(&ekm, &secret)?)
        } else {
            None
        };

        let (saved, committed) = oneshot::channel();
        let rx = {
            let mut g = self.inner.lock().await;
            ensure!(
                g.pending
                    .as_ref()
                    .is_none_or(|p| p.tx.as_ref().is_none_or(|tx| tx.is_closed())),
                "busy"
            );
            let w = g.invite.as_mut().context("expired")?;
            ensure!(w.until > Instant::now() && w.failures < 5, "expired");
            if aws_lc_rs::constant_time::verify_slices_are_equal(
                secret.as_bytes(),
                w.secret.as_bytes(),
            )
            .is_err()
            {
                w.failures += 1;
                anyhow::bail!("invalid")
            }
            w.failures = 5;
            let (tx, rx) = oneshot::channel();
            g.pending = Some(Pending {
                digits,
                addr: peer_addr,
                id: random(),
                peer: s.remote_id.clone(),
                peer_name: peer_device_name.clone(),
                route: route_label.into(),
                role: "inviter".into(),
                tx: Some(tx),
                saved: Some(committed),
            });
            rx
        };
        let decision = rx.await?;
        ensure!(decision.approve, "declined");
        let (need_lan_sync, need_relay_sync) = {
            let mut g = self.inner.lock().await;
            ensure!(
                g.invite
                    .as_ref()
                    .is_some_and(|w| w.until > Instant::now() && w.secret == secret),
                "expired"
            );
            #[cfg(feature = "lan")]
            if !peer_lan_addrs.is_empty() {
                g.lan.record_learned_hints(&s.remote_id, peer_lan_addrs);
            }
            #[cfg(not(feature = "lan"))]
            let _ = &peer_lan_addrs;
            let prev_incoming = g.settings.allow_incoming;
            let prev_relay_incoming = g.settings.relay.allow_incoming;
            let peers_was_empty = g.settings.peers.is_empty();
            g.remember(
                s.remote_id,
                peer_addr,
                hints,
                peer_device_name.as_deref(),
                decision.grant_control.then_some(s.route),
            )?;
            let _ = saved.send(());
            let first_peer_added = peers_was_empty && !g.settings.peers.is_empty();
            let lan_flipped = ((!prev_incoming && g.settings.allow_incoming) || first_peer_added)
                && cfg!(feature = "lan")
                && g.settings.route_policy != RoutePolicy::RelayOnly;
            let relay_flipped = (!prev_incoming && g.settings.allow_incoming)
                || (!prev_relay_incoming && g.settings.relay.allow_incoming);
            (
                lan_flipped,
                relay_flipped && cfg!(feature = "relay") && g.settings.relay.enabled,
            )
        };
        if (need_lan_sync || need_relay_sync)
            && let Err(e) = self
                .sync_incoming_after_grant(need_lan_sync, need_relay_sync)
                .await
        {
            eprintln!("[mink-peer] sync incoming after grant failed: {e}");
        }
        let (port, my_lan_addrs, my_device_name) = {
            let g = self.inner.lock().await;
            let port = if g.lan_ready() && g.settings.port != 0 {
                Some(g.settings.port)
            } else {
                None
            };
            #[cfg(feature = "lan")]
            let my_addrs = if g.lan_ready() {
                g.lan.local_api_addrs()
            } else {
                Vec::new()
            };
            #[cfg(not(feature = "lan"))]
            let my_addrs = Vec::new();
            (port, my_addrs, g.effective_device_name())
        };
        if is_v2 {
            let accept = PairAcceptV2 {
                lan_api_port: port,
                lan_addrs: my_lan_addrs,
                device_name: my_device_name,
                transport_hints: BTreeMap::new(),
            };
            write_mp2_json(&mut s.io, &accept).await?;
        } else {
            s.io.write_u16(port.unwrap_or(0)).await?;
            s.io.flush().await?;
        }
        // Wait briefly for the joiner to read the accept frame and close TLS cleanly
        // before tearing down the relay bridge from the inviter side.
        let mut ack_eof = [0u8; 1];
        let _ = tokio::time::timeout(Duration::from_secs(3), s.io.read(&mut ack_eof)).await;
        let _ = s.io.shutdown().await;
        {
            let mut g = self.inner.lock().await;
            if g.invite.as_ref().is_some_and(|w| w.secret == secret)
                && let Some(w) = g.invite.take()
            {
                w.cancel.send_replace(());
            }
            g.policy.set_pair_window(false);
        }
        #[cfg(feature = "lan")]
        {
            let lan = self.inner.lock().await.lan.clone();
            lan.stop_invite_listener().await;
        }
        #[cfg(feature = "relay")]
        {
            let relay = self.inner.lock().await.relay.clone();
            relay.set_pair_window(false, None, 0).await;
        }
        Ok(())
    }

    pub async fn pair(&self, code: &str, manual: Option<SocketAddr>) -> Result<()> {
        let parsed = parse_invitation(code)?;
        match parsed {
            ParsedInvitation::V1(i) => self.pair_v1(i, manual).await,
            ParsedInvitation::V2(i) => self.pair_v2(i, manual).await,
        }
    }

    #[cfg(feature = "lan")]
    async fn pair_v1(&self, i: InvitationV1, manual: Option<SocketAddr>) -> Result<()> {
        let addr = manual.unwrap_or(i.addr);
        let (lan, port, mut end) = {
            let g = self.inner.lock().await;
            ensure!(
                g.settings.enabled && i.id != g.settings.self_id && i.secret.len() == 64,
                "invalid"
            );
            g.lan.check_addr(addr)?;
            (g.lan.clone(), g.settings.port, g.epoch.subscribe())
        };
        let req = DialRequest {
            peer_id: i.id.clone(),
            purpose: ChannelPurpose::Pair,
            lan_hints: vec![addr],
            pair_gate_token: None,
            allowed_relay_fps: None,
            transport_hints: BTreeMap::new(),
            timeout: Duration::from_secs(5),
        };
        let mut s = lan.open_stream(&req).await?;
        ensure!(!end.has_changed()?, "cancelled");
        s.io.write_all(i.secret.as_bytes()).await?;
        s.io.write_u16(port).await?;
        s.io.flush().await?;
        let remote = tokio::select! {
            _ = end.changed() => anyhow::bail!("cancelled"),
            p = tokio::time::timeout(Duration::from_secs(125), s.io.read_u16()) => p??,
        };
        let _ = s.io.shutdown().await;
        let need_lan_sync = {
            let mut g = self.inner.lock().await;
            ensure!(!end.has_changed()?, "cancelled");
            let peers_was_empty = g.settings.peers.is_empty();
            g.remember(
                i.id,
                Some(SocketAddr::new(addr.ip(), remote)),
                BTreeMap::new(),
                None,
                None,
            )?;
            peers_was_empty
                && !g.settings.peers.is_empty()
                && cfg!(feature = "lan")
                && g.settings.route_policy != RoutePolicy::RelayOnly
        };
        if need_lan_sync && let Err(e) = self.sync_incoming_after_grant(true, false).await {
            eprintln!("[mink-peer] sync incoming after grant failed: {e}");
        }
        Ok(())
    }

    #[cfg(not(feature = "lan"))]
    async fn pair_v1(&self, _i: InvitationV1, _manual: Option<SocketAddr>) -> Result<()> {
        anyhow::bail!("v1 pairing requires LAN feature")
    }

    async fn pair_v2(&self, i: InvitationV2, manual: Option<SocketAddr>) -> Result<()> {
        ensure!(
            is_valid_peer_id(&i.id) && i.secret.len() == 64,
            "invalid invitation"
        );
        if i.exp > 0 {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            ensure!(now <= i.exp.saturating_add(300), "邀请已过期");
        }
        let (
            router,
            policy,
            relay_enabled,
            local_relay_fps,
            lan_hints,
            my_lan_port,
            my_lan_addrs,
            my_device_name,
            mut end,
        ) = {
            let g = self.inner.lock().await;
            ensure!(g.settings.enabled && i.id != g.settings.self_id, "invalid");
            let mut hints = Vec::new();
            if let Some(m) = manual {
                #[cfg(feature = "lan")]
                g.lan.check_direct_addr(m)?;
                hints.push(m);
            } else if g.lan_ready() {
                #[cfg(feature = "lan")]
                for addr in i.lan_addrs.iter().copied().chain(i.lan) {
                    if !hints.contains(&addr) && g.lan.check_direct_addr(addr).is_ok() {
                        hints.push(addr);
                    }
                }
                #[cfg(not(feature = "lan"))]
                let _ = (&i.lan_addrs, &i.lan);
            }
            let my_lan_port = if g.lan_ready() && g.settings.port != 0 {
                Some(g.settings.port)
            } else {
                None
            };
            #[cfg(feature = "lan")]
            let my_lan_addrs = if g.lan_ready() {
                g.lan.local_api_addrs()
            } else {
                Vec::new()
            };
            #[cfg(not(feature = "lan"))]
            let my_lan_addrs = Vec::new();
            let norm_relay = g.settings.relay.normalized();
            let local_fps: Vec<String> = if cfg!(feature = "relay") && norm_relay.enabled {
                norm_relay
                    .endpoints
                    .iter()
                    .filter(|e| e.enabled)
                    .filter_map(|e| canonical_relay_fp(&e.url))
                    .collect()
            } else {
                Vec::new()
            };
            (
                g.router.clone(),
                g.settings.route_policy,
                !local_fps.is_empty(),
                local_fps,
                hints,
                my_lan_port,
                my_lan_addrs,
                g.effective_device_name(),
                g.epoch.subscribe(),
            )
        };

        let inv_fps: Vec<String> = if !i.relay_fps.is_empty() {
            i.relay_fps.clone()
        } else {
            i.relay_fp.clone().into_iter().collect()
        };
        let common_fps: Vec<String> = local_relay_fps
            .iter()
            .filter(|fp| inv_fps.iter().any(|other| other == *fp))
            .cloned()
            .collect();
        let relay_fp_mismatch = relay_enabled && !inv_fps.is_empty() && common_fps.is_empty();
        if lan_hints.is_empty() {
            ensure!(relay_enabled, "无可用局域网或中继通道");
            ensure!(!relay_fp_mismatch, "两端未配置共同的可用中继地址");
        }

        let effective_policy = if lan_hints.is_empty() {
            RoutePolicy::RelayOnly
        } else {
            policy
        };
        let allow_relay = relay_enabled && !relay_fp_mismatch;

        let req = DialRequest {
            peer_id: i.id.clone(),
            purpose: ChannelPurpose::Pair,
            lan_hints,
            pair_gate_token: Some(pair_gate_token(&i.secret)),
            allowed_relay_fps: if inv_fps.is_empty() {
                None
            } else {
                Some(common_fps)
            },
            transport_hints: BTreeMap::new(),
            timeout: Duration::from_secs(5),
        };
        let mut s = match router
            .open_stream(effective_policy, &req, allow_relay)
            .await
        {
            Ok(s) => s,
            Err(e) if relay_fp_mismatch => {
                anyhow::bail!("局域网直连失败（{e}），且两端未配置共同的可用中继地址");
            }
            Err(e) => return Err(e.into()),
        };
        ensure!(!end.has_changed()?, "cancelled");
        let ekm = s.pairing_ekm.context("missing pairing EKM")?;
        let digits = derive_v2_digits(&ekm, &i.secret)?;
        let route_label = match &s.route {
            RouteKind::LanDirect { .. } => "lan",
            RouteKind::Relay { .. } | RouteKind::DirectP2p { .. } => "relay",
        };
        let req_msg = PairReqV2 {
            v: 2,
            secret: i.secret.clone(),
            lan_api_port: my_lan_port,
            lan_addrs: my_lan_addrs,
            device_name: my_device_name,
            transport_hints: BTreeMap::new(),
        };
        write_mp2_json(&mut s.io, &req_msg).await?;

        let joiner_pending_id = random();
        let (jcancel_tx, mut jcancel_rx) = watch::channel(());
        {
            let mut g = self.inner.lock().await;
            ensure!(!end.has_changed()?, "cancelled");
            if let Some((previous, prev)) = g.join_cancel.take() {
                prev.send_replace(());
                g.finish_join(&previous);
            }
            g.join_cancel = Some((joiner_pending_id.clone(), jcancel_tx));
            if g.pending.is_none() {
                g.pending = Some(Pending {
                    id: joiner_pending_id.clone(),
                    peer: i.id.clone(),
                    peer_name: None,
                    digits: Some(digits),
                    addr: match s.route {
                        RouteKind::LanDirect { addr } => Some(addr),
                        _ => None,
                    },
                    route: route_label.into(),
                    role: "joiner".into(),
                    tx: None,
                    saved: None,
                });
            }
        }

        let mut registration = JoinRegistration {
            inner: self.inner.clone(),
            id: Some(joiner_pending_id.clone()),
        };
        let accept_res: Result<PairAcceptV2> = tokio::select! {
            _ = end.changed() => Err(anyhow::anyhow!("cancelled")),
            _ = jcancel_rx.changed() => Err(anyhow::anyhow!("cancelled")),
            res = tokio::time::timeout(Duration::from_secs(125), read_mp2_json(&mut s.io)) => {
                res.map_err(anyhow::Error::from).and_then(|r| r)
            }
        };

        let accept = accept_res?;
        let _ = tokio::time::timeout(Duration::from_secs(3), s.io.shutdown()).await;
        let mut g = self.inner.lock().await;
        registration.id = None;
        ensure!(g.finish_join(&joiner_pending_id), "cancelled");
        ensure!(!end.has_changed()?, "cancelled");
        #[cfg(feature = "lan")]
        if !accept.lan_addrs.is_empty() {
            g.lan.record_learned_hints(&i.id, accept.lan_addrs);
        }
        let peer_addr = match (&s.route, accept.lan_api_port) {
            (RouteKind::LanDirect { addr }, Some(p)) if p != 0 => {
                Some(SocketAddr::new(addr.ip(), p))
            }
            _ => None,
        };
        let need_lan_sync = {
            let peers_was_empty = g.settings.peers.is_empty();
            g.remember(
                i.id,
                peer_addr,
                accept.transport_hints,
                accept.device_name.as_deref(),
                None,
            )?;
            peers_was_empty
                && !g.settings.peers.is_empty()
                && cfg!(feature = "lan")
                && g.settings.route_policy != RoutePolicy::RelayOnly
        };
        drop(g);
        if need_lan_sync && let Err(e) = self.sync_incoming_after_grant(true, false).await {
            eprintln!("[mink-peer] sync incoming after grant failed: {e}");
        }
        Ok(())
    }
}

impl Inner {
    fn lan_ready(&self) -> bool {
        self.settings.route_policy != RoutePolicy::RelayOnly
            && match self.settings.ip {
                Some(pinned) => interfaces().iter().any(|(ip, _)| *ip == pinned),
                None => interfaces().iter().any(|(ip, _)| !ip.is_loopback()),
            }
    }
}

#[cfg(all(test, feature = "lan"))]
mod tests {
    use super::*;
    use crate::identity::PAIR;
    use std::net::Ipv4Addr;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn nearby_comparison_requires_both_devices() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (a, _) = PeerHub::new(tmp.path().join("a"))?;
        let (b, _) = PeerHub::new(tmp.path().join("b"))?;
        let occupied = TcpListener::bind("127.0.0.1:0").await?;
        for h in [&a, &b] {
            h.configure(Some(Settings {
                enabled: true,
                ip: Some(Ipv4Addr::LOCALHOST),
                port: occupied.local_addr()?.port(),
                allow_incoming: true,
                ..Default::default()
            }))
            .await?;
            assert_ne!(h.settings().await.port, occupied.local_addr()?.port());
            h.inner.lock().await.settings.discovery = true;
        }
        let aid = a.settings().await.self_id;
        let bid = b.settings().await.self_id;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let (a_lan, b_lan) = {
            (
                a.inner.lock().await.lan.clone(),
                b.inner.lock().await.lan.clone(),
            )
        };
        a_lan.insert_test_nearby(bid.clone(), listener.local_addr()?);
        b_lan.attach_test_nearby_listener(listener).await;

        let request = tokio::spawn({
            let a = a.clone();
            let id = bid.clone();
            async move { a.request_pair(&id).await }
        });
        let (left, right) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let l = a.list().await;
                let r = b.list().await;
                if l["pending"].is_object() && r["pending"].is_object() {
                    break (l["pending"].clone(), r["pending"].clone());
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await?;
        assert_eq!(left["digits"], right["digits"]);
        assert_eq!(left["digits"].as_str().unwrap().len(), 8);
        a.decide(left["id"].as_str().unwrap(), true).await?;
        assert!(a.decide(left["id"].as_str().unwrap(), true).await.is_err());
        assert!(a.settings().await.peers.is_empty());
        b.decide(right["id"].as_str().unwrap(), true).await?;
        request.await??;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !b.settings().await.peers.contains_key(&aid) {
                tokio::task::yield_now().await
            }
        })
        .await?;
        assert!(!a.authorized(&bid).await && !b.authorized(&aid).await);
        let port = a.settings().await.port;
        a.close().await;
        let _listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await?;
        let (reopened, _) = PeerHub::new(tmp.path().join("a"))?;
        reopened.configure(None).await?;
        assert_eq!(reopened.settings().await.self_id, aid);
        reopened.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn invite_v2_does_not_grant_control_and_revocation_closes_streams() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (a, _) = PeerHub::new(tmp.path().join("new-home/a"))?;
        let (b, mut rx) = PeerHub::new(tmp.path().join("b"))?;
        for h in [&a, &b] {
            h.configure(Some(Settings {
                enabled: true,
                ip: Some(Ipv4Addr::LOCALHOST),
                allow_incoming: true,
                ..Default::default()
            }))
            .await?;
        }
        let code = b.invite().await?;
        assert!(code.starts_with("mink-pair-v2."));
        let ParsedInvitation::V2(invite) = parse_invitation(&code)? else {
            bail!("expected v2");
        };
        let cloned = b.inner.lock().await.identity.clone().unwrap();
        let tcp = tokio::net::TcpStream::connect(invite.lan.unwrap()).await?;
        let (_, mut same_tls) = cloned
            .client_handshake(tcp, &invite.id, PAIR, Duration::from_secs(5))
            .await?;
        let _ = write_mp2_json(
            &mut same_tls,
            &PairReqV2 {
                v: 2,
                secret: invite.secret.clone(),
                lan_api_port: Some(12345),
                lan_addrs: Vec::new(),
                device_name: None,
                transport_hints: BTreeMap::new(),
            },
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), same_tls.read_u16())
                .await?
                .is_err()
        );
        assert!(b.list().await["pending"].is_null());
        let task = tokio::spawn({
            let a = a.clone();
            let code = code.clone();
            async move { a.pair(&code, None).await }
        });
        let (id, digits_b) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let p = b.list().await["pending"].clone();
                if let Some(id) = p["id"].as_str() {
                    break (id.to_owned(), p["digits"].as_str().unwrap().to_owned());
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        let digits_a = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(d) = a.list().await["pending"]["digits"].as_str() {
                    break d.to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(digits_a, digits_b);
        assert_eq!(digits_a.len(), 8);
        b.decide(&id, true).await?;
        task.await??;
        let aid = a.settings().await.self_id;
        let bid = b.settings().await.self_id;
        assert!(!b.authorized(&aid).await);
        assert!(a.pair(&code, None).await.is_err());
        let mut settings = b.settings().await;
        settings.peers.get_mut(&aid).unwrap().allow_control = true;
        b.configure(Some(settings)).await?;
        assert!(b.authorized(&aid).await);
        assert!(!a.authorized(&bid).await);
        let (_stream, _) = a.dial(&bid).await?;
        let (inbound, mut stop) = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await?
            .unwrap();
        assert_eq!(inbound.remote_id, aid);
        let mut settings = b.settings().await;
        settings.peers.get_mut(&aid).unwrap().alias = "new".into();
        b.configure(Some(settings.clone())).await?;
        assert!(!stop.has_changed()?);
        settings.discovery = true;
        b.configure(Some(settings.clone())).await?;
        assert!(!stop.has_changed()?);
        settings.discovery = false;
        b.configure(Some(settings.clone())).await?;
        assert!(!stop.has_changed()?);
        let unaffected = b.inner.lock().await.inbound_stream("other");
        settings.peers.clear();
        b.configure(Some(settings)).await?;
        assert!(stop.changed().await.is_err());
        assert!(!unaffected.has_changed()?);
        assert!(!b.authorized(&aid).await);
        b.close().await;
        let (restored, _) = PeerHub::new(tmp.path().join("b"))?;
        restored.configure(None).await?;
        assert!(restored.settings().await.allow_incoming);
        assert!(!restored.authorized(&aid).await);
        restored.close().await;
        a.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn revoking_inbound_or_toggling_allow_incoming_preserves_outbound_streams() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let (a, mut rx_a) = PeerHub::new(tmp.path().join("a"))?;
        let (b, mut rx_b) = PeerHub::new(tmp.path().join("b"))?;
        for h in [&a, &b] {
            h.configure(Some(Settings {
                enabled: true,
                ip: Some(Ipv4Addr::LOCALHOST),
                allow_incoming: true,
                ..Default::default()
            }))
            .await?;
        }
        let aid = a.settings().await.self_id;
        let bid = b.settings().await.self_id;
        let a_addr = (Ipv4Addr::LOCALHOST, a.settings().await.port).into();
        let b_addr = (Ipv4Addr::LOCALHOST, b.settings().await.port).into();
        {
            let mut sa = a.settings().await;
            sa.peers.insert(
                bid.clone(),
                PeerRecord {
                    alias: "b".into(),
                    allow_control: true,
                    allow_remote_exec: false,
                    allowed_share_ids: None,
                    allow_relay: true,
                    addr: Some(b_addr),
                    transport_hints: BTreeMap::new(),
                },
            );
            a.configure(Some(sa)).await?;
            let mut sb = b.settings().await;
            sb.peers.insert(
                aid.clone(),
                PeerRecord {
                    alias: "a".into(),
                    allow_control: true,
                    allow_remote_exec: false,
                    allowed_share_ids: None,
                    allow_relay: true,
                    addr: Some(a_addr),
                    transport_hints: BTreeMap::new(),
                },
            );
            b.configure(Some(sb)).await?;
        }
        let (_out_a_to_b, mut out_stop_a) = a.dial(&bid).await?;
        let (_in_b, in_stop_b) = tokio::time::timeout(Duration::from_secs(3), rx_b.recv())
            .await?
            .unwrap();
        let (_out_b_to_a, _out_stop_b) = b.dial(&aid).await?;
        let (_in_a, mut in_stop_a) = tokio::time::timeout(Duration::from_secs(3), rx_a.recv())
            .await?
            .unwrap();

        let mut sa = a.settings().await;
        sa.peers.get_mut(&bid).unwrap().allow_control = false;
        a.configure(Some(sa)).await?;
        assert!(in_stop_a.changed().await.is_err());
        assert!(!out_stop_a.has_changed()?);
        assert!(!in_stop_b.has_changed()?);

        let mut sa = a.settings().await;
        sa.allow_incoming = false;
        a.configure(Some(sa)).await?;
        assert!(!out_stop_a.has_changed()?);
        assert!(!in_stop_b.has_changed()?);

        let mut sa = a.settings().await;
        sa.peers.clear();
        a.configure(Some(sa)).await?;
        assert!(out_stop_a.changed().await.is_err());

        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn dial_falls_back_to_saved_addr_when_near_is_unreachable_and_ignores_empty_mdns_prefix()
    -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (a, _) = PeerHub::new(tmp.path().join("a"))?;
        let (b, _) = PeerHub::new(tmp.path().join("b"))?;
        for h in [&a, &b] {
            h.configure(Some(Settings {
                enabled: true,
                ip: Some(Ipv4Addr::LOCALHOST),
                allow_incoming: true,
                ..Default::default()
            }))
            .await?;
        }
        let aid = a.settings().await.self_id;
        let bid = b.settings().await.self_id;
        let b_addr: SocketAddr = (Ipv4Addr::LOCALHOST, b.settings().await.port).into();
        let dead = TcpListener::bind("127.0.0.1:0").await?;
        let dead_addr = dead.local_addr()?;
        drop(dead);

        {
            let mut sa = a.settings().await;
            sa.peers.insert(
                bid.clone(),
                PeerRecord {
                    alias: "b".into(),
                    allow_control: false,
                    allow_remote_exec: false,
                    allowed_share_ids: None,
                    allow_relay: true,
                    addr: Some(b_addr),
                    transport_hints: BTreeMap::new(),
                },
            );
            a.configure(Some(sa)).await?;
            let mut sb = b.settings().await;
            sb.peers.insert(
                aid.clone(),
                PeerRecord {
                    alias: "a".into(),
                    allow_control: true,
                    allow_remote_exec: false,
                    allowed_share_ids: None,
                    allow_relay: true,
                    addr: Some((Ipv4Addr::LOCALHOST, a.settings().await.port).into()),
                    transport_hints: BTreeMap::new(),
                },
            );
            b.configure(Some(sb)).await?;
        }

        let a_lan = a.inner.lock().await.lan.clone();
        a_lan.insert_test_near(bid.clone(), dead_addr);
        let (stream, _) = a.dial(&bid).await?;
        assert_eq!(stream.remote_id, bid);

        let empty_prefix = ".invalid._mink._tcp.local.".split('.').next().unwrap_or("");
        assert!(empty_prefix.is_empty());
        assert!(!(empty_prefix.len() == 16 && empty_prefix.bytes().all(|c| c.is_ascii_hexdigit())));

        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn auto_mode_enables_without_ip_and_invitation_v2_handles_multi_and_legacy_addrs()
    -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (h, _) = PeerHub::new(tmp.path().join("auto"))?;
        h.configure(Some(Settings {
            enabled: true,
            allow_incoming: true,
            discovery: false,
            ip: None,
            ..Default::default()
        }))
        .await?;
        let s = h.settings().await;
        assert!(s.enabled);
        assert_eq!(s.ip, None);
        assert_ne!(s.port, 0);

        // Legacy v2 invitation without `lan_addrs` parses cleanly.
        let legacy_inv = json!({
            "v": 2,
            "id": "b".repeat(64),
            "secret": "c".repeat(64),
            "lan": "192.168.1.50:9000",
            "exp": 0
        });
        let legacy_code = format!(
            "mink-pair-v2.{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&legacy_inv)?)
        );
        let ParsedInvitation::V2(parsed_legacy) = parse_invitation(&legacy_code)? else {
            bail!("expected v2");
        };
        assert_eq!(
            parsed_legacy.lan,
            Some("192.168.1.50:9000".parse().unwrap())
        );
        assert!(parsed_legacy.lan_addrs.is_empty());

        // Multi-address v2 invitation preserves all addresses.
        let multi_inv = InvitationV2 {
            v: 2,
            id: "b".repeat(64),
            secret: "c".repeat(64),
            lan: Some("192.168.1.50:9000".parse()?),
            lan_addrs: vec!["192.168.1.50:9000".parse()?, "10.10.2.50:9000".parse()?],
            relay_fp: Some("deadbeef".into()),
            relay_fps: vec!["deadbeef".into(), "cafebabe".into()],
            exp: 0,
        };
        let multi_code = format!(
            "mink-pair-v2.{}",
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(serde_json::to_vec(&multi_inv)?)
        );
        let ParsedInvitation::V2(parsed_multi) = parse_invitation(&multi_code)? else {
            bail!("expected v2");
        };
        assert_eq!(parsed_multi.lan_addrs.len(), 2);

        // With `discovery == false`, `request_pair` rejects even when enabled.
        assert!(h.request_pair(&"b".repeat(64)).await.is_err());

        // Refuse an unusable policy before it can replace the running LAN configuration.
        let mut relay_only = h.settings().await;
        relay_only.route_policy = RoutePolicy::RelayOnly;
        assert!(h.configure(Some(relay_only)).await.is_err());
        assert_eq!(h.settings().await.route_policy, RoutePolicy::Auto);
        assert_eq!(h.settings().await.port, s.port);
        let persisted: Settings =
            serde_json::from_slice(&fs::read(tmp.path().join("auto/peers.json"))?)?;
        assert_eq!(persisted.route_policy, RoutePolicy::Auto);
        assert!(!h.inner.lock().await.lan.has_active_invite_listener().await);

        // Even if `start_invite_listener` is called with a non-existent pinned IP, no 120s
        // listener is leaked.
        {
            let mut g = h.inner.lock().await;
            g.settings.route_policy = RoutePolicy::Auto;
            g.settings.ip = Some(Ipv4Addr::new(192, 0, 2, 1));
            assert!(!g.lan_ready());
        }
        assert!(h.invite().await.is_err());
        assert!(!h.inner.lock().await.lan.has_active_invite_listener().await);

        h.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn pairing_exchanges_device_names_and_decide_with_grant_enables_incoming_immediately()
    -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (a, _) = PeerHub::new(tmp.path().join("a"))?;
        let (b, mut rx_b) = PeerHub::new(tmp.path().join("b"))?;
        for (h, name) in [(&a, "Phone-A"), (&b, "Studio-Mac")] {
            h.configure(Some(Settings {
                enabled: true,
                ip: Some(Ipv4Addr::LOCALHOST),
                allow_incoming: false,
                ..Default::default()
            }))
            .await?;
            h.set_local_device_name(Some(name.into())).await;
        }
        let code = b.invite().await?;
        let task = tokio::spawn({
            let a = a.clone();
            let code = code.clone();
            async move { a.pair(&code, None).await }
        });
        let (pending_id, peer_name) = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let p = b.list().await["pending"].clone();
                if let Some(id) = p["id"].as_str() {
                    break (id.to_owned(), p["peer_name"].as_str().map(str::to_owned));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert_eq!(peer_name.as_deref(), Some("Phone-A"));

        // One-step confirm + grant_control enables `allow_incoming`, sets `allow_control`,
        // starts the LAN API listener, and sends back `device_name` + live `lan_api_port`.
        b.decide_with_grant(&pending_id, true, true).await?;
        task.await??;

        let aid = a.settings().await.self_id;
        let bid = b.settings().await.self_id;
        assert_eq!(b.settings().await.peers[&aid].alias, "Phone-A");
        assert_eq!(a.settings().await.peers[&bid].alias, "Studio-Mac");
        assert!(b.settings().await.allow_incoming);
        assert!(b.authorized(&aid).await);
        assert_ne!(b.settings().await.port, 0);

        // Joiner can dial immediately without any second authorization step.
        let (_stream, _) = a.dial(&bid).await?;
        let (inbound, _) = tokio::time::timeout(Duration::from_secs(3), rx_b.recv())
            .await?
            .unwrap();
        assert_eq!(inbound.remote_id, aid);

        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn first_paired_peer_activates_lan_has_peers_without_grant() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (a, _) = PeerHub::new(tmp.path().join("a"))?;
        let (b, _) = PeerHub::new(tmp.path().join("b"))?;
        for h in [&a, &b] {
            h.configure(Some(Settings {
                enabled: true,
                ip: Some(Ipv4Addr::LOCALHOST),
                allow_incoming: false,
                discovery: false,
                ..Default::default()
            }))
            .await?;
        }
        assert!(!a.inner.lock().await.lan.has_peers_cached());
        assert!(!b.inner.lock().await.lan.has_peers_cached());

        let code = b.invite().await?;
        let task = tokio::spawn({
            let a = a.clone();
            let code = code.clone();
            async move { a.pair(&code, None).await }
        });
        let pending_id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let p = b.list().await["pending"].clone();
                if let Some(id) = p["id"].as_str() {
                    break id.to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        b.decide_with_grant(&pending_id, true, false).await?;
        task.await??;

        assert!(a.inner.lock().await.lan.has_peers_cached());
        assert!(b.inner.lock().await.lan.has_peers_cached());

        a.close().await;
        b.close().await;
        Ok(())
    }
}

#[cfg(all(test, feature = "lan"))]
mod pairing_lifecycle_tests {
    use super::*;
    use tokio::time::{sleep, timeout};
    #[tokio::test]
    async fn close_releases_dispatcher() -> Result<()> {
        let base = tempfile::tempdir()?;
        let (a, mut rx) = PeerHub::new(base.path().join("a"))?;
        a.close().await;
        drop(a);
        assert!(timeout(Duration::from_secs(2), rx.recv()).await?.is_none());
        Ok(())
    }
    async fn setup(
        root: &std::path::Path,
    ) -> Result<(
        PeerHub,
        PeerHub,
        tokio::task::JoinHandle<Result<()>>,
        String,
    )> {
        let (a, _) = PeerHub::new(root.join("a"))?;
        let (b, _) = PeerHub::new(root.join("b"))?;
        for h in [&a, &b] {
            h.configure(Some(Settings {
                enabled: true,
                ip: Some(std::net::Ipv4Addr::LOCALHOST),
                ..Default::default()
            }))
            .await?;
        }
        let code = b.invite().await?;
        let join = tokio::spawn({
            let a = a.clone();
            async move { a.pair(&code, None).await }
        });
        let id = timeout(Duration::from_secs(5), async {
            loop {
                if let Some(id) = b.list().await["pending"]["id"].as_str() {
                    break id.to_owned();
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
        Ok((a, b, join, id))
    }
    #[tokio::test]
    async fn failed_grant_does_not_survive_later_save() -> Result<()> {
        let base = tempfile::tempdir()?;
        let (a, b, join, id) = setup(base.path()).await?;
        let aid = a.settings().await.self_id;
        std::fs::rename(base.path().join("b"), base.path().join("b-moved"))?;
        let decision = b.decide_with_grant(&id, true, true).await;
        let joining = timeout(Duration::from_secs(4), join).await??;
        assert!(!b.authorized(&aid).await);
        assert!(!b.settings().await.peers.contains_key(&aid));
        assert!(decision.is_err() && joining.is_err());
        assert!(!b.settings().await.allow_incoming);
        std::fs::rename(base.path().join("b-moved"), base.path().join("b"))?;
        let mut settings = b.settings().await;
        settings.device_name = Some("rename".into());
        b.configure(Some(settings)).await?;
        a.close().await;
        b.close().await;
        let (c, _) = PeerHub::new(base.path().join("b"))?;
        assert!(!c.authorized(&aid).await);
        c.close().await;
        Ok(())
    }
    #[tokio::test]
    async fn aborted_join_clears_pending() -> Result<()> {
        let base = tempfile::tempdir()?;
        let (a, b, join, _) = setup(base.path()).await?;
        let lock = a.inner.lock().await;
        assert!(lock.pending.is_some());
        join.abort();
        assert!(join.await.unwrap_err().is_cancelled());
        drop(lock);
        timeout(Duration::from_secs(2), async {
            while a.list().await["pending"].is_object() {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        assert!(a.inner.lock().await.join_cancel.is_none());
        a.close().await;
        b.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn remote_exec_authorization_is_isolated_from_allow_control_and_respects_routes()
    -> Result<()> {
        let base = tempfile::tempdir()?;
        let ws_dir_a = base.path().join("repo-a");
        let ws_dir_b = base.path().join("repo-b");
        std::fs::create_dir_all(&ws_dir_a)?;
        std::fs::create_dir_all(&ws_dir_b)?;
        let (hub, _rx) = PeerHub::new(base.path().join("hub"))?;
        let mut rev = hub.subscribe_settings().await;
        let remote_id = "b".repeat(64);
        let lan = RouteKind::LanDirect {
            addr: "127.0.0.1:4444".parse()?,
        };
        let relay = RouteKind::Relay {
            provider: "mink-relay".into(),
            endpoint: "wss://relay.example.com".into(),
            relay_id: Some("r_test".into()),
            relay_name: Some("Test".into()),
        };

        // Configure directly in-memory without binding sockets (works offline/sandboxed).
        {
            let mut g = hub.inner.lock().await;
            g.settings.enabled = true;
            g.settings.allow_incoming = true;
            g.settings.relay.allow_incoming = false;
            g.settings.shared_workspaces = vec![
                SharedWorkspace {
                    id: "ws_alpha".into(),
                    label: "Alpha".into(),
                    path: ws_dir_a.clone(),
                    read_only: false,
                    allow_shell: true,
                },
                SharedWorkspace {
                    id: "ws_beta".into(),
                    label: "Beta".into(),
                    path: ws_dir_b.clone(),
                    read_only: true,
                    allow_shell: true,
                },
            ];
            g.settings.peers.insert(
                remote_id.clone(),
                PeerRecord {
                    alias: "Cloud".into(),
                    allow_control: false,
                    allow_remote_exec: true,
                    allowed_share_ids: Some(vec!["ws_alpha".into(), "ws_beta".into()]),
                    allow_relay: true,
                    addr: None,
                    transport_hints: BTreeMap::new(),
                },
            );
            g.bump_settings_revision();
        }
        assert!(rev.has_changed()?);
        let _ = *rev.borrow_and_update();

        // Isolated from allow_control!
        assert!(!hub.authorized(&remote_id).await);
        assert!(hub.authorized_remote_exec(&remote_id, lan.clone()).await);
        assert!(hub.authorized_any(&remote_id, lan.clone()).await);
        // Relay incoming is false, so relay route must be denied.
        assert!(!hub.authorized_remote_exec(&remote_id, relay.clone()).await);
        assert!(
            hub.can_exec_share(&remote_id, "ws_alpha", relay.clone())
                .await
                .is_none()
        );

        // LAN share lookup returns canonical path and enforces read_only => !allow_shell.
        let alpha = hub
            .can_exec_share(&remote_id, "ws_alpha", lan.clone())
            .await
            .expect("alpha authorized");
        assert_eq!(alpha.path, std::fs::canonicalize(&ws_dir_a)?);
        assert!(!alpha.read_only && alpha.allow_shell);
        let beta = hub
            .can_exec_share(&remote_id, "ws_beta", lan.clone())
            .await
            .expect("beta authorized");
        assert!(beta.read_only && !beta.allow_shell);
        assert_eq!(
            hub.exec_workspaces_for(&remote_id, lan.clone()).await.len(),
            2
        );

        // Empty Some([]) explicitly denies all shares (must NOT mean "all").
        {
            let mut g = hub.inner.lock().await;
            g.settings
                .peers
                .get_mut(&remote_id)
                .unwrap()
                .allowed_share_ids = Some(Vec::new());
            g.settings.relay.allow_incoming = true;
            g.bump_settings_revision();
        }
        assert!(rev.has_changed()?);
        assert!(hub.authorized_remote_exec(&remote_id, relay.clone()).await);
        assert!(
            hub.can_exec_share(&remote_id, "ws_alpha", lan.clone())
                .await
                .is_none()
        );
        assert!(
            hub.exec_workspaces_for(&remote_id, lan.clone())
                .await
                .is_empty()
        );

        // Relay denied when peer.allow_relay == false.
        {
            let mut g = hub.inner.lock().await;
            let p = g.settings.peers.get_mut(&remote_id).unwrap();
            p.allowed_share_ids = None;
            p.allow_relay = false;
        }
        assert!(!hub.authorized_remote_exec(&remote_id, relay.clone()).await);
        assert!(
            hub.can_exec_share(&remote_id, "ws_alpha", lan.clone())
                .await
                .is_some()
        );

        hub.close().await;
        Ok(())
    }
}
