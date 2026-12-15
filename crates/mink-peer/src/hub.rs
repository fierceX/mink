use super::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeMap, net::Ipv4Addr, path::PathBuf, time::Instant};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::{Mutex, mpsc, oneshot, watch},
};

#[derive(Clone, Serialize, Deserialize)]
pub struct PeerRecord {
    pub alias: String,
    pub allow_control: bool,
    pub addr: SocketAddr,
}
#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub self_id: String,
    pub enabled: bool,
    pub allow_incoming: bool,
    pub discovery: bool,
    pub ip: Option<Ipv4Addr>,
    pub port: u16,
    pub peers: BTreeMap<String, PeerRecord>,
}
#[derive(Serialize, Deserialize)]
struct Invitation {
    id: String,
    addr: SocketAddr,
    secret: String,
}
struct Window {
    secret: String,
    until: Instant,
    failures: u8,
    cancel: watch::Sender<()>,
}
#[derive(Clone, Copy, PartialEq)]
enum Channel {
    Api,
    Invite,
    Nearby,
}
struct Pending {
    digits: Option<String>,
    addr: SocketAddr,
    id: String,
    peer: String,
    tx: oneshot::Sender<bool>,
}
struct Inner {
    dir: PathBuf,
    settings: Settings,
    key: Option<LanTransport>,
    listener: Option<tokio::task::JoinHandle<()>>,
    streams: BTreeMap<String, watch::Sender<()>>,
    closed: bool,
    nearby: BTreeMap<String, SocketAddr>,
    discovery: watch::Sender<()>,
    last_request: Option<Instant>,
    epoch: watch::Sender<()>,
    invite: Option<Window>,
    pending: Option<Pending>,
    mdns: Option<mdns_sd::ServiceDaemon>,
    near: BTreeMap<String, SocketAddr>,
    _lock: Option<fs::File>,
}
impl Inner {
    fn persist(&self) -> Result<()> {
        save(
            &self.dir.join("peers.json"),
            &serde_json::to_vec(&self.settings)?,
        )
    }
    fn stream(&mut self, id: &str) -> watch::Receiver<()> {
        self.streams
            .entry(id.to_owned())
            .or_insert_with(|| watch::channel(()).0)
            .subscribe()
    }
    fn reset(&mut self) {
        self.streams.clear();
        self.epoch.send_replace(());
        if let Some(w) = self.invite.take() {
            w.cancel.send_replace(());
        }
        self.pending = None;
        self.stop_discovery();
    }
    fn stop_discovery(&mut self) {
        self.discovery.send_replace(());
        self.nearby.clear();
        self.near.clear();
        if let Some(m) = self.mdns.take() {
            let _ = m.shutdown();
        }
    }
    fn address(&self) -> Result<SocketAddr> {
        Ok((
            self.settings.ip.context("select LAN interface")?,
            self.settings.port,
        )
            .into())
    }
    fn check(&self, a: SocketAddr) -> Result<()> {
        let ip = self.settings.ip.context("no LAN")?;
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
    fn initialize(&mut self) -> Result<LanTransport> {
        if let Some(k) = &self.key {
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
        let k = LanTransport::load(&self.dir)?;
        ensure!(
            self.settings.self_id.is_empty() || self.settings.self_id == k.id,
            "identity mismatch"
        );
        self._lock = Some(lock);
        self.settings.self_id = k.id.clone();
        self.key = Some(k.clone());
        Ok(k)
    }
}
fn interfaces() -> Vec<(Ipv4Addr, Ipv4Addr)> {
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
pub trait PeerTransport: Send + Sync {
    fn open_stream(
        &self,
        peer_id: &str,
    ) -> impl std::future::Future<Output = Result<Incoming>> + Send;
}

impl PeerTransport for PeerHub {
    async fn open_stream(&self, peer_id: &str) -> Result<Incoming> {
        self.dial(peer_id).await
    }
}

pub type Incoming = (AuthenticatedStream, watch::Receiver<()>);
#[derive(Clone)]
pub struct PeerHub(Arc<Mutex<Inner>>, mpsc::Sender<Incoming>);
impl PeerHub {
    pub fn new(dir: PathBuf) -> Result<(Self, mpsc::Receiver<Incoming>)> {
        let path = dir.join("peers.json");
        let settings = if path.try_exists()? {
            private(&dir)?;
            private(&path)?;
            serde_json::from_slice(&fs::read(path)?)?
        } else {
            Settings::default()
        };
        let (tx, rx) = mpsc::channel(16);
        Ok((
            Self(
                Arc::new(Mutex::new(Inner {
                    dir,
                    settings,
                    key: None,
                    listener: None,
                    streams: Default::default(),
                    closed: false,
                    nearby: Default::default(),
                    discovery: watch::channel(()).0,
                    last_request: None,
                    epoch: watch::channel(()).0,
                    invite: None,
                    pending: None,
                    near: BTreeMap::new(),
                    mdns: None,
                    _lock: None,
                })),
                tx,
            ),
            rx,
        ))
    }
    pub async fn close(&self) {
        let mut g = self.0.lock().await;
        g.closed = true;
        g.reset();
        if let Some(listener) = g.listener.take() {
            let _ = listener.await;
        }
        g.settings.enabled = false;
        g.key = None;
        g._lock = None;
    }
    pub async fn list(&self) -> Value {
        let g = self.0.lock().await;
        json!({"settings":g.settings,"interfaces":interfaces().into_iter().map(|(a,_)|a).collect::<Vec<_>>(),"near":g.near,"nearby":g.nearby,"pending":g.pending.as_ref().filter(|p|!p.tx.is_closed()).map(|p|json!({"id":p.id,"peer":p.peer,"digits":p.digits,"addr":p.addr}))})
    }
    pub async fn configure(&self, new: Option<Settings>) -> Result<()> {
        let mut g = self.0.lock().await;
        ensure!(!g.closed, "service stopped");
        if let Some(next) = &new
            && g.key.is_some()
            && next.enabled
            && g.settings.enabled
            && next.ip == g.settings.ip
            && next.allow_incoming == g.settings.allow_incoming
            && next.port == g.settings.port
        {
            let revoked: Vec<_> = g
                .settings
                .peers
                .iter()
                .filter(|(id, old)| {
                    next.peers
                        .get(*id)
                        .is_none_or(|p| old.allow_control && !p.allow_control)
                })
                .map(|(id, _)| id.clone())
                .collect();
            let previous = std::mem::replace(&mut g.settings, next.clone());
            if let Err(e) = g.persist() {
                g.settings = previous;
                if !revoked.is_empty() {
                    g.reset();
                    g.settings.enabled = false;
                }
                return Err(e);
            }
            for id in revoked {
                g.streams.remove(&id);
            }
            if previous.discovery != next.discovery {
                g.stop_discovery();
                if next.discovery {
                    self.discover(&mut g).await;
                }
            }
            return Ok(());
        }
        g.reset();
        if let Some(listener) = g.listener.take() {
            let _ = listener.await;
        }
        if let Some(next) = new {
            g.settings = next
        }
        if !g.settings.enabled {
            if !g.settings.self_id.is_empty() {
                g.initialize()?;
                g.persist()?
            }
            return Ok(());
        }
        g.settings.enabled = false;
        let key = g.initialize()?;
        if g.settings.ip.is_none() {
            g.settings.ip = interfaces().first().map(|i| i.0)
        }
        ensure!(
            interfaces().iter().any(|i| Some(i.0) == g.settings.ip),
            "no LAN"
        );
        if g.settings.port == 0 {
            g.settings.port = TcpListener::bind(g.address()?).await?.local_addr()?.port();
        }
        let listener = if g.settings.allow_incoming {
            let l = match TcpListener::bind(g.address()?).await {
                Ok(l) => l,
                Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    match TcpListener::bind(g.address()?).await {
                        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
                            TcpListener::bind((g.address()?.ip(), 0)).await?
                        }
                        other => other?,
                    }
                }
                Err(e) => return Err(e.into()),
            };
            g.settings.port = l.local_addr()?.port();
            Some(l)
        } else {
            None
        };
        g.settings.enabled = true;
        if let Err(e) = g.persist() {
            g.settings.enabled = false;
            return Err(e);
        }
        if g.settings.discovery {
            self.discover(&mut g).await;
        }
        if let Some(l) = listener {
            g.listener = Some(self.listen(l, key, g.epoch.subscribe(), Channel::Api));
        }
        Ok(())
    }
    pub async fn settings(&self) -> Settings {
        self.0.lock().await.settings.clone()
    }
    async fn discover(&self, g: &mut Inner) {
        use mdns_sd::*;
        const TY: &str = "_mink._tcp.local.";
        let Some(ip) = g.settings.ip else { return };
        let Some(key) = g.key.clone() else { return };
        let Ok(listener) = TcpListener::bind((ip, 0)).await else {
            return;
        };
        let Ok(addr) = listener.local_addr() else {
            return;
        };
        let Ok(m) = ServiceDaemon::new() else { return };
        let id = &g.settings.self_id;
        let port = addr.port().to_string();
        if let Ok(info) = ServiceInfo::new(
            TY,
            &id[..16],
            &format!("{}.local.", &id[..16]),
            std::net::IpAddr::V4(ip),
            g.settings.port,
            &[
                ("id", id.as_str()),
                ("pair", port.as_str()),
                ("api", if g.settings.allow_incoming { "1" } else { "0" }),
            ][..],
        ) {
            let _ = m.register(info);
        }
        drop(self.listen(listener, key, g.discovery.subscribe(), Channel::Nearby));
        if let Ok(rx) = m.browse(TY) {
            let hub = self.clone();
            let mut end = g.discovery.subscribe();
            tokio::spawn(async move {
                loop {
                    let event =
                        tokio::select! {_=end.changed()=>break, event=rx.recv_async()=>event};
                    let Ok(event) = event else { break };
                    let mut g = hub.0.lock().await;
                    if end.has_changed().unwrap_or(true) {
                        break;
                    }
                    match event {
                        ServiceEvent::ServiceRemoved(_, name) => {
                            let prefix = name.split('.').next().unwrap_or("");
                            g.near.retain(|id, _| !id.starts_with(prefix));
                            g.nearby.retain(|id, _| !id.starts_with(prefix));
                        }
                        ServiceEvent::ServiceResolved(info) => {
                            let Some(id) = info.get_property_val_str("id") else {
                                continue;
                            };
                            if id.len() != 64
                                || !id.bytes().all(|c| c.is_ascii_hexdigit())
                                || id == g.settings.self_id
                            {
                                continue;
                            }
                            for ip in info.get_addresses_v4() {
                                let mut a: SocketAddr = (ip, info.get_port()).into();
                                if g.check(a).is_err() {
                                    continue;
                                }
                                if info.get_property_val_str("api") != Some("0")
                                    && (g.near.len() < 64 || g.near.contains_key(id))
                                {
                                    g.near.insert(id.into(), a);
                                }
                                if let Some(port) = info
                                    .get_property_val_str("pair")
                                    .and_then(|s| s.parse::<u16>().ok())
                                    && port != 0
                                    && (g.nearby.len() < 64 || g.nearby.contains_key(id))
                                {
                                    a.set_port(port);
                                    g.nearby.insert(id.into(), a);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            });
        }
        g.mdns = Some(m)
    }
    pub async fn dial(&self, id: &str) -> Result<(AuthenticatedStream, watch::Receiver<()>)> {
        let (key, addr, end) = {
            let mut g = self.0.lock().await;
            ensure!(g.settings.enabled, "disabled");
            let peer = g.settings.peers.get(id).context("unknown peer")?;
            let addr = g.near.get(id).copied().unwrap_or(peer.addr);
            g.check(addr)?;
            (g.key.clone().context("disabled")?, addr, g.stream(id))
        };
        Ok((key.dial(addr, id, false).await?, end))
    }
    fn listen(
        &self,
        l: TcpListener,
        key: LanTransport,
        mut end: watch::Receiver<()>,
        channel: Channel,
    ) -> tokio::task::JoinHandle<()> {
        let hub = self.clone();
        tokio::spawn(async move {
            let slots = Arc::new(tokio::sync::Semaphore::new(8));
            loop {
                let accepted = tokio::select! {
                    _ = end.changed() => break,
                    result = l.accept() => result,
                };
                let Ok((stream, addr)) = accepted else { break };
                let Ok(permit) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let mut stop = end.clone();
                let h = hub.clone();
                let k = key.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        biased;
                        _=stop.changed()=>{},
                        _=h.handshake(stream,addr,k,channel)=>{}
                    }
                    drop(permit);
                });
            }
        })
    }

    async fn handshake(
        &self,
        stream: TcpStream,
        addr: SocketAddr,
        key: LanTransport,
        channel: Channel,
    ) {
        let allowed = {
            let g = self.0.lock().await;
            if g.check(addr).is_err() {
                return;
            }
            (channel == Channel::Api).then(|| g.settings.peers.keys().cloned().collect())
        };
        let Ok(s) = key.accept(stream, allowed).await else {
            return;
        };
        if channel == Channel::Nearby {
            let _ = tokio::time::timeout(Duration::from_secs(60), self.compare(s, addr)).await;
        } else if channel == Channel::Invite {
            let _ = self.receive(s, addr).await;
        } else {
            let mut g = self.0.lock().await;
            if g.settings.enabled
                && g.settings.allow_incoming
                && g.settings.peers.contains_key(&s.remote_id)
            {
                let end = g.stream(&s.remote_id);
                let _ = self.1.try_send((s, end));
            }
        }
    }

    pub async fn authorized(&self, id: &str) -> bool {
        let g = self.0.lock().await;
        g.settings.enabled
            && g.settings.allow_incoming
            && g.settings.peers.get(id).is_some_and(|p| p.allow_control)
    }
    pub async fn request_pair(&self, id: &str) -> Result<()> {
        let (key, addr, mut stop) = {
            let g = self.0.lock().await;
            ensure!(
                g.settings.enabled && g.settings.discovery && id != g.settings.self_id,
                "disabled"
            );
            let addr = *g.nearby.get(id).context("not nearby")?;
            g.check(addr)?;
            (
                g.key.clone().context("disabled")?,
                addr,
                g.discovery.subscribe(),
            )
        };
        tokio::select! {
            _=stop.changed()=>anyhow::bail!("cancelled"),
            result=tokio::time::timeout(Duration::from_secs(60),async {
                let stream=key.dial(addr,id,true).await?;
                self.compare(stream,addr).await
            })=>result?
        }
    }
    // The comparison value never travels over the LAN. TLS binds it to this
    // handshake, including both authenticated public keys.
    async fn compare(&self, mut s: AuthenticatedStream, mut addr: SocketAddr) -> Result<()> {
        let port = {
            let g = self.0.lock().await;
            ensure!(
                g.settings.enabled && g.settings.discovery && s.remote_id != g.settings.self_id,
                "self or disabled"
            );
            g.settings.port
        };
        let label = b"EXPORTER-mink-nearby-v1";
        let bytes = match &s.io {
            TlsStream::Client(c) => c
                .get_ref()
                .1
                .export_keying_material([0u8; 8], label, None)?,
            TlsStream::Server(c) => c
                .get_ref()
                .1
                .export_keying_material([0u8; 8], label, None)?,
        };
        // Commit before revealing either nonce, so neither endpoint can grind
        // the last contribution to match a second connection's display.
        let nonce = random();
        let hash = |n: &[u8]| ring::digest::digest(&ring::digest::SHA256, n);
        let mut commitment = [0; 32];
        let mut other = [0; 64];
        tokio::time::timeout(Duration::from_secs(5), async {
            s.io.write_all(hash(nonce.as_bytes()).as_ref()).await?;
            s.io.flush().await?;
            s.io.read_exact(&mut commitment).await?;
            s.io.write_all(nonce.as_bytes()).await?;
            s.io.flush().await?;
            s.io.read_exact(&mut other).await
        })
        .await??;
        ensure!(hash(&other).as_ref() == commitment, "invalid commitment");
        let mut nonces = [nonce.as_bytes(), &other[..]];
        nonces.sort();
        let digest = hash(&[&bytes[..], nonces[0], nonces[1]].concat());
        let value = u64::from_be_bytes(digest.as_ref()[..8].try_into()?);
        let digits = format!("{:08}", value % 100_000_000);
        s.io.write_u16(port).await?;
        s.io.flush().await?;
        addr.set_port(tokio::time::timeout(Duration::from_secs(4), s.io.read_u16()).await??);
        let (rx, stop) = {
            let mut g = self.0.lock().await;
            g.check(addr)?;
            ensure!(
                g.pending.as_ref().is_none_or(|p| p.tx.is_closed())
                    && g.last_request
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(3)),
                "busy"
            );
            g.last_request = Some(Instant::now());
            let (tx, rx) = oneshot::channel();
            g.pending = Some(Pending {
                id: random(),
                peer: s.remote_id.clone(),
                digits: Some(digits),
                addr,
                tx,
            });
            (rx, g.discovery.subscribe())
        };
        let (mut read, mut write) = tokio::io::split(&mut s.io);
        tokio::try_join!(
            async {
                ensure!(rx.await?, "declined");
                write.write_u8(1).await?;
                write.flush().await?;
                Ok::<_, anyhow::Error>(())
            },
            async {
                ensure!(read.read_u8().await? == 1, "declined");
                Ok::<_, anyhow::Error>(())
            }
        )?;
        let mut g = self.0.lock().await;
        ensure!(!stop.has_changed()? && g.settings.discovery, "cancelled");
        g.remember(s.remote_id, addr)
    }
    pub async fn invite(&self) -> Result<String> {
        let mut g = self.0.lock().await;
        ensure!(g.settings.enabled, "disabled");
        let mut addr = g.address()?;
        addr.set_port(0);
        let l = TcpListener::bind(addr).await?;
        let invitation = Invitation {
            id: g.settings.self_id.clone(),
            addr: l.local_addr()?,
            secret: random(),
        };
        let code = format!(
            "mink-pair-v1.{}",
            hex::encode(serde_json::to_vec(&invitation)?)
        );
        let (cancel, rx) = watch::channel(());
        if g.pending.as_ref().is_some_and(|p| p.digits.is_none()) {
            g.pending = None;
        }
        if let Some(w) = g.invite.take() {
            w.cancel.send_replace(());
        }
        g.invite = Some(Window {
            secret: invitation.secret,
            until: Instant::now() + Duration::from_secs(120),
            failures: 0,
            cancel: cancel.clone(),
        });
        drop(self.listen(l, g.key.clone().context("disabled")?, rx, Channel::Invite));
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(120)).await;
            cancel.send_replace(());
        });
        Ok(code)
    }
    pub async fn cancel(&self) {
        let mut g = self.0.lock().await;
        if g.pending.as_ref().is_some_and(|p| p.digits.is_none()) {
            g.pending = None;
        }
        if let Some(w) = g.invite.take() {
            w.cancel.send_replace(());
        }
    }
    pub async fn decide(&self, id: &str, approve: bool) -> Result<()> {
        let mut g = self.0.lock().await;
        ensure!(g.pending.as_ref().is_some_and(|p| p.id == id), "expired");
        ensure!(
            g.pending.take().unwrap().tx.send(approve).is_ok(),
            "expired"
        );
        Ok(())
    }
    async fn receive(&self, mut s: AuthenticatedStream, mut addr: SocketAddr) -> Result<()> {
        ensure!(s.remote_id != self.settings().await.self_id, "self pairing");
        let mut secret = [0; 64];
        tokio::time::timeout(Duration::from_secs(5), s.io.read_exact(&mut secret)).await??;
        addr.set_port(tokio::time::timeout(Duration::from_secs(5), s.io.read_u16()).await??);
        let rx = {
            let mut g = self.0.lock().await;
            ensure!(g.pending.as_ref().is_none_or(|p| p.tx.is_closed()), "busy");
            let w = g.invite.as_mut().context("expired")?;
            ensure!(w.until > Instant::now() && w.failures < 5, "expired");
            if !bool::from(subtle::ConstantTimeEq::ct_eq(
                secret.as_slice(),
                w.secret.as_bytes(),
            )) {
                w.failures += 1;
                anyhow::bail!("invalid")
            }
            w.failures = 5;
            let (tx, rx) = oneshot::channel();
            g.pending = Some(Pending {
                digits: None,
                addr,
                id: random(),
                peer: s.remote_id.clone(),
                tx,
            });
            rx
        };
        ensure!(rx.await?, "declined");
        let mut g = self.0.lock().await;
        ensure!(
            g.invite
                .as_ref()
                .is_some_and(|w| w.until > Instant::now() && w.secret.as_bytes() == secret),
            "expired"
        );
        g.remember(s.remote_id, addr)?;
        let port = g.settings.port;
        drop(g);
        s.io.write_u16(port).await?;
        s.io.shutdown().await?;
        let mut g = self.0.lock().await;
        if g.invite
            .as_ref()
            .is_some_and(|w| w.secret.as_bytes() == secret)
            && let Some(w) = g.invite.take()
        {
            w.cancel.send_replace(());
        }
        Ok(())
    }
    pub async fn pair(&self, code: &str, manual: Option<SocketAddr>) -> Result<()> {
        ensure!(code.len() < 2048, "too long");
        let i: Invitation = serde_json::from_slice(&hex::decode(
            code.trim()
                .strip_prefix("mink-pair-v1.")
                .context("invalid")?,
        )?)?;
        let addr = manual.unwrap_or(i.addr);
        let (k, port, mut end) = {
            let g = self.0.lock().await;
            ensure!(
                g.settings.enabled && i.id != g.settings.self_id && i.secret.len() == 64,
                "invalid"
            );
            g.check(addr)?;
            (
                g.key.clone().context("disabled")?,
                g.settings.port,
                g.epoch.subscribe(),
            )
        };
        let mut s = k.dial(addr, &i.id, true).await?;
        ensure!(!end.has_changed()?, "cancelled");
        s.io.write_all(i.secret.as_bytes()).await?;
        s.io.write_u16(port).await?;
        let remote = tokio::select! {_=end.changed()=>anyhow::bail!("cancelled"),p=tokio::time::timeout(Duration::from_secs(125),s.io.read_u16())=>p??};
        let mut g = self.0.lock().await;
        ensure!(!end.has_changed()?, "cancelled");
        g.remember(i.id, SocketAddr::new(addr.ip(), remote))
    }
}
impl Inner {
    fn remember(&mut self, id: String, addr: SocketAddr) -> Result<()> {
        self.settings
            .peers
            .entry(id.clone())
            .or_insert_with(|| PeerRecord {
                alias: id[..8].to_owned(),
                allow_control: false,
                addr,
            })
            .addr = addr;
        self.persist()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
            h.0.lock().await.settings.discovery = true;
        }
        let aid = a.settings().await.self_id;
        let bid = b.settings().await.self_id;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        a.0.lock()
            .await
            .nearby
            .insert(bid.clone(), listener.local_addr()?);
        {
            let g = b.0.lock().await;
            drop(b.listen(
                listener,
                g.key.clone().unwrap(),
                g.discovery.subscribe(),
                Channel::Nearby,
            ));
        }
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
    async fn invite_does_not_grant_control_and_revocation_closes_streams() -> Result<()> {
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
        // Emulate a second installation with a cloned identity. The receiver
        // rejects it before consuming the valid invitation.
        let code = b.invite().await?;
        let invite: Invitation =
            serde_json::from_slice(&hex::decode(code.strip_prefix("mink-pair-v1.").unwrap())?)?;
        let cloned = b.0.lock().await.key.clone().unwrap();
        let mut same = cloned.dial(invite.addr, &invite.id, true).await?;
        let _ = same.io.write_all(invite.secret.as_bytes()).await;
        let _ = same.io.write_u16(12345).await;
        assert!(
            tokio::time::timeout(Duration::from_secs(2), same.io.read_u16())
                .await?
                .is_err()
        );
        assert!(b.list().await["pending"].is_null());
        let task = tokio::spawn({
            let a = a.clone();
            let code = code.clone();
            async move { a.pair(&code, None).await }
        });
        let id = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(id) = b.list().await["pending"]["id"].as_str() {
                    break id.to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await?;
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
        let unaffected = b.0.lock().await.stream("other");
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
}
