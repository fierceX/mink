use crate::transport::{
    BackendStatus, ChannelPurpose, DialError, DialRequest, DisconnectScope, RoutePolicy,
    TransportBackend, VerifiedStream,
};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Default)]
pub struct CompositeRouter {
    lan: Option<Arc<dyn TransportBackend>>,
    relay: Option<Arc<dyn TransportBackend>>,
}

impl CompositeRouter {
    pub fn new(
        lan: Option<Arc<dyn TransportBackend>>,
        relay: Option<Arc<dyn TransportBackend>>,
    ) -> Self {
        Self { lan, relay }
    }

    pub fn set_lan(&mut self, lan: Option<Arc<dyn TransportBackend>>) {
        self.lan = lan;
    }

    pub fn set_relay(&mut self, relay: Option<Arc<dyn TransportBackend>>) {
        self.relay = relay;
    }

    pub fn statuses(&self) -> Vec<BackendStatus> {
        let mut out = Vec::new();
        if let Some(b) = &self.lan {
            out.push(b.status());
        }
        if let Some(b) = &self.relay {
            out.push(b.status());
        }
        out
    }

    pub async fn open_stream(
        &self,
        policy: RoutePolicy,
        req: &DialRequest,
        allow_relay_for_peer: bool,
    ) -> Result<VerifiedStream, DialError> {
        match policy {
            RoutePolicy::LanOnly => {
                let Some(lan) = &self.lan else {
                    return Err(DialError::Unreachable("LAN 传输未启用".into()));
                };
                lan.open_stream(req).await
            }
            RoutePolicy::RelayOnly => {
                if !allow_relay_for_peer {
                    return Err(DialError::Unauthorized("该设备未允许经中继连接".into()));
                }
                let Some(relay) = &self.relay else {
                    return Err(DialError::Unreachable("跨网中继未启用".into()));
                };
                relay.open_stream(req).await
            }
            RoutePolicy::Auto => {
                let can_relay =
                    allow_relay_for_peer && self.relay.as_ref().is_some_and(|r| r.status().enabled);
                let mut lan_err = None;
                if let Some(lan) = &self.lan {
                    let lan_req = if can_relay && req.purpose == ChannelPurpose::Api {
                        let mut fast = req.clone();
                        fast.timeout = fast.timeout.min(Duration::from_millis(1200));
                        fast
                    } else {
                        req.clone()
                    };
                    match lan.open_stream(&lan_req).await {
                        Ok(stream) => {
                            if req.purpose == ChannelPurpose::Api
                                && let Some(relay) = &self.relay
                            {
                                relay.release_idle_outbound(&req.peer_id).await;
                            }
                            return Ok(stream);
                        }
                        Err(DialError::Unreachable(msg)) => {
                            lan_err = Some(msg);
                        }
                        // Never downgrade or fall back on identity, protocol, or auth failures.
                        Err(fatal) => return Err(fatal),
                    }
                }
                if allow_relay_for_peer
                    && let Some(relay) = &self.relay
                    && relay.status().enabled
                {
                    let relay_req = if lan_err.is_some() {
                        let mut r = req.clone();
                        r.lan_hints.clear();
                        r
                    } else {
                        req.clone()
                    };
                    return relay.open_stream(&relay_req).await;
                }
                Err(DialError::Unreachable(
                    lan_err.unwrap_or_else(|| "无可用连接路径".into()),
                ))
            }
        }
    }

    pub async fn disconnect_peer(&self, peer_id: &str, scope: DisconnectScope) {
        if let Some(lan) = &self.lan {
            lan.disconnect_peer(peer_id, scope).await;
        }
        if let Some(relay) = &self.relay {
            relay.disconnect_peer(peer_id, scope).await;
        }
    }

    pub async fn on_network_changed(&self) {
        if let Some(lan) = &self.lan {
            lan.on_network_changed().await;
        }
        if let Some(relay) = &self.relay {
            relay.on_network_changed().await;
        }
    }

    pub async fn shutdown(&self) {
        if let Some(lan) = &self.lan {
            lan.shutdown().await;
        }
        if let Some(relay) = &self.relay {
            relay.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{ChannelPurpose, RouteKind};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    struct MockBackend {
        kind: &'static str,
        calls: AtomicUsize,
        releases: AtomicUsize,
        outcome: fn() -> Result<VerifiedStream, DialError>,
    }

    #[async_trait]
    impl TransportBackend for MockBackend {
        fn kind(&self) -> &'static str {
            self.kind
        }
        fn status(&self) -> BackendStatus {
            BackendStatus {
                kind: self.kind.into(),
                enabled: true,
                connected: true,
                detail: None,
            }
        }
        async fn open_stream(&self, _req: &DialRequest) -> Result<VerifiedStream, DialError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            (self.outcome)()
        }
        async fn disconnect_peer(&self, _: &str, _: DisconnectScope) {}
        async fn release_idle_outbound(&self, _: &str) {
            self.releases.fetch_add(1, Ordering::SeqCst);
        }
        async fn on_network_changed(&self) {}
        async fn shutdown(&self) {}
    }

