use crate::identity::PeerId;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
#[cfg(any(feature = "lan", feature = "relay"))]
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

pub type BoxedIo = Box<dyn AsyncStream>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelPurpose {
    Api,
    Pair,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboundChannel {
    Api,
    Invite,
    Nearby,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RouteKind {
    LanDirect {
        addr: SocketAddr,
    },
    Relay {
        provider: String,
        endpoint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        relay_name: Option<String>,
    },
    DirectP2p {
        provider: String,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePolicy {
    #[default]
    Auto,
    LanOnly,
    RelayOnly,
}

pub struct VerifiedStream {
    pub remote_id: PeerId,
    pub purpose: ChannelPurpose,
    pub route: RouteKind,
    pub pairing_ekm: Option<[u8; 8]>,
    pub io: BoxedIo,
}

pub struct InboundPacket {
    pub channel: InboundChannel,
    pub stream: VerifiedStream,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialError {
    Unreachable(String),
    IdentityMismatch(String),
    Unauthorized(String),
    Protocol(String),
}

impl fmt::Display for DialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(msg)
            | Self::IdentityMismatch(msg)
            | Self::Unauthorized(msg)
            | Self::Protocol(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for DialError {}

#[derive(Clone, Debug)]
pub struct DialRequest {
    pub peer_id: PeerId,
    pub purpose: ChannelPurpose,
    pub lan_hints: Vec<SocketAddr>,
    pub pair_gate_token: Option<String>,
    /// Optional allowlist of canonical relay fingerprints (used by `pair_v2` intersection).
    pub allowed_relay_fps: Option<Vec<String>>,
    pub transport_hints: BTreeMap<String, Value>,
    pub timeout: Duration,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RelayNodeStatus {
    pub id: String,
    pub name: String,
    pub url: String,
    pub fp: Option<String>,
    pub enabled: bool,
    pub connected: bool,
    pub rtt_ms: Option<u64>,
    pub active_bridges: usize,
    pub detail: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisconnectScope {
    InboundOnly,
    All,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BackendStatus {
    pub kind: String,
    pub enabled: bool,
    pub connected: bool,
    pub detail: Option<String>,
}

pub trait InboundPolicy: Send + Sync {
    fn is_paired(&self, peer_id: &str) -> bool;
    fn allows_control(&self, peer_id: &str) -> bool;
    fn allows_relay(&self, peer_id: &str) -> bool;
    fn allows_incoming(&self) -> bool;
    fn paired_ids(&self) -> Vec<PeerId>;
    fn has_active_pair_window(&self) -> bool;
}

#[async_trait]
pub trait TransportBackend: Send + Sync + 'static {
    fn kind(&self) -> &'static str;
    fn status(&self) -> BackendStatus;
    async fn open_stream(&self, req: &DialRequest) -> Result<VerifiedStream, DialError>;
    /// Returns `true` when this backend currently holds an active reusable
    /// outbound tunnel (e.g. a live 0-RTT relay mux) for `peer_id`.
    async fn has_live_outbound(&self, _peer_id: &str) -> bool {
        false
    }
    /// Returns `true` when this backend has fresh, un-cooled direct
    /// reachability hints for `peer_id` worth probing ahead of a live relay.
    async fn has_fresh_direct_hint(&self, _peer_id: &str) -> bool {
        true
    }
    async fn disconnect_peer(&self, peer_id: &str, scope: DisconnectScope);
    async fn release_idle_outbound(&self, _peer_id: &str) {}
    async fn on_network_changed(&self);
    async fn shutdown(&self);
}

pub type Incoming = (VerifiedStream, watch::Receiver<()>);

pub trait PeerTransport: Send + Sync {
    fn open_stream(
        &self,
        peer_id: &str,
    ) -> impl std::future::Future<Output = Result<Incoming, DialError>> + Send;

    fn record_lan_hints(
        &self,
        _peer_id: &str,
        _addrs: Vec<SocketAddr>,
    ) -> impl std::future::Future<Output = ()> + Send {
        async {}
    }

    fn connected_relay_fps(&self) -> impl std::future::Future<Output = Vec<String>> + Send {
        async { Vec::new() }
    }
}

#[cfg(any(feature = "lan", feature = "relay"))]
pub(crate) type DynPolicy = Arc<dyn InboundPolicy>;
