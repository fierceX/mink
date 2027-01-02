use crate::identity::{API, PAIR, PeerId, PeerIdentity};
use crate::store::sanitize_alias;
use crate::transport::{
    BackendStatus, ChannelPurpose, DialError, DialRequest, DisconnectScope, DynPolicy,
    InboundChannel, InboundPacket, RouteKind, TransportBackend, VerifiedStream,
};
use anyhow::{Result, bail, ensure};
use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Notify, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

pub const PAIRING_EKM_LABEL: &[u8] = b"EXPORTER-mink-pair-v1";

const MAX_PEERS_CACHED: usize = 64;
const MAX_ADDRS_PER_PEER: usize = 8;
const MAX_DIAL_CANDIDATES: usize = 6;
const LEARNED_HINT_TTL: Duration = Duration::from_secs(60);
const FAILED_ADDR_COOLDOWN: Duration = Duration::from_secs(45);
const FAILED_CACHE_TTL: Duration = Duration::from_secs(90);
const MAX_FAILED_CACHE_ENTRIES: usize = 256;
const IFACE_POLL_INTERVAL: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LanInterface {
    pub priority: u8,
    pub ip: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub name: String,
}

fn is_excluded_iface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower == "lo"
        || lower
            .strip_prefix("lo")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    {
        return true;
    }
    if lower.starts_with("docker")
        || lower.starts_with("veth")
        || lower.starts_with("cni")
        || lower.starts_with("flannel")
        || lower.starts_with("podman")
        || lower.starts_with("virbr")
        || lower.starts_with("awdl")
        || lower.starts_with("llw")
    {
        return true;
    }
    lower
        .strip_prefix("br-")
        .is_some_and(|rest| rest.len() == 12 && rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn iface_priority(name: &str) -> u8 {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("en")
        || lower.starts_with("wl")
        || lower.starts_with("eth")
        || lower.starts_with("em")
        || lower.starts_with("wi-fi")
        || lower.starts_with("ethernet")
    {
        1
    } else if lower.starts_with("utun")
        || lower.starts_with("tun")
        || lower.starts_with("tap")
        || lower.starts_with("vmnet")
        || lower.starts_with("vboxnet")
        || lower.starts_with("vnic")
        || lower.starts_with("tailscale")
        || lower.starts_with("wg")
        || lower.starts_with("vethernet")
    {
        3
    } else {
        2
    }
}

pub(crate) fn classify_interfaces(
    raw: impl IntoIterator<Item = (String, Ipv4Addr, Ipv4Addr)>,
) -> Vec<LanInterface> {
    let mut list: Vec<LanInterface> = raw
        .into_iter()
        .filter(|(name, ip, _)| {
            !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !ip.is_unspecified()
                && ip.is_private()
                && !is_excluded_iface(name)
        })
        .map(|(name, ip, netmask)| LanInterface {
            priority: iface_priority(&name),
            ip,
            netmask,
            name,
        })
        .collect();
    list.sort();
    let mut seen = BTreeSet::new();
    list.retain(|item| seen.insert(item.ip));
    list
}

pub fn lan_interfaces() -> Vec<LanInterface> {
    let raw = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => Some((i.name, a.ip, a.netmask)),
            _ => None,
        });
    #[cfg_attr(not(test), allow(unused_mut))]
    let mut list = classify_interfaces(raw);
    #[cfg(test)]
    if !list.iter().any(|i| i.ip.is_loopback()) {
        list.push(LanInterface {
            priority: 9,
            ip: Ipv4Addr::LOCALHOST,
            netmask: Ipv4Addr::new(255, 0, 0, 0),
            name: "lo".into(),
        });
    }
    list
}

pub fn interfaces() -> Vec<(Ipv4Addr, Ipv4Addr)> {
    lan_interfaces()
        .into_iter()
        .map(|i| (i.ip, i.netmask))
        .collect()
}

fn is_same_subnet(iface: &LanInterface, other: Ipv4Addr) -> bool {
    !iface.ip.is_loopback()
        && (other.to_bits() ^ iface.ip.to_bits()) & iface.netmask.to_bits() == 0
        && (other.to_bits() | iface.netmask.to_bits()) != u32::MAX
}

fn is_valid_private_v4(ip: Ipv4Addr) -> bool {
    !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_unspecified()
        && !ip.is_broadcast()
        && ip.is_private()
}

#[cfg(test)]
fn allows_test_loopback(
    ifaces: &[LanInterface],
    pinned_ip: Option<Ipv4Addr>,
    other: Ipv4Addr,
) -> bool {
    other.is_loopback()
        && (pinned_ip == Some(Ipv4Addr::LOCALHOST)
            || (pinned_ip.is_none() && ifaces.iter().any(|i| i.ip.is_loopback())))
}

#[cfg(not(test))]
fn allows_test_loopback(
    _ifaces: &[LanInterface],
    _pinned_ip: Option<Ipv4Addr>,
    _other: Ipv4Addr,
) -> bool {
    false
}

/// Validates a same-subnet address for mDNS discovery and `Nearby` pairing.
pub fn check_mdns_addr(
    ifaces: &[LanInterface],
    pinned_ip: Option<Ipv4Addr>,
    a: SocketAddr,
) -> Result<()> {
    ensure!(a.port() != 0, "invalid LAN address");
    let IpAddr::V4(other) = a.ip() else {
        bail!("IPv4 required");
    };
    if allows_test_loopback(ifaces, pinned_ip, other) {
        return Ok(());
    }
    ensure!(is_valid_private_v4(other), "invalid LAN address");
    ensure!(!ifaces.iter().any(|i| i.ip == other), "invalid LAN address");
    let subnet_ok = match pinned_ip {
        Some(pin) => ifaces
            .iter()
            .any(|i| i.ip == pin && is_same_subnet(i, other)),
        None => ifaces.iter().any(|i| is_same_subnet(i, other)),
    };
    ensure!(subnet_ok, "invalid LAN address");
    Ok(())
}

/// Validates an RFC1918 LAN Direct address (`Api` / `Invite` / `mink-pair-v2`).
///
/// Cross-subnet RFC1918 private addresses are permitted as long as at least one
/// local LAN interface is present, while public/WAN, loopback (outside tests),
/// link-local, multicast, broadcast, unspecified, and own local IPs are blocked.
pub fn check_direct_lan_addr(
    ifaces: &[LanInterface],
    pinned_ip: Option<Ipv4Addr>,
    a: SocketAddr,
) -> Result<()> {
    ensure!(a.port() != 0, "invalid LAN address");
    let IpAddr::V4(other) = a.ip() else {
        bail!("IPv4 required");
    };
    if allows_test_loopback(ifaces, pinned_ip, other) {
        return Ok(());
    }
    let has_local_lan = match pinned_ip {
        Some(pin) => ifaces.iter().any(|i| i.ip == pin && !i.ip.is_loopback()),
        None => ifaces.iter().any(|i| !i.ip.is_loopback()),
    };
    ensure!(has_local_lan, "no LAN");
    ensure!(is_valid_private_v4(other), "invalid LAN address");
    ensure!(!ifaces.iter().any(|i| i.ip == other), "invalid LAN address");
    let is_local_broadcast = ifaces.iter().any(|i| {
        !i.ip.is_loopback()
            && (other.to_bits() ^ i.ip.to_bits()) & i.netmask.to_bits() == 0
            && (other.to_bits() | i.netmask.to_bits()) == u32::MAX
    });
    ensure!(!is_local_broadcast, "invalid LAN address");
    Ok(())
}