    fn ok_relay() -> Result<VerifiedStream, DialError> {
        let (a, _b) = tokio::io::duplex(64);
        Ok(VerifiedStream {
            remote_id: "b".repeat(64),
            purpose: ChannelPurpose::Api,
            route: RouteKind::Relay {
                provider: "mink-relay".into(),
                endpoint: "wss://relay.invalid".into(),
                relay_id: None,
                relay_name: None,
            },
            pairing_ekm: None,
            io: Box::new(a),
        })
    }

    fn req() -> DialRequest {
        DialRequest {
            peer_id: "b".repeat(64),
            purpose: ChannelPurpose::Api,
            lan_hints: vec!["192.168.1.2:9000".parse().unwrap()],
            pair_gate_token: None,
            allowed_relay_fps: None,
            transport_hints: Default::default(),
            timeout: Duration::from_secs(2),
        }
    }

    #[tokio::test]
    async fn auto_falls_back_on_unreachable_only_and_never_on_identity_mismatch() {
        let lan_unreach = Arc::new(MockBackend {
            kind: "lan",
            calls: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            outcome: || Err(DialError::Unreachable("timeout".into())),
        });
        let relay = Arc::new(MockBackend {
            kind: "mink-relay",
            calls: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            outcome: ok_relay,
        });
        let router = CompositeRouter::new(Some(lan_unreach.clone()), Some(relay.clone()));
        let stream = router
            .open_stream(RoutePolicy::Auto, &req(), true)
            .await
            .expect("should fall back to relay on Unreachable");
        assert!(matches!(stream.route, RouteKind::Relay { .. }));
        assert_eq!(lan_unreach.calls.load(Ordering::SeqCst), 1);
        assert_eq!(relay.calls.load(Ordering::SeqCst), 1);

        let lan_mismatch = Arc::new(MockBackend {
            kind: "lan",
            calls: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            outcome: || Err(DialError::IdentityMismatch("wrong pubkey".into())),
        });
        let relay2 = Arc::new(MockBackend {
            kind: "mink-relay",
            calls: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            outcome: ok_relay,
        });
        let router2 = CompositeRouter::new(Some(lan_mismatch.clone()), Some(relay2.clone()));
        let err = router2
            .open_stream(RoutePolicy::Auto, &req(), true)
            .await
            .err()
            .expect("must fail on IdentityMismatch");
        assert!(matches!(err, DialError::IdentityMismatch(_)));
        assert_eq!(lan_mismatch.calls.load(Ordering::SeqCst), 1);
        assert_eq!(relay2.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn policies_and_per_peer_relay_flag_are_enforced() {
        let lan = Arc::new(MockBackend {
            kind: "lan",
            calls: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            outcome: || Err(DialError::Unreachable("offline".into())),
        });
        let relay = Arc::new(MockBackend {
            kind: "mink-relay",
            calls: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            outcome: ok_relay,
        });
        let router = CompositeRouter::new(Some(lan.clone()), Some(relay.clone()));
        assert!(matches!(
            router.open_stream(RoutePolicy::LanOnly, &req(), true).await,
            Err(DialError::Unreachable(_))
        ));
        assert_eq!(relay.calls.load(Ordering::SeqCst), 0);
        assert!(matches!(
            router
                .open_stream(RoutePolicy::RelayOnly, &req(), false)
                .await,
            Err(DialError::Unauthorized(_))
        ));
        assert_eq!(relay.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn empty_lan_hints_still_consults_lan_backend_for_mdns_discovery() {
        fn ok_lan() -> Result<VerifiedStream, DialError> {
            let (a, _b) = tokio::io::duplex(64);
            Ok(VerifiedStream {
                remote_id: "b".repeat(64),
                purpose: ChannelPurpose::Api,
                route: RouteKind::LanDirect {
                    addr: "192.168.1.2:9000".parse().unwrap(),
                },
                pairing_ekm: None,
                io: Box::new(a),
            })
        }
        let lan = Arc::new(MockBackend {
            kind: "lan",
            calls: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            outcome: ok_lan,
        });
        let relay = Arc::new(MockBackend {
            kind: "mink-relay",
            calls: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
            outcome: ok_relay,
        });
        let router = CompositeRouter::new(Some(lan.clone()), Some(relay.clone()));
        let mut r = req();
        r.lan_hints.clear();

        let auto_stream = router
            .open_stream(RoutePolicy::Auto, &r, true)
            .await
            .expect("Auto should dial LAN even without lan_hints");
        assert!(matches!(auto_stream.route, RouteKind::LanDirect { .. }));
        assert_eq!(lan.calls.load(Ordering::SeqCst), 1);
        assert_eq!(relay.calls.load(Ordering::SeqCst), 0);
        assert_eq!(relay.releases.load(Ordering::SeqCst), 1);

        let lan_stream = router
            .open_stream(RoutePolicy::LanOnly, &r, true)
            .await
            .expect("LanOnly should dial LAN even without lan_hints");
        assert!(matches!(lan_stream.route, RouteKind::LanDirect { .. }));
        assert_eq!(lan.calls.load(Ordering::SeqCst), 2);
        assert_eq!(relay.releases.load(Ordering::SeqCst), 1);
    }
}
