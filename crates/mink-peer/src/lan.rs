use crate::identity::{API, PAIR, PeerId, PeerIdentity};
use crate::transport::{
    BackendStatus, ChannelPurpose, DialError, DialRequest, DisconnectScope, DynPolicy,
    InboundChannel, InboundPacket, RouteKind, TransportBackend, VerifiedStream,
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;

pub const PAIRING_EKM_LABEL: &[u8] = b"EXPORTER-mink-pair-v1";

pub fn interfaces() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    #[cfg(test)]
    let test = [(Ipv4Addr::LOCALHOST, Ipv4Addr::new(255, 0, 0, 0))];
    #[cfg(not(test))]
    let test = [];
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) if !a.ip.is_loopback() && a.ip.is_private() => {
                Some((a.ip, a.netmask))
            }
            _ => None,
        })
        .chain(test)
        .collect()
}

pub fn check_lan_addr(local_ip: Option<Ipv4Addr>, a: SocketAddr) -> Result<()> {
    let ip = local_ip.context("no LAN")?;
    #[cfg(test)]
    if ip.is_loopback() && a.ip().is_loopback() {
        return Ok(());
    }
    let std::net::IpAddr::V4(other) = a.ip() else {
        anyhow::bail!("IPv4 required")
    };
    ensure!(
        a.port() != 0
            && !other.is_loopback()
            && !other.is_multicast()
            && !other.is_unspecified()
            && other != ip
            && interfaces().iter().any(|(local, mask)| *local == ip
                && (other.to_bits() ^ ip.to_bits()) & mask.to_bits() == 0
                && other.to_bits() | mask.to_bits() != u32::MAX),
        "invalid LAN address"
    );
    Ok(())
}

pub async fn bind_api_listener(addr: SocketAddr) -> Result<TcpListener> {
    match TcpListener::bind(addr).await {
        Ok(l) => Ok(l),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            match TcpListener::bind(addr).await {
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    Ok(TcpListener::bind((addr.ip(), 0)).await?)
                }
                other => Ok(other?),
            }
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Default)]
struct LanCache {
    enabled: bool,
    local_ip: Option<Ipv4Addr>,
    port: u16,
    allow_incoming: bool,
    discovery: bool,
    near: BTreeMap<PeerId, SocketAddr>,
    nearby: BTreeMap<PeerId, SocketAddr>,
}

struct LanRuntime {
    identity: Option<PeerIdentity>,
    policy: Option<DynPolicy>,
    inbound_tx: Option<mpsc::Sender<InboundPacket>>,
    api_stop: watch::Sender<()>,
    api_listener: Option<JoinHandle<()>>,
    discovery_stop: watch::Sender<()>,
    nearby_listener: Option<JoinHandle<()>>,
    mdns: Option<mdns_sd::ServiceDaemon>,
    invite_stop: watch::Sender<()>,
    invite_listener: Option<JoinHandle<()>>,
}

impl Default for LanRuntime {
    fn default() -> Self {
        Self {
            identity: None,
            policy: None,
            inbound_tx: None,
            api_stop: watch::channel(()).0,
            api_listener: None,
            discovery_stop: watch::channel(()).0,
            nearby_listener: None,
            mdns: None,
            invite_stop: watch::channel(()).0,
            invite_listener: None,
        }
    }
}

pub struct LanBackend {
    cache: StdMutex<LanCache>,
    rt: Mutex<LanRuntime>,
}

