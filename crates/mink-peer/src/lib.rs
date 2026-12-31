#![forbid(unsafe_code)]

pub mod identity;
pub mod mux;
pub mod router;
pub mod store;
pub mod transport;

#[cfg(feature = "lan")]
pub mod lan;
#[cfg(feature = "relay")]
pub mod relay;
#[cfg(feature = "relay")]
pub mod ws;

mod hub;

pub use hub::*;
pub use identity::{
    API, API_MUX, PAIR, PeerId, PeerIdentity, format_fingerprint, is_valid_peer_id, private,
    random, save,
};
pub use mux::{MuxHandle, MuxSession, MuxStream};
pub use router::CompositeRouter;
pub use store::{
    CURRENT_SCHEMA_VERSION, MAX_ENABLED_RELAYS, MAX_SHARED_WORKSPACES, MAX_STORED_RELAYS,
    PeerRecord, RelayEndpoint, RelaySelectionMode, RelaySettings, Settings, SharedWorkspace,
    canonical_relay_fp, default_relay_id, default_relay_name, default_share_id, sanitize_alias,
    validate_relay_url, validate_spki_pin_sha256,
};
pub use transport::{
    AsyncStream, BackendStatus, BoxedIo, ChannelPurpose, DialError, DialRequest, DisconnectScope,
    InboundChannel, InboundPacket, InboundPolicy, Incoming, PeerTransport, RelayNodeStatus,
    RouteKind, RoutePolicy, TransportBackend, VerifiedStream,
};

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    #[tokio::test]
    async fn pinned_mutual_tls_over_duplex() -> Result<()> {
        let a = tempfile::tempdir()?;
        let b = tempfile::tempdir()?;
        let x = PeerIdentity::load(&a.path().join("peer"))?;
        let y = PeerIdentity::load(&b.path().join("peer"))?;
        assert_eq!(x.id, PeerIdentity::load(&a.path().join("peer"))?.id);

        for valid in [true, false] {
            let (client_io, server_io) = tokio::io::duplex(64 * 1024);
            let expected = if valid { &y.id } else { &x.id };
            let (client, server) = tokio::join!(
                x.client_handshake(client_io, expected, API, std::time::Duration::from_secs(5)),
                y.server_handshake(
                    server_io,
                    Some(vec![x.id.clone()]),
                    API,
                    std::time::Duration::from_secs(5),
                ),
            );
            if valid {
                assert_eq!(client?.0, y.id);
                assert_eq!(server?.0, x.id);
            } else {
                assert!(matches!(client, Err(DialError::IdentityMismatch(_))));
                assert!(server.is_err());
            }
        }
        Ok(())
    }
}