pub fn check_lan_addr(local_ip: Option<Ipv4Addr>, a: SocketAddr) -> Result<()> {
    check_direct_lan_addr(&lan_interfaces(), local_ip, a)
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

fn subnet_rank(ifaces: &[LanInterface], addr: SocketAddr) -> (u8, u8) {
    let IpAddr::V4(ip) = addr.ip() else {
        return (2, 9);
    };
    if ip.is_loopback() {
        return (0, 9);
    }
    if let Some(best) = ifaces
        .iter()
        .filter(|i| is_same_subnet(i, ip))
        .min_by_key(|i| i.priority)
    {
        (0, best.priority)
    } else {
        (1, 9)
    }
}

fn push_ranked_addr(list: &mut Vec<SocketAddr>, addr: SocketAddr, ifaces: &[LanInterface]) {
    if !list.contains(&addr) {
        list.push(addr);
    }
    list.sort_by_key(|a| subnet_rank(ifaces, *a));
    if list.len() > MAX_ADDRS_PER_PEER {
        list.truncate(MAX_ADDRS_PER_PEER);
    }
}

fn iface_signature(ifaces: &[LanInterface]) -> Vec<(Ipv4Addr, Ipv4Addr)> {
    ifaces
        .iter()
        .filter(|i| !i.ip.is_loopback())
        .map(|i| (i.ip, i.netmask))
        .collect()
}

fn non_loopback_ips(ifaces: &[LanInterface], pinned_ip: Option<Ipv4Addr>) -> Vec<IpAddr> {
    match pinned_ip {
        Some(pin) => {
            if pin.is_loopback() {
                Vec::new()
            } else {
                vec![IpAddr::V4(pin)]
            }
        }
        None => ifaces
            .iter()
            .filter(|i| !i.ip.is_loopback())
            .map(|i| IpAddr::V4(i.ip))
            .collect(),
    }
}

#[derive(Default)]
struct LanCache {
    enabled: bool,
    pinned_ip: Option<Ipv4Addr>,
    local_ifaces: Vec<LanInterface>,
    port: u16,
    nearby_port: u16,
    allow_incoming: bool,
    has_peers: bool,
    discovery: bool,
    device_name: Option<String>,
    near: BTreeMap<PeerId, Vec<SocketAddr>>,
    nearby: BTreeMap<PeerId, Vec<SocketAddr>>,
    nearby_names: BTreeMap<PeerId, String>,
    learned_hints: BTreeMap<PeerId, (Vec<SocketAddr>, Instant)>,
    last_good: BTreeMap<PeerId, SocketAddr>,
    failed_addrs: HashMap<(PeerId, SocketAddr), Instant>,
}

impl LanCache {
    fn clear_peer_failures(&mut self, peer_id: &str, addr: Option<SocketAddr>) {
        match addr {
            Some(a) => {
                self.failed_addrs.remove(&(peer_id.to_owned(), a));
            }
            None => {
                self.failed_addrs.retain(|(p, _), _| p != peer_id);
            }
        }
    }

    fn record_failure(&mut self, peer_id: &str, addr: SocketAddr, now: Instant) {
        self.failed_addrs
            .retain(|_, ts| now.duration_since(*ts) <= FAILED_CACHE_TTL);
        if self.failed_addrs.len() >= MAX_FAILED_CACHE_ENTRIES {
            self.failed_addrs.clear();
        }
        self.failed_addrs.insert((peer_id.to_owned(), addr), now);
    }

    fn is_in_cooldown(&self, peer_id: &str, addr: SocketAddr, now: Instant) -> bool {
        self.failed_addrs
            .get(&(peer_id.to_owned(), addr))
            .is_some_and(|ts| now.duration_since(*ts) < FAILED_ADDR_COOLDOWN)
    }

    fn valid_top_addr(&self, list: &[SocketAddr]) -> Option<SocketAddr> {
        list.iter()
            .copied()
            .find(|a| check_mdns_addr(&self.local_ifaces, self.pinned_ip, *a).is_ok())
    }
}

struct LanRuntime {
    identity: Option<PeerIdentity>,
    policy: Option<DynPolicy>,
    inbound_tx: Option<mpsc::Sender<InboundPacket>>,
    api_stop: watch::Sender<()>,
    api_listener: Option<JoinHandle<()>>,
    nearby_stop: watch::Sender<()>,
    nearby_listener: Option<JoinHandle<()>>,
    mdns_stop: watch::Sender<()>,
    mdns: Option<mdns_sd::ServiceDaemon>,
    watcher_stop: watch::Sender<()>,
    watcher: Option<JoinHandle<()>>,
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
            nearby_stop: watch::channel(()).0,
            nearby_listener: None,
            mdns_stop: watch::channel(()).0,
            mdns: None,
            watcher_stop: watch::channel(()).0,
            watcher: None,
            invite_stop: watch::channel(()).0,
            invite_listener: None,
        }
    }
}

pub struct LanBackend {
    cache: StdMutex<LanCache>,
    rt: Mutex<LanRuntime>,
    network_notify: Arc<Notify>,
}