impl LanBackend {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cache: StdMutex::new(LanCache::default()),
            rt: Mutex::new(LanRuntime::default()),
        })
    }

    pub fn snapshot(&self) -> (BTreeMap<PeerId, SocketAddr>, BTreeMap<PeerId, SocketAddr>) {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        (g.near.clone(), g.nearby.clone())
    }

    pub fn near_addr(&self, peer_id: &str) -> Option<SocketAddr> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .near
            .get(peer_id)
            .copied()
    }

    pub fn nearby_addr(&self, peer_id: &str) -> Option<SocketAddr> {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .nearby
            .get(peer_id)
            .copied()
    }

    #[cfg(test)]
    pub(crate) fn insert_test_nearby(&self, id: PeerId, addr: SocketAddr) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .nearby
            .insert(id, addr);
    }

    #[cfg(test)]
    pub(crate) fn insert_test_near(&self, id: PeerId, addr: SocketAddr) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .near
            .insert(id, addr);
    }

    pub fn check_addr(&self, addr: SocketAddr) -> Result<()> {
        let ip = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_ip;
        check_lan_addr(ip, addr)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn sync_state(
        self: &Arc<Self>,
        identity: Option<PeerIdentity>,
        policy: DynPolicy,
        inbound_tx: mpsc::Sender<InboundPacket>,
        enabled: bool,
        ip: Option<Ipv4Addr>,
        port: u16,
        allow_incoming: bool,
        discovery: bool,
    ) -> Result<(Option<Ipv4Addr>, u16)> {
        let mut await_handles = Vec::new();
        {
            let mut rt = self.rt.lock().await;
            let (prev_enabled, prev_ip, prev_port, prev_incoming, prev_discovery) = {
                let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                (c.enabled, c.local_ip, c.port, c.allow_incoming, c.discovery)
            };
            rt.identity = identity.clone();
            rt.policy = Some(policy);
            rt.inbound_tx = Some(inbound_tx);

            if !enabled || identity.is_none() || ip.is_none() {
                if let Some(h) = self.stop_api_locked(&mut rt) {
                    await_handles.push(h);
                }
                if let Some(h) = self.stop_discovery_locked(&mut rt) {
                    await_handles.push(h);
                }
                if let Some(h) = self.stop_invite_locked(&mut rt) {
                    await_handles.push(h);
                }
                {
                    let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    c.enabled = false;
                    c.local_ip = ip;
                    c.port = port;
                    c.allow_incoming = false;
                    c.discovery = false;
                }
                drop(rt);
                for h in await_handles {
                    let _ = h.await;
                }
                return Ok((ip, port));
            }

            let chosen_ip = ip.expect("checked");
            let mut actual_port = port;
            let need_restart_api = !prev_enabled || prev_ip != Some(chosen_ip) || prev_port != port;
            if (need_restart_api || (prev_incoming && !allow_incoming))
                && let Some(h) = self.stop_api_locked(&mut rt)
            {
                await_handles.push(h);
            }
            if (need_restart_api || (prev_discovery && !discovery))
                && let Some(h) = self.stop_discovery_locked(&mut rt)
            {
                await_handles.push(h);
            }
            drop(rt);
            for h in await_handles {
                let _ = h.await;
            }

            if actual_port == 0 {
                actual_port = TcpListener::bind((chosen_ip, 0))
                    .await?
                    .local_addr()?
                    .port();
            }
            let api_listener = if allow_incoming && (need_restart_api || !prev_incoming) {
                let l = bind_api_listener((chosen_ip, actual_port).into()).await?;
                actual_port = l.local_addr()?.port();
                Some(l)
            } else {
                None
            };

            let mut rt = self.rt.lock().await;
            {
                let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                c.enabled = true;
                c.local_ip = Some(chosen_ip);
                c.port = actual_port;
                c.allow_incoming = allow_incoming;
                c.discovery = discovery;
            }
            if let Some(l) = api_listener {
                let stop = rt.api_stop.subscribe();
                rt.api_listener = Some(self.spawn_listener(l, stop, InboundChannel::Api));
            }
            if discovery && (need_restart_api || !prev_discovery || rt.mdns.is_none()) {
                self.start_discovery_locked(&mut rt, chosen_ip, actual_port, allow_incoming)
                    .await;
            }
            Ok((Some(chosen_ip), actual_port))
        }
    }

    pub async fn start_invite_listener(self: &Arc<Self>, ttl: Duration) -> Result<SocketAddr> {
        let old = {
            let mut rt = self.rt.lock().await;
            self.stop_invite_locked(&mut rt)
        };
        if let Some(h) = old {
            let _ = h.await;
        }
        let local_ip = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_ip
            .context("select LAN interface")?;
        let listener = TcpListener::bind((local_ip, 0)).await?;
        let addr = listener.local_addr()?;
        let mut rt = self.rt.lock().await;
        let stop = rt.invite_stop.subscribe();
        let cancel_tx = rt.invite_stop.clone();
        rt.invite_listener = Some(self.spawn_listener(listener, stop, InboundChannel::Invite));
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            cancel_tx.send_replace(());
        });
        Ok(addr)
    }

    pub async fn stop_invite_listener(&self) {
        let old = {
            let mut rt = self.rt.lock().await;
            self.stop_invite_locked(&mut rt)
        };
        if let Some(h) = old {
            let _ = h.await;
        }
    }

    #[cfg(test)]
    pub(crate) async fn attach_test_nearby_listener(self: &Arc<Self>, listener: TcpListener) {
        let mut rt = self.rt.lock().await;
        let stop = rt.discovery_stop.subscribe();
        rt.nearby_listener = Some(self.spawn_listener(listener, stop, InboundChannel::Nearby));
    }

    fn stop_api_locked(&self, rt: &mut LanRuntime) -> Option<JoinHandle<()>> {
        rt.api_stop.send_replace(());
        rt.api_stop = watch::channel(()).0;
        rt.api_listener.take()
    }

    fn stop_invite_locked(&self, rt: &mut LanRuntime) -> Option<JoinHandle<()>> {
        rt.invite_stop.send_replace(());
        rt.invite_stop = watch::channel(()).0;
        rt.invite_listener.take()
    }

    fn stop_discovery_locked(&self, rt: &mut LanRuntime) -> Option<JoinHandle<()>> {
        rt.discovery_stop.send_replace(());
        rt.discovery_stop = watch::channel(()).0;
        {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            c.near.clear();
            c.nearby.clear();
        }
        if let Some(m) = rt.mdns.take() {
            let _ = m.shutdown();
        }
        rt.nearby_listener.take()
    }

    async fn start_discovery_locked(
        self: &Arc<Self>,
        rt: &mut LanRuntime,
        ip: Ipv4Addr,
        api_port: u16,
        allow_incoming: bool,
    ) {
        use mdns_sd::*;
        const TY: &str = "_mink._tcp.local.";
        let Some(identity) = rt.identity.clone() else {
            return;
        };
        let Ok(listener) = TcpListener::bind((ip, 0)).await else {
            return;
        };
        let Ok(addr) = listener.local_addr() else {
            return;
        };
        let Ok(m) = ServiceDaemon::new() else {
            return;
        };
        let id = identity.id.clone();
        let port_str = addr.port().to_string();
        if let Ok(info) = ServiceInfo::new(
            TY,
            &id[..16],
            &format!("{}.local.", &id[..16]),
            std::net::IpAddr::V4(ip),
            api_port,
            &[
                ("id", id.as_str()),
                ("pair", port_str.as_str()),
                ("api", if allow_incoming { "1" } else { "0" }),
            ][..],
        ) {
            let _ = m.register(info);
        }
        let stop = rt.discovery_stop.subscribe();
        rt.nearby_listener = Some(self.spawn_listener(listener, stop, InboundChannel::Nearby));
        if let Ok(rx) = m.browse(TY) {
            let backend = self.clone();
            let mut end = rt.discovery_stop.subscribe();
            let self_id = id;
            tokio::spawn(async move {
                loop {
                    let event = tokio::select! {
                        _ = end.changed() => break,
                        event = rx.recv_async() => event,
                    };
                    let Ok(event) = event else { break };
                    if end.has_changed().unwrap_or(true) {
                        break;
                    }
                    let mut c = backend.cache.lock().unwrap_or_else(|e| e.into_inner());
                    match event {
                        ServiceEvent::ServiceRemoved(_, name) => {
                            let prefix = name.split('.').next().unwrap_or("");
                            if prefix.len() == 16 && prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
                                c.near.retain(|peer, _| !peer.starts_with(prefix));
                                c.nearby.retain(|peer, _| !peer.starts_with(prefix));
                            }
                        }
                        ServiceEvent::ServiceResolved(info) => {
                            let Some(peer_id) = info.get_property_val_str("id") else {
                                continue;
                            };
                            if peer_id.len() != 64
                                || !peer_id.bytes().all(|b| b.is_ascii_hexdigit())
                                || peer_id == self_id
                            {
                                continue;
                            }
                            for resolved_ip in info.get_addresses_v4() {
                                let mut a: SocketAddr = (resolved_ip, info.get_port()).into();
                                if check_lan_addr(c.local_ip, a).is_err() {
                                    continue;
                                }
                                if info.get_property_val_str("api") != Some("0")
                                    && (c.near.len() < 64 || c.near.contains_key(peer_id))
                                {
                                    c.near.insert(peer_id.into(), a);
                                }
                                if let Some(pair_port) = info
                                    .get_property_val_str("pair")
                                    .and_then(|s| s.parse::<u16>().ok())
                                    && pair_port != 0
                                    && (c.nearby.len() < 64 || c.nearby.contains_key(peer_id))
                                {
                                    a.set_port(pair_port);
                                    c.nearby.insert(peer_id.into(), a);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            });
        }
        rt.mdns = Some(m);
    }

    fn spawn_listener(
        self: &Arc<Self>,
        l: TcpListener,
        mut end: watch::Receiver<()>,
        channel: InboundChannel,
    ) -> JoinHandle<()> {
        let backend = self.clone();
        tokio::spawn(async move {
            let slots = Arc::new(tokio::sync::Semaphore::new(8));
            loop {
                let accepted = tokio::select! {
                    _ = end.changed() => break,
                    result = l.accept() => result,
                };
                let Ok((stream, addr)) = accepted else {
                    break;
                };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let mut stop = end.clone();
                let b = backend.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _ = stop.changed() => {},
                        _ = b.handle_accept(stream, addr, channel) => {},
                    }
                    drop(permit);
                });
            }
        })
    }

    async fn handle_accept(&self, stream: TcpStream, addr: SocketAddr, channel: InboundChannel) {
        let _ = stream.set_nodelay(true);
        let (identity, policy, inbound_tx, local_ip) = {
            let rt = self.rt.lock().await;
            let local_ip = self
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .local_ip;
            if check_lan_addr(local_ip, addr).is_err() {
                return;
            }
            let (Some(id), Some(pol), Some(tx)) = (
                rt.identity.clone(),
                rt.policy.clone(),
                rt.inbound_tx.clone(),
            ) else {
                return;
            };
            (id, pol, tx, local_ip)
        };
        let _ = local_ip;
        let allowed = (channel == InboundChannel::Api).then(|| policy.paired_ids());
        let alpn = if channel == InboundChannel::Api {
            API
        } else {
            PAIR
        };
        let Ok((remote_id, tls)) = identity
            .server_handshake(stream, allowed, alpn, Duration::from_secs(5))
            .await
        else {
            return;
        };
        let pairing_ekm = if channel == InboundChannel::Api {
            None
        } else {
            let Ok(ekm) = PeerIdentity::export_keying_material(&tls, PAIRING_EKM_LABEL, None)
            else {
                return;
            };
            Some(ekm)
        };
        let purpose = if channel == InboundChannel::Api {
            ChannelPurpose::Api
        } else {
            ChannelPurpose::Pair
        };
        let pkt = InboundPacket {
            channel,
            stream: VerifiedStream {
                remote_id,
                purpose,
                route: RouteKind::LanDirect { addr },
                pairing_ekm,
                io: Box::new(tls),
            },
        };
        let _ = inbound_tx.try_send(pkt);
    }
}

#[async_trait]
impl TransportBackend for LanBackend {
    fn kind(&self) -> &'static str {
        "lan"
    }

    fn status(&self) -> BackendStatus {
        let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        BackendStatus {
            kind: "lan".into(),
            enabled: c.enabled,
            connected: c.enabled && c.local_ip.is_some(),
            detail: c.local_ip.map(|ip| format!("{ip}:{}", c.port)),
        }
    }

    async fn open_stream(&self, req: &DialRequest) -> Result<VerifiedStream, DialError> {
        let (identity, local_ip, near_hint, enabled) = {
            let rt = self.rt.lock().await;
            let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            let near_hint = match req.purpose {
                ChannelPurpose::Api => c.near.get(&req.peer_id).copied(),
                ChannelPurpose::Pair => c.nearby.get(&req.peer_id).copied(),
            };
            (rt.identity.clone(), c.local_ip, near_hint, c.enabled)
        };
        if !enabled {
            return Err(DialError::Unreachable("LAN 传输未启用".into()));
        }
        let identity = identity.ok_or_else(|| DialError::Unreachable("身份未初始化".into()))?;
        let mut raw = Vec::with_capacity(req.lan_hints.len() + 1);
        if let Some(hint) = near_hint {
            raw.push(hint);
        }
        for h in &req.lan_hints {
            if !raw.contains(h) {
                raw.push(*h);
            }
        }
        let mut candidates = Vec::with_capacity(raw.len());
        for addr in raw {
            if check_lan_addr(local_ip, addr).is_ok() {
                candidates.push(addr);
            }
        }
        if candidates.is_empty() {
            return Err(DialError::Unreachable("无有效局域网候选地址".into()));
        }
        let alpn = match req.purpose {
            ChannelPurpose::Api => API,
            ChannelPurpose::Pair => PAIR,
        };
        let connect_timeout = req.timeout.min(Duration::from_secs(5));
        let mut last_err = None;
        for addr in candidates {
            let tcp = match tokio::time::timeout(connect_timeout, TcpStream::connect(addr)).await {
                Ok(Ok(s)) => {
                    let _ = s.set_nodelay(true);
                    s
                }
                Ok(Err(e)) => {
                    last_err = Some(DialError::Unreachable(e.to_string()));
                    continue;
                }
                Err(_) => {
                    last_err = Some(DialError::Unreachable("LAN 连接超时".into()));
                    continue;
                }
            };
            let (remote_id, tls) = identity
                .client_handshake(tcp, &req.peer_id, alpn, Duration::from_secs(5))
                .await?;
            let pairing_ekm = if req.purpose == ChannelPurpose::Pair {
                let ekm = PeerIdentity::export_keying_material(&tls, PAIRING_EKM_LABEL, None)
                    .map_err(|e| DialError::Protocol(e.to_string()))?;
                Some(ekm)
            } else {
                None
            };
            return Ok(VerifiedStream {
                remote_id,
                purpose: req.purpose,
                route: RouteKind::LanDirect { addr },
                pairing_ekm,
                io: Box::new(tls),
            });
        }
        Err(last_err.unwrap_or_else(|| DialError::Unreachable("LAN 目标不可达".into())))
    }

    async fn disconnect_peer(&self, _peer_id: &str, scope: DisconnectScope) {
        if matches!(scope, DisconnectScope::All) {
            // PeerHub owns the watch::Sender channels for active streams.
        }
    }

    async fn on_network_changed(&self) {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        c.near.clear();
        c.nearby.clear();
    }

    async fn shutdown(&self) {
        let handles = {
            let mut rt = self.rt.lock().await;
            let mut h = Vec::new();
            if let Some(x) = self.stop_api_locked(&mut rt) {
                h.push(x);
            }
            if let Some(x) = self.stop_discovery_locked(&mut rt) {
                h.push(x);
            }
            if let Some(x) = self.stop_invite_locked(&mut rt) {
                h.push(x);
            }
            rt.identity = None;
            rt.policy = None;
            rt.inbound_tx = None;
            h
        };
        {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            c.enabled = false;
            c.allow_incoming = false;
            c.discovery = false;
        }
        for h in handles {
            let _ = h.await;
        }
    }
}