impl LanBackend {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            cache: StdMutex::new(LanCache::default()),
            rt: Mutex::new(LanRuntime::default()),
            network_notify: Arc::new(Notify::new()),
        })
    }

    pub fn snapshot(&self) -> (BTreeMap<PeerId, SocketAddr>, BTreeMap<PeerId, SocketAddr>) {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let near = g
            .near
            .iter()
            .filter_map(|(id, addrs)| g.valid_top_addr(addrs).map(|a| (id.clone(), a)))
            .collect();
        let nearby = g
            .nearby
            .iter()
            .filter_map(|(id, addrs)| g.valid_top_addr(addrs).map(|a| (id.clone(), a)))
            .collect();
        (near, nearby)
    }

    pub fn near_addrs(&self, peer_id: &str) -> Vec<SocketAddr> {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        g.near.get(peer_id).cloned().unwrap_or_default()
    }

    pub fn nearby_addrs(&self, peer_id: &str) -> Vec<SocketAddr> {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        g.nearby.get(peer_id).cloned().unwrap_or_default()
    }

    pub fn near_addr(&self, peer_id: &str) -> Option<SocketAddr> {
        self.near_addrs(peer_id).into_iter().next()
    }

    pub fn nearby_addr(&self, peer_id: &str) -> Option<SocketAddr> {
        self.nearby_addrs(peer_id).into_iter().next()
    }

    pub fn set_device_name(&self, name: Option<String>) {
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        g.device_name = name.as_deref().and_then(sanitize_alias);
    }

    pub fn nearby_names_snapshot(&self) -> BTreeMap<PeerId, String> {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        g.nearby_names.clone()
    }

    pub fn nearby_name(&self, peer_id: &str) -> Option<String> {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        g.nearby_names.get(peer_id).cloned()
    }

    pub fn local_api_addrs(&self) -> Vec<SocketAddr> {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if !g.enabled || !g.allow_incoming || g.port == 0 {
            return Vec::new();
        }
        Self::addrs_for_port(&g.local_ifaces, g.pinned_ip, g.port)
    }

    pub fn local_invite_addrs(&self, invite_port: u16) -> Vec<SocketAddr> {
        if invite_port == 0 {
            return Vec::new();
        }
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let ifaces = if g.local_ifaces.is_empty() {
            lan_interfaces()
        } else {
            g.local_ifaces.clone()
        };
        Self::addrs_for_port(&ifaces, g.pinned_ip, invite_port)
    }

    fn addrs_for_port(
        ifaces: &[LanInterface],
        pinned_ip: Option<Ipv4Addr>,
        port: u16,
    ) -> Vec<SocketAddr> {
        let mut out = Vec::new();
        match pinned_ip {
            Some(pin) => {
                if ifaces.iter().any(|i| i.ip == pin) {
                    out.push(SocketAddr::new(IpAddr::V4(pin), port));
                }
            }
            None => {
                for iface in ifaces {
                    if !iface.ip.is_loopback() {
                        out.push(SocketAddr::new(IpAddr::V4(iface.ip), port));
                        if out.len() >= MAX_DIAL_CANDIDATES {
                            break;
                        }
                    }
                }
            }
        }
        out
    }

    pub fn record_learned_hints(&self, peer_id: &str, addrs: Vec<SocketAddr>) {
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let ifaces = if g.local_ifaces.is_empty() {
            lan_interfaces()
        } else {
            g.local_ifaces.clone()
        };
        let pinned_ip = g.pinned_ip;
        let mut valid = Vec::new();
        for addr in addrs {
            if check_direct_lan_addr(&ifaces, pinned_ip, addr).is_ok() {
                push_ranked_addr(&mut valid, addr, &ifaces);
            }
        }
        if valid.is_empty() {
            return;
        }
        let now = Instant::now();
        let prev_addrs: Vec<SocketAddr> = g
            .learned_hints
            .get(peer_id)
            .filter(|(_, ts)| now.duration_since(*ts) <= LEARNED_HINT_TTL)
            .map(|(addrs, _)| addrs.clone())
            .unwrap_or_default();
        // Only clear failure cooldown for genuinely new addresses; repeated
        // `/status` polls reporting the same unreachable LAN IP must not reset
        // cooldown and trigger another 1.2s LAN stall on every request.
        for &a in &valid {
            if !prev_addrs.contains(&a) {
                g.clear_peer_failures(peer_id, Some(a));
            }
        }
        g.learned_hints.insert(peer_id.to_owned(), (valid, now));
    }

    #[cfg(test)]
    pub(crate) fn insert_test_nearby(&self, id: PeerId, addr: SocketAddr) {
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let ifaces = g.local_ifaces.clone();
        let entry = g.nearby.entry(id).or_default();
        push_ranked_addr(entry, addr, &ifaces);
    }

    #[cfg(test)]
    pub(crate) fn insert_test_near(&self, id: PeerId, addr: SocketAddr) {
        let mut g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let ifaces = g.local_ifaces.clone();
        let entry = g.near.entry(id).or_default();
        push_ranked_addr(entry, addr, &ifaces);
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn insert_test_failure(&self, id: PeerId, addr: SocketAddr, at: Instant) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .failed_addrs
            .insert((id, addr), at);
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn clear_test_ifaces(&self) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_ifaces
            .clear();
    }

    #[cfg(test)]
    pub(crate) fn has_peers_cached(&self) -> bool {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .has_peers
    }

    pub fn check_direct_addr(&self, addr: SocketAddr) -> Result<()> {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let ifaces = if g.local_ifaces.is_empty() {
            lan_interfaces()
        } else {
            g.local_ifaces.clone()
        };
        check_direct_lan_addr(&ifaces, g.pinned_ip, addr)
    }

    pub fn check_nearby_addr(&self, addr: SocketAddr) -> Result<()> {
        let g = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let ifaces = if g.local_ifaces.is_empty() {
            lan_interfaces()
        } else {
            g.local_ifaces.clone()
        };
        check_mdns_addr(&ifaces, g.pinned_ip, addr)
    }

    pub fn check_addr(&self, addr: SocketAddr) -> Result<()> {
        self.check_direct_addr(addr)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn sync_state(
        self: &Arc<Self>,
        identity: Option<PeerIdentity>,
        policy: DynPolicy,
        inbound_tx: mpsc::Sender<InboundPacket>,
        enabled: bool,
        pinned_ip: Option<Ipv4Addr>,
        port: u16,
        allow_incoming: bool,
        discovery: bool,
        has_peers: bool,
    ) -> Result<(Option<Ipv4Addr>, u16)> {
        let current_ifaces = lan_interfaces();
        let mut await_handles = Vec::new();
        {
            let mut rt = self.rt.lock().await;
            let (
                prev_enabled,
                prev_pinned,
                prev_port,
                prev_incoming,
                prev_discovery,
                prev_has_peers,
            ) = {
                let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                (
                    c.enabled,
                    c.pinned_ip,
                    c.port,
                    c.allow_incoming,
                    c.discovery,
                    c.has_peers,
                )
            };
            rt.identity = identity.clone();
            rt.policy = Some(policy);
            rt.inbound_tx = Some(inbound_tx);

            if !enabled || identity.is_none() {
                if let Some(h) = self.stop_api_locked(&mut rt) {
                    await_handles.push(h);
                }
                if let Some(h) = self.stop_nearby_locked(&mut rt) {
                    await_handles.push(h);
                }
                if let Some(h) = self.stop_mdns_locked(&mut rt, true) {
                    await_handles.push(h);
                }
                if let Some(h) = self.stop_watcher_locked(&mut rt) {
                    await_handles.push(h);
                }
                if let Some(h) = self.stop_invite_locked(&mut rt) {
                    await_handles.push(h);
                }
                {
                    let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                    c.enabled = false;
                    c.pinned_ip = pinned_ip;
                    c.local_ifaces = current_ifaces;
                    c.port = port;
                    c.nearby_port = 0;
                    c.allow_incoming = false;
                    c.has_peers = has_peers;
                    c.discovery = false;
                    c.failed_addrs.clear();
                }
                drop(rt);
                for h in await_handles {
                    let _ = h.await;
                }
                return Ok((pinned_ip, port));
            }

            let bind_ip = pinned_ip.unwrap_or(Ipv4Addr::UNSPECIFIED);
            let need_restart_api = !prev_enabled
                || prev_pinned != pinned_ip
                || prev_port != port
                || prev_incoming != allow_incoming;
            if need_restart_api && let Some(h) = self.stop_api_locked(&mut rt) {
                await_handles.push(h);
            }

            let need_restart_nearby =
                !prev_enabled || prev_pinned != pinned_ip || prev_discovery != discovery;
            if need_restart_nearby && let Some(h) = self.stop_nearby_locked(&mut rt) {
                await_handles.push(h);
            }

            let want_mdns_browse = has_peers || discovery;
            let want_mdns_advertise = (allow_incoming && has_peers) || discovery;
            let want_mdns = want_mdns_browse || want_mdns_advertise;
            let mdns_cfg_changed = need_restart_api
                || need_restart_nearby
                || prev_has_peers != has_peers
                || (want_mdns && rt.mdns.is_none())
                || (!want_mdns && rt.mdns.is_some());
            if mdns_cfg_changed && let Some(h) = self.stop_mdns_locked(&mut rt, !want_mdns) {
                await_handles.push(h);
            }
            drop(rt);
            for h in await_handles {
                let _ = h.await;
            }

            let mut actual_port = port;
            let api_listener =
                if allow_incoming && (need_restart_api || rt_needs_api(&self.rt).await) {
                    let l = bind_api_listener((bind_ip, actual_port).into()).await?;
                    actual_port = l.local_addr()?.port();
                    Some(l)
                } else {
                    None
                };

            let (nearby_listener, nearby_port) = if discovery && need_restart_nearby {
                let l = TcpListener::bind((bind_ip, 0)).await?;
                let p = l.local_addr()?.port();
                (Some(l), p)
            } else if discovery {
                let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                (None, c.nearby_port)
            } else {
                (None, 0)
            };

            let mut rt = self.rt.lock().await;
            {
                let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                c.enabled = true;
                c.pinned_ip = pinned_ip;
                c.local_ifaces = current_ifaces.clone();
                c.port = actual_port;
                c.nearby_port = nearby_port;
                c.allow_incoming = allow_incoming;
                c.has_peers = has_peers;
                c.discovery = discovery;
                if prev_pinned != pinned_ip {
                    c.failed_addrs.clear();
                    c.last_good.clear();
                    c.learned_hints.clear();
                }
            }
            if let Some(l) = api_listener {
                let stop = rt.api_stop.subscribe();
                rt.api_listener = Some(self.spawn_listener(l, stop, InboundChannel::Api));
            }
            if let Some(l) = nearby_listener {
                let stop = rt.nearby_stop.subscribe();
                rt.nearby_listener = Some(self.spawn_listener(l, stop, InboundChannel::Nearby));
            }
            if mdns_cfg_changed && want_mdns {
                self.start_mdns_locked(
                    &mut rt,
                    &current_ifaces,
                    pinned_ip,
                    actual_port,
                    nearby_port,
                    allow_incoming,
                    discovery,
                    has_peers,
                );
            }
            if rt.watcher.is_none() {
                let stop = rt.watcher_stop.subscribe();
                rt.watcher = Some(self.spawn_interface_watcher(stop));
            }
            Ok((pinned_ip, actual_port))
        }
    }

    pub async fn start_invite_listener(
        self: &Arc<Self>,
        ttl: Duration,
    ) -> Result<(u16, Vec<SocketAddr>)> {
        let old = {
            let mut rt = self.rt.lock().await;
            self.stop_invite_locked(&mut rt)
        };
        if let Some(h) = old {
            let _ = h.await;
        }
        let pinned_ip = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pinned_ip;
        let bind_ip = pinned_ip.unwrap_or(Ipv4Addr::UNSPECIFIED);
        let listener = TcpListener::bind((bind_ip, 0)).await?;
        let port = listener.local_addr()?.port();
        let addrs = self.local_invite_addrs(port);
        if addrs.is_empty() {
            anyhow::bail!("无可用局域网接口");
        }
        let mut rt = self.rt.lock().await;
        let stop = rt.invite_stop.subscribe();
        let cancel_tx = rt.invite_stop.clone();
        rt.invite_listener = Some(self.spawn_listener(listener, stop, InboundChannel::Invite));
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            cancel_tx.send_replace(());
        });
        Ok((port, addrs))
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
        let stop = rt.nearby_stop.subscribe();
        rt.nearby_listener = Some(self.spawn_listener(listener, stop, InboundChannel::Nearby));
    }

    #[cfg(test)]
    pub(crate) async fn has_active_invite_listener(&self) -> bool {
        let rt = self.rt.lock().await;
        rt.invite_listener.is_some()
    }

    fn stop_api_locked(&self, rt: &mut LanRuntime) -> Option<JoinHandle<()>> {
        rt.api_stop.send_replace(());
        rt.api_stop = watch::channel(()).0;
        rt.api_listener.take()
    }

    fn stop_nearby_locked(&self, rt: &mut LanRuntime) -> Option<JoinHandle<()>> {
        rt.nearby_stop.send_replace(());
        rt.nearby_stop = watch::channel(()).0;
        rt.nearby_listener.take()
    }

    fn stop_invite_locked(&self, rt: &mut LanRuntime) -> Option<JoinHandle<()>> {
        rt.invite_stop.send_replace(());
        rt.invite_stop = watch::channel(()).0;
        rt.invite_listener.take()
    }

    fn stop_watcher_locked(&self, rt: &mut LanRuntime) -> Option<JoinHandle<()>> {
        rt.watcher_stop.send_replace(());
        rt.watcher_stop = watch::channel(()).0;
        rt.watcher.take()
    }

    fn stop_mdns_locked(&self, rt: &mut LanRuntime, clear_caches: bool) -> Option<JoinHandle<()>> {
        rt.mdns_stop.send_replace(());
        rt.mdns_stop = watch::channel(()).0;
        if clear_caches {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            c.near.clear();
            c.nearby.clear();
            c.nearby_names.clear();
        }
        if let Some(m) = rt.mdns.take() {
            let _ = m.shutdown();
        }
        None
    }

    fn spawn_interface_watcher(self: &Arc<Self>, mut stop: watch::Receiver<()>) -> JoinHandle<()> {
        let backend = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(IFACE_POLL_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = stop.changed() => break,
                    _ = backend.network_notify.notified() => {}
                    _ = tick.tick() => {}
                }
                if stop.has_changed().unwrap_or(true) {
                    break;
                }
                backend.refresh_interfaces_if_changed().await;
            }
        })
    }

    async fn refresh_interfaces_if_changed(self: &Arc<Self>) {
        let new_ifaces = lan_interfaces();
        let (changed, enabled, pinned_ip, port, nearby_port, allow_incoming, discovery, has_peers) = {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if !c.enabled {
                return;
            }
            let changed = iface_signature(&c.local_ifaces) != iface_signature(&new_ifaces);
            if !changed {
                return;
            }
            c.local_ifaces = new_ifaces.clone();
            c.failed_addrs.clear();
            c.last_good.clear();
            c.learned_hints.clear();
            let pinned = c.pinned_ip;
            c.near.retain(|_, addrs| {
                addrs.retain(|a| check_mdns_addr(&new_ifaces, pinned, *a).is_ok());
                !addrs.is_empty()
            });
            c.nearby.retain(|_, addrs| {
                addrs.retain(|a| check_mdns_addr(&new_ifaces, pinned, *a).is_ok());
                !addrs.is_empty()
            });
            (
                changed,
                c.enabled,
                c.pinned_ip,
                c.port,
                c.nearby_port,
                c.allow_incoming,
                c.discovery,
                c.has_peers,
            )
        };
        if !changed || !enabled {
            return;
        }
        let want_mdns = (allow_incoming && has_peers) || has_peers || discovery;
        if !want_mdns {
            return;
        }
        let mut rt = self.rt.lock().await;
        let _ = self.stop_mdns_locked(&mut rt, false);
        self.start_mdns_locked(
            &mut rt,
            &new_ifaces,
            pinned_ip,
            port,
            nearby_port,
            allow_incoming,
            discovery,
            has_peers,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn start_mdns_locked(
        self: &Arc<Self>,
        rt: &mut LanRuntime,
        ifaces: &[LanInterface],
        pinned_ip: Option<Ipv4Addr>,
        api_port: u16,
        nearby_port: u16,
        allow_incoming: bool,
        discovery: bool,
        has_peers: bool,
    ) {
        use mdns_sd::*;
        const TY: &str = "_mink._tcp.local.";
        let Some(identity) = rt.identity.clone() else {
            return;
        };
        let ips = non_loopback_ips(ifaces, pinned_ip);
        if ips.is_empty() {
            return;
        }
        let want_browse = has_peers || discovery;
        let want_advertise = (allow_incoming && has_peers) || discovery;
        if !want_browse && !want_advertise {
            return;
        }
        let Ok(m) = ServiceDaemon::new() else {
            return;
        };
        let _ = m.set_ip_check_interval(3);
        let id = identity.id.clone();

        if want_advertise {
            let pair_str = nearby_port.to_string();
            let advert_name: Option<String> = if discovery {
                self.cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .device_name
                    .as_deref()
                    .map(|n| n.chars().take(32).collect())
            } else {
                None
            };
            let mut props = vec![
                ("id", id.as_str()),
                ("api", if allow_incoming { "1" } else { "0" }),
            ];
            if discovery && nearby_port != 0 {
                props.push(("pair", pair_str.as_str()));
            }
            if let Some(name) = advert_name.as_deref() {
                props.push(("name", name));
            }
            if let Ok(info) = ServiceInfo::new(
                TY,
                &id[..16],
                &format!("{}.local.", &id[..16]),
                &ips[..],
                api_port,
                &props[..],
            ) {
                let _ = m.register(info);
            }
        }

        if let Ok(mon_rx) = m.monitor() {
            let notify = self.network_notify.clone();
            let mut end = rt.mdns_stop.subscribe();
            tokio::spawn(async move {
                loop {
                    let ev = tokio::select! {
                        _ = end.changed() => break,
                        ev = mon_rx.recv_async() => ev,
                    };
                    let Ok(ev) = ev else { break };
                    if end.has_changed().unwrap_or(true) {
                        break;
                    }
                    if matches!(ev, DaemonEvent::IpAdd(_) | DaemonEvent::IpDel(_)) {
                        notify.notify_waiters();
                    }
                }
            });
        }

        if want_browse && let Ok(rx) = m.browse(TY) {
            let backend = self.clone();
            let mut end = rt.mdns_stop.subscribe();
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
                                c.nearby_names.retain(|peer, _| !peer.starts_with(prefix));
                            }
                        }
                        ServiceEvent::ServiceResolved(info) => {
                            let Some(peer_id) = info.get_property_val_str("id").map(str::to_owned)
                            else {
                                continue;
                            };
                            if peer_id.len() != 64
                                || !peer_id.bytes().all(|b| b.is_ascii_hexdigit())
                                || peer_id == self_id
                            {
                                continue;
                            }
                            let ifaces = c.local_ifaces.clone();
                            let pinned = c.pinned_ip;
                            let allow_api = info.get_property_val_str("api") != Some("0")
                                && info.get_port() != 0;
                            let pair_port = info
                                .get_property_val_str("pair")
                                .and_then(|s| s.parse::<u16>().ok())
                                .filter(|&p| p != 0);
                            let allow_nearby = c.discovery && pair_port.is_some();
                            let advert_name = allow_nearby
                                .then(|| info.get_property_val_str("name").and_then(sanitize_alias))
                                .flatten();

                            let mut added_nearby = false;
                            for resolved_ip in info.get_addresses_v4() {
                                let mut a: SocketAddr = (resolved_ip, info.get_port()).into();
                                if check_mdns_addr(&ifaces, pinned, a).is_err() {
                                    continue;
                                }
                                if allow_api
                                    && (c.near.len() < MAX_PEERS_CACHED
                                        || c.near.contains_key(&peer_id))
                                {
                                    let entry = c.near.entry(peer_id.clone()).or_default();
                                    push_ranked_addr(entry, a, &ifaces);
                                    c.clear_peer_failures(&peer_id, Some(a));
                                }
                                if allow_nearby
                                    && let Some(pp) = pair_port
                                    && (c.nearby.len() < MAX_PEERS_CACHED
                                        || c.nearby.contains_key(&peer_id))
                                {
                                    a.set_port(pp);
                                    let entry = c.nearby.entry(peer_id.clone()).or_default();
                                    push_ranked_addr(entry, a, &ifaces);
                                    added_nearby = true;
                                }
                            }
                            if added_nearby && let Some(name) = advert_name {
                                c.nearby_names.insert(peer_id, name);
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
        let (identity, policy, inbound_tx) = {
            let rt = self.rt.lock().await;
            let (ifaces, pinned_ip) = {
                let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                let ifaces = if c.local_ifaces.is_empty() {
                    lan_interfaces()
                } else {
                    c.local_ifaces.clone()
                };
                (ifaces, c.pinned_ip)
            };
            let addr_ok = match channel {
                InboundChannel::Nearby => check_mdns_addr(&ifaces, pinned_ip, addr).is_ok(),
                InboundChannel::Api | InboundChannel::Invite => {
                    check_direct_lan_addr(&ifaces, pinned_ip, addr).is_ok()
                }
            };
            if !addr_ok {
                return;
            }
            let (Some(id), Some(pol), Some(tx)) = (
                rt.identity.clone(),
                rt.policy.clone(),
                rt.inbound_tx.clone(),
            ) else {
                return;
            };
            (id, pol, tx)
        };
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

    fn collect_dial_candidates(&self, req: &DialRequest) -> Result<Vec<SocketAddr>, DialError> {
        let now = Instant::now();
        let fast_fail_mode = req.timeout <= Duration::from_millis(1500);
        let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if !c.enabled {
            return Err(DialError::Unreachable("LAN 传输未启用".into()));
        }
        let ifaces = if c.local_ifaces.is_empty() {
            lan_interfaces()
        } else {
            c.local_ifaces.clone()
        };
        let pinned_ip = c.pinned_ip;

        let mut ordered = Vec::new();
        match req.purpose {
            ChannelPurpose::Api => {
                if let Some(lg) = c.last_good.get(&req.peer_id).copied() {
                    ordered.push(lg);
                }
                if let Some(near_list) = c.near.get(&req.peer_id) {
                    for &a in near_list {
                        if !ordered.contains(&a) {
                            ordered.push(a);
                        }
                    }
                }
                if let Some((hints, ts)) = c.learned_hints.get(&req.peer_id)
                    && now.duration_since(*ts) <= LEARNED_HINT_TTL
                {
                    for &a in hints {
                        if !ordered.contains(&a) {
                            ordered.push(a);
                        }
                    }
                }
                for &a in &req.lan_hints {
                    if !ordered.contains(&a) {
                        ordered.push(a);
                    }
                }
            }
            ChannelPurpose::Pair => {
                if !req.lan_hints.is_empty() {
                    for &a in &req.lan_hints {
                        if !ordered.contains(&a) {
                            ordered.push(a);
                        }
                    }
                } else if let Some(nearby_list) = c.nearby.get(&req.peer_id) {
                    for &a in nearby_list {
                        if !ordered.contains(&a) {
                            ordered.push(a);
                        }
                    }
                }
            }
        }

        let mut valid: Vec<(usize, SocketAddr)> = ordered
            .into_iter()
            .enumerate()
            .filter(|(_, addr)| check_direct_lan_addr(&ifaces, pinned_ip, *addr).is_ok())
            .collect();
        if valid.is_empty() {
            return Err(DialError::Unreachable("无有效局域网候选地址".into()));
        }

        // Prefer same-subnet candidates first while preserving source-tier order within each group.
        valid.sort_by_key(|(idx, addr)| (subnet_rank(&ifaces, *addr).0, *idx));

        let mut candidates = Vec::with_capacity(valid.len().min(MAX_DIAL_CANDIDATES));
        let mut skipped_for_cooldown = false;
        for (_, addr) in valid {
            if fast_fail_mode
                && req.purpose == ChannelPurpose::Api
                && c.is_in_cooldown(&req.peer_id, addr, now)
            {
                skipped_for_cooldown = true;
                continue;
            }
            candidates.push(addr);
            if candidates.len() >= MAX_DIAL_CANDIDATES {
                break;
            }
        }
        if candidates.is_empty() && skipped_for_cooldown {
            return Err(DialError::Unreachable("LAN 候选地址冷却中".into()));
        }
        Ok(candidates)
    }
}

async fn rt_needs_api(rt: &Mutex<LanRuntime>) -> bool {
    rt.lock().await.api_listener.is_none()
}

#[async_trait]
impl TransportBackend for LanBackend {
    fn kind(&self) -> &'static str {
        "lan"
    }

    fn status(&self) -> BackendStatus {
        let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let non_loopback: Vec<Ipv4Addr> = match c.pinned_ip {
            Some(pin) if !pin.is_loopback() => vec![pin],
            Some(_) => Vec::new(),
            None => c
                .local_ifaces
                .iter()
                .filter(|i| !i.ip.is_loopback())
                .map(|i| i.ip)
                .collect(),
        };
        let connected = c.enabled && (!non_loopback.is_empty() || c.pinned_ip.is_some());
        let detail = if !c.enabled {
            None
        } else if non_loopback.is_empty() {
            c.pinned_ip
                .map(|ip| format!("{ip}:{}", c.port))
                .or_else(|| Some("等待接入内网".into()))
        } else if non_loopback.len() == 1 {
            Some(format!("自动（{}）", non_loopback[0]))
        } else {
            Some(format!(
                "自动（{} 等 {} 个内网）",
                non_loopback[0],
                non_loopback.len()
            ))
        };
        BackendStatus {
            kind: "lan".into(),
            enabled: c.enabled,
            connected,
            detail,
        }
    }

    async fn open_stream(&self, req: &DialRequest) -> Result<VerifiedStream, DialError> {
        let identity = {
            let rt = self.rt.lock().await;
            rt.identity
                .clone()
                .ok_or_else(|| DialError::Unreachable("身份未初始化".into()))?
        };
        let candidates = self.collect_dial_candidates(req)?;
        let alpn = match req.purpose {
            ChannelPurpose::Api => API,
            ChannelPurpose::Pair => PAIR,
        };
        let dial_timeout = req.timeout.min(Duration::from_secs(5));
        let deadline = Instant::now() + dial_timeout;
        let purpose = req.purpose;
        let mut set = JoinSet::new();
        for addr in candidates.iter().copied() {
            let identity = identity.clone();
            let peer_id = req.peer_id.clone();
            set.spawn(async move {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err((addr, DialError::Unreachable("LAN 连接超时".into())));
                };
                let tcp = match tokio::time::timeout(rem, TcpStream::connect(addr)).await {
                    Ok(Ok(s)) => {
                        let _ = s.set_nodelay(true);
                        s
                    }
                    Ok(Err(e)) => return Err((addr, DialError::Unreachable(e.to_string()))),
                    Err(_) => return Err((addr, DialError::Unreachable("LAN 连接超时".into()))),
                };
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    return Err((addr, DialError::Unreachable("LAN 握手超时".into())));
                };
                let (remote_id, tls) =
                    match identity.client_handshake(tcp, &peer_id, alpn, rem).await {
                        Ok(pair) => pair,
                        Err(e) => return Err((addr, e)),
                    };
                let pairing_ekm = if purpose == ChannelPurpose::Pair {
                    match PeerIdentity::export_keying_material(&tls, PAIRING_EKM_LABEL, None) {
                        Ok(ekm) => Some(ekm),
                        Err(e) => return Err((addr, DialError::Protocol(e.to_string()))),
                    }
                } else {
                    None
                };
                Ok((addr, remote_id, tls, pairing_ekm))
            });
        }

        let mut failed: Vec<(SocketAddr, DialError)> = Vec::new();
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Ok((addr, remote_id, tls, pairing_ekm))) => {
                    set.abort_all();
                    if purpose == ChannelPurpose::Api {
                        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                        c.last_good.insert(remote_id.clone(), addr);
                        c.clear_peer_failures(&remote_id, Some(addr));
                    }
                    return Ok(VerifiedStream {
                        remote_id,
                        purpose,
                        route: RouteKind::LanDirect { addr },
                        pairing_ekm,
                        io: Box::new(tls),
                    });
                }
                Ok(Err((_, err @ DialError::IdentityMismatch(_))))
                | Ok(Err((_, err @ DialError::Unauthorized(_)))) => {
                    set.abort_all();
                    return Err(err);
                }
                Ok(Err((addr, err))) => {
                    failed.push((addr, err));
                }
                Err(_) => {}
            }
        }

        if purpose == ChannelPurpose::Api {
            let now = Instant::now();
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            for (bad_addr, _) in &failed {
                c.record_failure(&req.peer_id, *bad_addr, now);
            }
        }
        let msg = failed
            .into_iter()
            .next()
            .map(|(_, e)| e.to_string())
            .unwrap_or_else(|| "LAN 目标不可达".into());
        Err(DialError::Unreachable(msg))
    }

    async fn has_fresh_direct_hint(&self, peer_id: &str) -> bool {
        let now = Instant::now();
        let c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if !c.enabled {
            return false;
        }
        let ifaces = if c.local_ifaces.is_empty() {
            lan_interfaces()
        } else {
            c.local_ifaces.clone()
        };
        let pinned_ip = c.pinned_ip;
        let is_fresh_candidate = |addr: SocketAddr| {
            check_direct_lan_addr(&ifaces, pinned_ip, addr).is_ok()
                && !c.is_in_cooldown(peer_id, addr, now)
        };
        if c.last_good
            .get(peer_id)
            .copied()
            .is_some_and(is_fresh_candidate)
        {
            return true;
        }
        if c.near
            .get(peer_id)
            .is_some_and(|list| list.iter().copied().any(is_fresh_candidate))
        {
            return true;
        }
        if let Some((hints, ts)) = c.learned_hints.get(peer_id)
            && now.duration_since(*ts) <= LEARNED_HINT_TTL
            && hints.iter().copied().any(is_fresh_candidate)
        {
            return true;
        }
        false
    }

    async fn disconnect_peer(&self, _peer_id: &str, scope: DisconnectScope) {
        if matches!(scope, DisconnectScope::All) {
            // PeerHub owns the watch::Sender channels for active streams.
        }
    }

    async fn on_network_changed(&self) {
        {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            c.near.clear();
            c.nearby.clear();
            c.nearby_names.clear();
            c.failed_addrs.clear();
            c.last_good.clear();
            c.learned_hints.clear();
        }
        self.network_notify.notify_waiters();
    }

    async fn shutdown(&self) {
        let handles = {
            let mut rt = self.rt.lock().await;
            let mut h = Vec::new();
            if let Some(x) = self.stop_api_locked(&mut rt) {
                h.push(x);
            }
            if let Some(x) = self.stop_nearby_locked(&mut rt) {
                h.push(x);
            }
            if let Some(x) = self.stop_mdns_locked(&mut rt, true) {
                h.push(x);
            }
            if let Some(x) = self.stop_watcher_locked(&mut rt) {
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
            c.has_peers = false;
            c.nearby_port = 0;
            c.nearby_names.clear();
            c.learned_hints.clear();
            c.last_good.clear();
            c.failed_addrs.clear();
        }
        for h in handles {
            let _ = h.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_ifaces() -> Vec<LanInterface> {
        classify_interfaces([
            (
                "docker0".into(),
                Ipv4Addr::new(172, 17, 0, 1),
                Ipv4Addr::new(255, 255, 0, 0),
            ),
            (
                "br-a1b2c3d4e5f6".into(),
                Ipv4Addr::new(172, 18, 0, 1),
                Ipv4Addr::new(255, 255, 0, 0),
            ),
            (
                "veth12345".into(),
                Ipv4Addr::new(172, 19, 0, 1),
                Ipv4Addr::new(255, 255, 0, 0),
            ),
            (
                "utun4".into(),
                Ipv4Addr::new(10, 8, 0, 2),
                Ipv4Addr::new(255, 255, 255, 0),
            ),
            (
                "bridge100".into(),
                Ipv4Addr::new(172, 20, 10, 1),
                Ipv4Addr::new(255, 255, 255, 240),
            ),
            (
                "en0".into(),
                Ipv4Addr::new(192, 168, 1, 10),
                Ipv4Addr::new(255, 255, 255, 0),
            ),
            (
                "awdl0".into(),
                Ipv4Addr::new(10, 0, 0, 1),
                Ipv4Addr::new(255, 255, 255, 0),
            ),
            (
                "eth0".into(),
                Ipv4Addr::new(8, 8, 8, 8),
                Ipv4Addr::new(255, 255, 255, 0),
            ),
        ])
    }

    #[test]
    fn filters_container_ifaces_and_sorts_by_priority() {
        let ifaces = sample_ifaces();
        let names: Vec<&str> = ifaces.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["en0", "bridge100", "utun4"]);
    }

    #[test]
    fn mdns_requires_same_subnet_while_direct_lan_allows_cross_subnet_rfc1918() {
        let ifaces = sample_ifaces();
        let same_subnet: SocketAddr = "192.168.1.25:9000".parse().unwrap();
        let cross_subnet: SocketAddr = "10.10.2.50:9000".parse().unwrap();
        let public_addr: SocketAddr = "8.8.8.8:9000".parse().unwrap();
        let self_addr: SocketAddr = "192.168.1.10:9000".parse().unwrap();
        let broadcast_addr: SocketAddr = "192.168.1.255:9000".parse().unwrap();

        assert!(check_mdns_addr(&ifaces, None, same_subnet).is_ok());
        assert!(check_mdns_addr(&ifaces, None, cross_subnet).is_err());

        assert!(check_direct_lan_addr(&ifaces, None, same_subnet).is_ok());
        assert!(check_direct_lan_addr(&ifaces, None, cross_subnet).is_ok());
        assert!(check_direct_lan_addr(&ifaces, None, public_addr).is_err());
        assert!(check_direct_lan_addr(&ifaces, None, self_addr).is_err());
        assert!(check_direct_lan_addr(&ifaces, None, broadcast_addr).is_err());
        assert!(check_direct_lan_addr(&[], None, cross_subnet).is_err());
    }

    #[tokio::test]
    async fn happy_eyeballs_dial_and_negative_cache_reset_on_hints() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a_id = PeerIdentity::load(&tmp.path().join("a"))?;
        let b_id = PeerIdentity::load(&tmp.path().join("b"))?;
        let a = LanBackend::new();
        let b = LanBackend::new();
        let policy = Arc::new(TestPolicy(vec![a_id.id.clone(), b_id.id.clone()]));
        let (tx_a, _rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);

        a.sync_state(
            Some(a_id.clone()),
            policy.clone(),
            tx_a,
            true,
            Some(Ipv4Addr::LOCALHOST),
            0,
            true,
            false,
            true,
        )
        .await?;
        let (_, b_port) = b
            .sync_state(
                Some(b_id.clone()),
                policy,
                tx_b,
                true,
                Some(Ipv4Addr::LOCALHOST),
                0,
                true,
                false,
                true,
            )
            .await?;

        let dead = TcpListener::bind("127.0.0.1:0").await?;
        let dead_addr = dead.local_addr()?;
        drop(dead);
        let live_addr: SocketAddr = (Ipv4Addr::LOCALHOST, b_port).into();

        // Dead address alone enters 20s cooldown on fast-fail timeout.
        let err1 = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: vec![dead_addr],
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_millis(1200),
            })
            .await;
        assert!(matches!(err1, Err(DialError::Unreachable(_))));

        // Second attempt in cooldown returns immediately with cooldown message.
        let err2 = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: vec![dead_addr],
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_millis(1200),
            })
            .await
            .err();
        assert!(
            matches!(err2, Some(DialError::Unreachable(ref m)) if m.contains("冷却")),
            "expected cooldown fast-fail, got {err2:?}"
        );

        // Recording learned hints clears cooldown for the new address and connects.
        a.record_learned_hints(&b_id.id, vec![live_addr]);
        let stream1 = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: Vec::new(),
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_millis(1200),
            })
            .await?;
        assert_eq!(stream1.remote_id, b_id.id);
        let _ = rx_b.recv().await;

        // Racing dead + live concurrently via Happy Eyeballs succeeds without waiting for dead timeout.
        a.on_network_changed().await;
        let stream2 = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: vec![dead_addr, live_addr],
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_secs(2),
            })
            .await?;
        assert_eq!(stream2.remote_id, b_id.id);
        let _ = rx_b.recv().await;

        a.shutdown().await;
        b.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn open_stream_races_tls_within_budget_skips_non_mink_and_keeps_identity_mismatch_fatal()
    -> Result<()> {
        use tokio::io::AsyncWriteExt;

        let tmp = tempfile::tempdir()?;
        let a_id = PeerIdentity::load(&tmp.path().join("a"))?;
        let b_id = PeerIdentity::load(&tmp.path().join("b"))?;
        let wrong_id = PeerIdentity::load(&tmp.path().join("wrong"))?;
        let a = LanBackend::new();
        let b = LanBackend::new();
        let wrong = LanBackend::new();
        let policy = Arc::new(TestPolicy(vec![
            a_id.id.clone(),
            b_id.id.clone(),
            wrong_id.id.clone(),
        ]));
        let (tx_a, _rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let (tx_w, _rx_w) = mpsc::channel(8);

        a.sync_state(
            Some(a_id.clone()),
            policy.clone(),
            tx_a,
            true,
            Some(Ipv4Addr::LOCALHOST),
            0,
            true,
            false,
            true,
        )
        .await?;
        let (_, b_port) = b
            .sync_state(
                Some(b_id.clone()),
                policy.clone(),
                tx_b,
                true,
                Some(Ipv4Addr::LOCALHOST),
                0,
                true,
                false,
                true,
            )
            .await?;
        let (_, wrong_port) = wrong
            .sync_state(
                Some(wrong_id.clone()),
                policy,
                tx_w,
                true,
                Some(Ipv4Addr::LOCALHOST),
                0,
                true,
                false,
                true,
            )
            .await?;

        // Plain non-Mink HTTP server (triggers Protocol error during TLS handshake).
        let http_listener = TcpListener::bind("127.0.0.1:0").await?;
        let http_addr = http_listener.local_addr()?;
        let http_task = tokio::spawn(async move {
            while let Ok((mut s, _)) = http_listener.accept().await {
                let _ = s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
            }
        });

        let live_addr: SocketAddr = (Ipv4Addr::LOCALHOST, b_port).into();

        // 1. Racing non-Mink HTTP server + real Mink peer -> real Mink peer wins.
        let s1 = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: vec![http_addr, live_addr],
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_millis(1200),
            })
            .await?;
        assert_eq!(s1.remote_id, b_id.id);
        let _ = rx_b.recv().await;

        // 2. Non-Mink HTTP server alone returns Unreachable (allowing Auto relay fallback) and enters cooldown.
        a.on_network_changed().await;
        let err_http = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: vec![http_addr],
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_millis(1200),
            })
            .await
            .err();
        assert!(matches!(err_http, Some(DialError::Unreachable(_))));
        let err_http_cooldown = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: vec![http_addr],
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_millis(1200),
            })
            .await
            .err();
        assert!(matches!(
            err_http_cooldown,
            Some(DialError::Unreachable(ref m)) if m.contains("冷却")
        ));

        // 3. Stalled TCP server that accepts and never responds respects req.timeout (300ms, not 5s).
        let stall_listener = TcpListener::bind("127.0.0.1:0").await?;
        let stall_addr = stall_listener.local_addr()?;
        let stall_task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = stall_listener.accept().await {
                held.push(s);
            }
        });
        let started = Instant::now();
        let err_stall = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: vec![stall_addr],
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_millis(300),
            })
            .await
            .err();
        assert!(matches!(err_stall, Some(DialError::Unreachable(_))));
        assert!(started.elapsed() < Duration::from_millis(1200));

        // 4. Identity mismatch remains strictly fatal (never downgraded to Unreachable).
        let wrong_addr: SocketAddr = (Ipv4Addr::LOCALHOST, wrong_port).into();
        let err_mismatch = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: vec![wrong_addr],
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_millis(1200),
            })
            .await
            .err();
        assert!(matches!(err_mismatch, Some(DialError::IdentityMismatch(_))));

        http_task.abort();
        stall_task.abort();
        a.shutdown().await;
        b.shutdown().await;
        wrong.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn network_change_clears_last_good_and_learned_hints() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let a_id = PeerIdentity::load(&tmp.path().join("a"))?;
        let b_id = PeerIdentity::load(&tmp.path().join("b"))?;
        let a = LanBackend::new();
        let b = LanBackend::new();
        let policy = Arc::new(TestPolicy(vec![a_id.id.clone(), b_id.id.clone()]));
        let (tx_a, _rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);

        a.sync_state(
            Some(a_id.clone()),
            policy.clone(),
            tx_a,
            true,
            Some(Ipv4Addr::LOCALHOST),
            0,
            true,
            false,
            true,
        )
        .await?;
        let (_, b_port) = b
            .sync_state(
                Some(b_id.clone()),
                policy,
                tx_b,
                true,
                Some(Ipv4Addr::LOCALHOST),
                0,
                true,
                false,
                true,
            )
            .await?;

        let live_addr: SocketAddr = (Ipv4Addr::LOCALHOST, b_port).into();
        a.record_learned_hints(&b_id.id, vec![live_addr]);
        let s = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: Vec::new(),
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_secs(2),
            })
            .await?;
        assert_eq!(s.remote_id, b_id.id);
        let _ = rx_b.recv().await;

        // After network change, both `last_good` and `learned_hints` must be cleared.
        a.on_network_changed().await;
        let err = a
            .open_stream(&DialRequest {
                peer_id: b_id.id.clone(),
                purpose: ChannelPurpose::Api,
                lan_hints: Vec::new(),
                pair_gate_token: None,
                allowed_relay_fps: None,
                transport_hints: BTreeMap::new(),
                timeout: Duration::from_secs(2),
            })
            .await
            .err();
        assert!(matches!(
            err,
            Some(DialError::Unreachable(ref m)) if m.contains("无有效局域网候选地址")
        ));

        a.shutdown().await;
        b.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn learned_hints_preserve_cooldown_for_unchanged_addr_and_track_fresh_hint() {
        let lan = LanBackend::new();
        {
            let mut c = lan.cache.lock().unwrap();
            c.enabled = true;
            c.local_ifaces = vec![LanInterface {
                priority: 1,
                ip: Ipv4Addr::new(192, 168, 1, 10),
                netmask: Ipv4Addr::new(255, 255, 255, 0),
                name: "en0".into(),
            }];
        }
        let peer_id = "a".repeat(64);
        let addr1: SocketAddr = "192.168.1.50:8765".parse().unwrap();
        let addr2: SocketAddr = "192.168.1.51:8765".parse().unwrap();

        assert!(!lan.has_fresh_direct_hint(&peer_id).await);

        // First learned hint is fresh.
        lan.record_learned_hints(&peer_id, vec![addr1]);
        assert!(lan.has_fresh_direct_hint(&peer_id).await);

        // Recording a failure puts addr1 into cooldown -> no fresh hint.
        lan.insert_test_failure(peer_id.clone(), addr1, Instant::now());
        assert!(!lan.has_fresh_direct_hint(&peer_id).await);

        // Repeated `/status` reporting the exact same unreachable addr1 must NOT clear cooldown.
        lan.record_learned_hints(&peer_id, vec![addr1]);
        assert!(!lan.has_fresh_direct_hint(&peer_id).await);

        // A genuinely new LAN address clears cooldown for that new address and becomes fresh.
        lan.record_learned_hints(&peer_id, vec![addr2]);
        assert!(lan.has_fresh_direct_hint(&peer_id).await);
    }

    struct TestPolicy(Vec<PeerId>);

    impl crate::transport::InboundPolicy for TestPolicy {
        fn is_paired(&self, peer_id: &str) -> bool {
            self.0.iter().any(|p| p == peer_id)
        }
        fn allows_control(&self, peer_id: &str) -> bool {
            self.is_paired(peer_id)
        }
        fn allows_relay(&self, _: &str) -> bool {
            true
        }
        fn allows_incoming(&self) -> bool {
            true
        }
        fn paired_ids(&self) -> Vec<PeerId> {
            self.0.clone()
        }
        fn has_active_pair_window(&self) -> bool {
            false
        }
    }
}
