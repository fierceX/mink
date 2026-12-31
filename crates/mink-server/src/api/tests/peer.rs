use super::*;
async fn call(
    r: &Router,
    m: Method,
    url: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let resp = r
        .clone()
        .oneshot(
            Request::builder()
                .method(m)
                .uri(url)
                .header("host", "127.0.0.1:3030")
                .header("content-type", "application/json")
                .header("x-mink-boot", "boot")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let code = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (code, serde_json::from_slice(&bytes).unwrap_or_default())
}
#[tokio::test]
async fn local_and_remote_are_separate() {
    let tmp = tempfile::tempdir().unwrap();
    let state = Arc::new(ApiState {
        registry: Arc::new(Registry::with_llm_backend(
            tmp.path().into(),
            "flash".into(),
            4,
            Arc::new(MockRuntimeBackend),
        )),
        cwd: tmp.path().into(),
        shutdown: tokio::sync::watch::channel(false).0,
    });
    let app = crate::peer::mount(
        api_routes(state.clone()),
        state.clone(),
        tmp.path().into(),
        3030,
    )
    .await;
    let (status, value) = call(&app, Method::GET, "/api/peers", json!(null)).await;
    assert_eq!(status, 200);
    assert_eq!(value["data"]["settings"]["enabled"], false);
    assert!(!tmp.path().join("peer").exists());
    for (header, value) in [
        ("origin", "http://other.invalid"),
        ("sec-fetch-site", "cross-site"),
        ("x-forwarded-for", "127.0.0.1"),
    ] {
        let req = Request::builder()
            .uri("/api/peers")
            .header("host", "127.0.0.1:3030")
            .header(header, value)
            .body(Body::empty())
            .unwrap();
        assert_eq!(app.clone().oneshot(req).await.unwrap().status(), 403);
    }
    let restarted = crate::peer::business(state.clone(), "new-boot".into());
    assert_eq!(
        call(&restarted, Method::POST, "/api/sessions", json!({}))
            .await
            .0,
        409
    );
    let remote = crate::peer::business(state.clone(), "boot".into());
    assert_eq!(
        call(&remote, Method::HEAD, "/api/sessions", json!(null))
            .await
            .0,
        403
    );
    for path in [
        "/api/peers",
        "/api/peers/other/proxy/api/sessions",
        "/api/config",
        "/api/workspace",
        "/api/providers",
        "/api/sessions/foo/config",
    ] {
        // Pass the scope check so the assertion exercises route selection.
        let scoped = format!("{path}?project=test");
        assert_eq!(
            call(&remote, Method::GET, &scoped, json!(null)).await.0,
            404
        );
    }
    for draft in ["../bad", "bad name", "x/y", ""] {
        assert_eq!(
            call(
                &remote,
                Method::POST,
                "/api/sessions",
                json!({"cwd":tmp.path(),"draft_id":draft})
            )
            .await
            .0,
            400
        );
    }
    let (status, v) = call(
        &remote,
        Method::POST,
        "/api/sessions",
        json!({"cwd":tmp.path(),"draft_id":"draft-123"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let id = v["data"]["id"].as_str().unwrap();
    let p = v["data"]["project_key"].as_str().unwrap();
    let url = |op: &str| format!("/api/sessions/{id}/{op}?project={p}");
    assert_eq!(
        call(&remote, Method::POST, &url("open"), json!({})).await.0,
        200
    );
    assert_eq!(
        call(
            &remote,
            Method::POST,
            &url("interrupt"),
            json!({"boot_id":"boot","generation":"old","target_turn_id":"old"})
        )
        .await
        .0,
        409
    );
    let input =
        json!({"request_id":"same","text":"test","target_turn_id":null,"attachment_ids":[]});
    let (status, first) = call(&remote, Method::POST, &url("inputs"), input.clone()).await;
    assert_eq!(status, 200, "{first}");
    let (_, second) = call(&remote, Method::POST, &url("inputs"), input).await;
    assert_eq!(first["data"]["input_id"], second["data"]["input_id"]);
    state.shutdown.send_replace(true);
    state.registry.shutdown_all().await.unwrap();
}

struct PinnedPair {
    source: mink_peer::PeerIdentity,
    destination: mink_peer::PeerIdentity,
    inbound: Router,
    stop: tokio::sync::watch::Sender<()>,
}

impl mink_peer::PeerTransport for PinnedPair {
    async fn open_stream(
        &self,
        id: &str,
    ) -> std::result::Result<mink_peer::Incoming, mink_peer::DialError> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?;
        let addr = listener
            .local_addr()
            .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?;
        let client_tcp = tokio::net::TcpStream::connect(addr)
            .await
            .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?;
        let server_tcp = listener
            .accept()
            .await
            .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?
            .0;
        let ((dst_id, client_tls), (_, server_tls)) = tokio::try_join!(
            self.source.client_handshake(
                client_tcp,
                id,
                mink_peer::API,
                std::time::Duration::from_secs(5),
            ),
            self.destination.server_handshake(
                server_tcp,
                Some(vec![self.source.id.clone()]),
                mink_peer::API,
                std::time::Duration::from_secs(5),
            )
        )?;
        let svc = hyper_util::service::TowerToHyperService::new(self.inbound.clone());
        tokio::spawn(async move {
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(hyper_util::rt::TokioIo::new(server_tls), svc)
                .await;
        });
        Ok((
            mink_peer::VerifiedStream {
                remote_id: dst_id,
                purpose: mink_peer::ChannelPurpose::Api,
                route: mink_peer::RouteKind::LanDirect { addr },
                pairing_ekm: None,
                io: Box::new(client_tls),
            },
            self.stop.subscribe(),
        ))
    }
}

#[tokio::test]
async fn tls_proxy_streams_target_snapshot_and_reconciles_input() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = Arc::new(ApiState {
        registry: Arc::new(Registry::with_llm_backend(
            tmp.path().into(),
            "flash".into(),
            4,
            Arc::new(MockRuntimeBackend),
        )),
        cwd: tmp.path().into(),
        shutdown: tokio::sync::watch::channel(false).0,
    });
    let wire = PinnedPair {
        source: mink_peer::PeerIdentity::load(&tmp.path().join("source"))?,
        destination: mink_peer::PeerIdentity::load(&tmp.path().join("destination"))?,
        inbound: crate::peer::business(state.clone(), "boot".into()),
        stop: tokio::sync::watch::channel(()).0,
    };
    let status = Request::builder()
        .uri(format!("/api/peers/{}/status?probe=1", wire.destination.id))
        .body(Body::empty())?;
    assert_eq!(crate::peer::forward(&wire, status).await?.status(), 200);
    let send = |path: String, body: Option<serde_json::Value>| {
        let req = Request::builder()
            .uri(format!(
                "/api/peers/{}/proxy/api/sessions{path}",
                wire.destination.id
            ))
            .method(if body.is_some() {
                Method::POST
            } else {
                Method::GET
            })
            .header("content-type", "application/json")
            .header("x-mink-boot", "boot")
            .body(Body::from(body.map(|v| v.to_string()).unwrap_or_default()))
            .unwrap();
        crate::peer::forward(&wire, req)
    };
    let create = send(
        String::new(),
        Some(json!({"cwd":tmp.path(),"draft_id":"draft-456"})),
    )
    .await?;
    assert_eq!(create.status(), 200);
    let value: serde_json::Value =
        serde_json::from_slice(&create.into_body().collect().await?.to_bytes())?;
    let id = value["data"]["id"].as_str().unwrap();
    let project = value["data"]["project_key"].as_str().unwrap();
    let op = |path: &str| format!("/{id}/{path}?project={project}");
    assert_eq!(send(op("open"), Some(json!({}))).await?.status(), 200);
    let stream = send(op("stream") + "&snapshot=true", None).await?;
    assert_eq!(
        stream.headers()["content-type"],
        "text/event-stream; charset=utf-8"
    );
    let mut stream = stream.into_body();
    assert_eq!(send(op("model"), None).await?.status(), 200);
    assert_eq!(
        send(op("model"), Some(json!({"model":"flash"})))
            .await?
            .status(),
        200
    );
    assert_eq!(
        call(
            &wire.inbound,
            Method::POST,
            &format!("/api/sessions{}", op("files")),
            json!({})
        )
        .await
        .0,
        405
    );
    std::fs::write(tmp.path().join("demo.txt"), "peer text")?;
    let text = send(op("files") + "&path=demo.txt&raw=true", None).await?;
    assert_eq!(text.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(text.into_body().collect().await?.to_bytes(), "peer text");
    let frame = tokio::time::timeout(std::time::Duration::from_secs(5), stream.frame())
        .await?
        .unwrap()?
        .into_data()
        .unwrap();
    assert!(std::str::from_utf8(&frame)?.contains("session_snapshot"));
    assert_eq!(
        send(
            op("inputs"),
            Some(json!({"text":"one","request_id":"r1","target_turn_id":null,"attachment_ids":[]}))
        )
        .await?
        .status(),
        200
    );
    let receipt = send(op("inputs") + "&request_id=r1", None).await?;
    let body: serde_json::Value =
        serde_json::from_slice(&receipt.into_body().collect().await?.to_bytes())?;
    assert_eq!(body["data"][0]["input_id"], "r1");
    drop(stream);
    state.shutdown.send_replace(true);
    state.registry.shutdown_all().await?;
    Ok(())
}

#[tokio::test]
async fn tiered_admission_reserves_control_under_saturated_streams() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let src = mink_peer::PeerIdentity::load(&tmp.path().join("src"))?;
    let dst = mink_peer::PeerIdentity::load(&tmp.path().join("dst"))?;
    let peer_dir = tmp.path().join("hub_b");
    std::fs::create_dir_all(&peer_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&peer_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let settings = mink_peer::Settings {
        self_id: dst.id.clone(),
        enabled: true,
        allow_incoming: true,
        peers: std::collections::BTreeMap::from([(
            src.id.clone(),
            mink_peer::PeerRecord {
                alias: "a".into(),
                allow_control: false,
                allow_remote_exec: false,
                allowed_share_ids: None,
                allow_relay: true,
                addr: Some("127.0.0.1:1".parse().unwrap()),
                transport_hints: Default::default(),
            },
        )]),
        ..Default::default()
    };
    mink_peer::save(
        &peer_dir.join("peers.json"),
        &serde_json::to_vec(&settings)?,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            peer_dir.join("peers.json"),
            std::fs::Permissions::from_mode(0o600),
        )?;
    }
    let (b, _rx_b) = mink_peer::PeerHub::new(peer_dir)?;
    let listener = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await?);
    let addr = listener.local_addr()?;

    struct HubFeedTransport {
        src: mink_peer::PeerIdentity,
        dst: mink_peer::PeerIdentity,
        addr: std::net::SocketAddr,
        listener: Arc<tokio::net::TcpListener>,
        tx: tokio::sync::mpsc::Sender<mink_peer::Incoming>,
        stop: tokio::sync::watch::Sender<()>,
    }
    impl mink_peer::PeerTransport for HubFeedTransport {
        async fn open_stream(
            &self,
            id: &str,
        ) -> std::result::Result<mink_peer::Incoming, mink_peer::DialError> {
            let client_tcp = tokio::net::TcpStream::connect(self.addr)
                .await
                .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?;
            let server_tcp = self
                .listener
                .accept()
                .await
                .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?
                .0;
            let ((dst_id, client_tls), (src_id, server_tls)) = tokio::try_join!(
                self.src.client_handshake(
                    client_tcp,
                    id,
                    mink_peer::API,
                    std::time::Duration::from_secs(5),
                ),
                self.dst.server_handshake(
                    server_tcp,
                    Some(vec![self.src.id.clone()]),
                    mink_peer::API,
                    std::time::Duration::from_secs(5),
                )
            )?;
            self.tx
                .send((
                    mink_peer::VerifiedStream {
                        remote_id: src_id,
                        purpose: mink_peer::ChannelPurpose::Api,
                        route: mink_peer::RouteKind::LanDirect { addr: self.addr },
                        pairing_ekm: None,
                        io: Box::new(server_tls),
                    },
                    self.stop.subscribe(),
                ))
                .await
                .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?;
            Ok((
                mink_peer::VerifiedStream {
                    remote_id: dst_id,
                    purpose: mink_peer::ChannelPurpose::Api,
                    route: mink_peer::RouteKind::LanDirect { addr: self.addr },
                    pairing_ekm: None,
                    io: Box::new(client_tls),
                },
                self.stop.subscribe(),
            ))
        }
    }

    let (tx, rx_feed) = tokio::sync::mpsc::channel(32);
    let state = Arc::new(ApiState {
        registry: Arc::new(Registry::with_llm_backend(
            tmp.path().join("r2"),
            "flash".into(),
            4,
            Arc::new(MockRuntimeBackend),
        )),
        cwd: tmp.path().into(),
        shutdown: tokio::sync::watch::channel(false).0,
    });
    crate::peer::spawn_inbound(b.clone(), rx_feed, state.clone(), "boot".into(), false);
    let transport = HubFeedTransport {
        src,
        dst: dst.clone(),
        addr,
        listener,
        tx,
        stop: tokio::sync::watch::channel(()).0,
    };

    // Unauthorized peer receives 403 deterministically.
    let unauth_resp = crate::peer::forward(
        &transport,
        Request::builder()
            .uri(format!("/api/peers/{}/status", dst.id))
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(unauth_resp.status(), 403);

    // Enable allow_control on disk and reload settings into b? Wait: configure(None) checks LAN!
    // Let's write a helper or test with `allow_control: true` on a second hub `b_auth`!
    drop(b);
    let peer_dir_auth = tmp.path().join("hub_b_auth");
    std::fs::create_dir_all(&peer_dir_auth)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&peer_dir_auth, std::fs::Permissions::from_mode(0o700))?;
    }
    let mut settings_auth = settings;
    settings_auth
        .peers
        .get_mut(&transport.src.id)
        .unwrap()
        .allow_control = true;
    mink_peer::save(
        &peer_dir_auth.join("peers.json"),
        &serde_json::to_vec(&settings_auth)?,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            peer_dir_auth.join("peers.json"),
            std::fs::Permissions::from_mode(0o600),
        )?;
    }
    let (b_auth, _rx_unused) = mink_peer::PeerHub::new(peer_dir_auth)?;
    let (tx_auth, rx_auth) = tokio::sync::mpsc::channel(32);
    crate::peer::spawn_inbound(b_auth.clone(), rx_auth, state.clone(), "boot".into(), false);
    let transport_auth = HubFeedTransport {
        src: transport.src,
        dst: dst.clone(),
        addr: transport.addr,
        listener: transport.listener,
        tx: tx_auth,
        stop: tokio::sync::watch::channel(()).0,
    };

    // Create & open a session on B via A.
    let created = crate::peer::forward(
        &transport_auth,
        Request::builder()
            .method(Method::POST)
            .uri(format!("/api/peers/{}/proxy/api/sessions", dst.id))
            .header("content-type", "application/json")
            .header("x-mink-boot", "boot")
            .body(Body::from(
                json!({"cwd":tmp.path(),"draft_id":"tier-test"}).to_string(),
            ))?,
    )
    .await?;
    assert_eq!(created.status(), 200);
    let created_json: serde_json::Value =
        serde_json::from_slice(&created.into_body().collect().await?.to_bytes())?;
    let id = created_json["data"]["id"].as_str().unwrap();
    let project = created_json["data"]["project_key"].as_str().unwrap();
    assert_eq!(
        crate::peer::forward(
            &transport_auth,
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/api/peers/{}/proxy/api/sessions/{id}/open?project={project}",
                    dst.id
                ))
                .header("x-mink-boot", "boot")
                .body(Body::empty())?,
        )
        .await?
        .status(),
        200
    );

    // Hold 8 SSE streams open simultaneously (per-peer business cap).
    let mut streams = Vec::new();
    for _ in 0..8 {
        let resp = crate::peer::forward(
            &transport_auth,
            Request::builder()
                .uri(format!(
                    "/api/peers/{}/proxy/api/sessions/{id}/stream?project={project}&snapshot=true",
                    dst.id
                ))
                .body(Body::empty())?,
        )
        .await?;
        assert_eq!(resp.status(), 200);
        streams.push(resp.into_body());
    }

    // 9th normal business request from same peer hits 429 cap.
    let ninth = crate::peer::forward(
        &transport_auth,
        Request::builder()
            .uri(format!("/api/peers/{}/proxy/api/sessions", dst.id))
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(ninth.status(), 429);

    // Reserved control slots still allow /status and /interrupt!
    let status = crate::peer::forward(
        &transport_auth,
        Request::builder()
            .uri(format!("/api/peers/{}/status", dst.id))
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(status.status(), 200);
    let interrupt = crate::peer::forward(
        &transport_auth,
        Request::builder()
            .method(Method::POST)
            .uri(format!(
                "/api/peers/{}/proxy/api/sessions/{id}/interrupt?project={project}",
                dst.id
            ))
            .header("content-type", "application/json")
            .header("x-mink-boot", "boot")
            .body(Body::from(
                json!({"boot_id":"boot","generation":"stale","target_turn_id":"t1"}).to_string(),
            ))?,
    )
    .await?;
    assert_eq!(interrupt.status(), 409);

    drop(streams);
    state.shutdown.send_replace(true);
    state.registry.shutdown_all().await?;
    Ok(())
}

#[cfg(feature = "peer-relay")]
#[tokio::test]
async fn relay_only_v2_pairing_mux_stream_revocation_and_reconnect() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let (a, _) = mink_peer::PeerHub::new(tmp.path().join("a"))?;
    let (b, rx_b) = mink_peer::PeerHub::new(tmp.path().join("b"))?;
    let aid = mink_peer::PeerIdentity::load(&tmp.path().join("a"))?.id;
    let bid = mink_peer::PeerIdentity::load(&tmp.path().join("b"))?.id;

    let relay = mink_relay::RelayServer::bind(mink_relay::RelayServerConfig {
        bind: "127.0.0.1:0".parse()?,
        allow_peers: vec![aid.clone(), bid.clone()],
        tokens: vec!["relay-secret".into()],
        ..Default::default()
    })
    .await?;
    let relay_addr = relay.local_addr();
    let relay_url = format!("ws://{relay_addr}");

    for h in [&a, &b] {
        h.configure(Some(mink_peer::Settings {
            enabled: true,
            allow_incoming: true,
            ip: None, // No LAN interface — relay-only!
            route_policy: mink_peer::RoutePolicy::RelayOnly,
            relay: mink_peer::RelaySettings {
                enabled: true,
                provider: "mink-relay".into(),
                allow_incoming: true,
                url: relay_url.clone(),
                token: "relay-secret".into(),
                spki_pin_sha256: None,
                extra: Default::default(),
                ..Default::default()
            },
            ..Default::default()
        }))
        .await?;
    }

    // Verify public_view never exposes token.
    let list_a = a.list().await;
    assert_eq!(list_a["settings"]["relay"]["has_token"], true);
    assert!(list_a["settings"]["relay"].get("token").is_none());
    assert!(!list_a.to_string().contains("relay-secret"));

    // Test relay probe works.
    let latency = a.test_relay(None).await?;
    assert!(latency < 5000);

    // Wait until both hubs are connected to the relay.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let la = a.list().await;
            let lb = b.list().await;
            let a_ok = la["backends"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|x| x["kind"] == "mink-relay" && x["connected"] == true)
            });
            let b_ok = lb["backends"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|x| x["kind"] == "mink-relay" && x["connected"] == true)
            });
            if a_ok && b_ok {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;

    let state = Arc::new(ApiState {
        registry: Arc::new(Registry::with_llm_backend(
            tmp.path().into(),
            "flash".into(),
            4,
            Arc::new(MockRuntimeBackend),
        )),
        cwd: tmp.path().into(),
        shutdown: tokio::sync::watch::channel(false).0,
    });
    crate::peer::spawn_inbound(b.clone(), rx_b, state.clone(), "boot-r".into(), false);

    // Cross-network fingerprint-bound mink-pair-v2 pairing over relay only.
    let code = b.invite().await?;
    assert!(code.starts_with("mink-pair-v2."));
    let pair_task = tokio::spawn({
        let a = a.clone();
        let code = code.clone();
        async move { a.pair(&code, None).await }
    });
    let (pending_id, digits_b, route_b) =
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let p = b.list().await["pending"].clone();
                if let Some(id) = p["id"].as_str() {
                    break (
                        id.to_owned(),
                        p["digits"].as_str().unwrap().to_owned(),
                        p["route"].as_str().unwrap().to_owned(),
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await?;
    assert_eq!(route_b, "relay");
    let digits_a = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(d) = a.list().await["pending"]["digits"].as_str() {
                break d.to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;
    assert_eq!(digits_a, digits_b);
    b.decide(&pending_id, true).await?;
    pair_task.await??;
    assert!(a.settings().await.peers[&bid].addr.is_none());
    assert!(!b.authorized(&aid).await);

    // Before authorization: status returns 403 (not_sent or unauthorized).
    let unauth = crate::peer::forward(
        &a,
        Request::builder()
            .uri(format!("/api/peers/{bid}/status"))
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(unauth.status(), 403);

    // Authorize A on B.
    let mut sb = b.settings().await;
    sb.peers.get_mut(&aid).unwrap().allow_control = true;
    b.configure(Some(sb)).await?;

    // Status over muxed relay reports route.kind == "relay".
    let status_resp = crate::peer::forward(
        &a,
        Request::builder()
            .uri(format!("/api/peers/{bid}/status"))
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(status_resp.status(), 200);
    let status_json: serde_json::Value =
        serde_json::from_slice(&status_resp.into_body().collect().await?.to_bytes())?;
    assert_eq!(status_json["data"]["route"]["kind"], "relay");

    // Create, open, stream SSE, post input, read receipt, and interrupt over the SAME muxed tunnel.
    let created = crate::peer::forward(
        &a,
        Request::builder()
            .method(Method::POST)
            .uri(format!("/api/peers/{bid}/proxy/api/sessions"))
            .header("content-type", "application/json")
            .header("x-mink-boot", "boot-r")
            .body(Body::from(
                json!({"cwd":tmp.path(),"draft_id":"relay-s1"}).to_string(),
            ))?,
    )
    .await?;
    assert_eq!(created.status(), 200);
    let created_json: serde_json::Value =
        serde_json::from_slice(&created.into_body().collect().await?.to_bytes())?;
    let id = created_json["data"]["id"].as_str().unwrap();
    let project = created_json["data"]["project_key"].as_str().unwrap();
    let op = |suffix: &str| {
        format!("/api/peers/{bid}/proxy/api/sessions/{id}/{suffix}?project={project}")
    };

    assert_eq!(
        crate::peer::forward(
            &a,
            Request::builder()
                .method(Method::POST)
                .uri(op("open"))
                .header("x-mink-boot", "boot-r")
                .body(Body::empty())?,
        )
        .await?
        .status(),
        200
    );

    let sse_resp = crate::peer::forward(
        &a,
        Request::builder()
            .uri(op("stream") + "&snapshot=true")
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(sse_resp.status(), 200);
    let mut sse_body = sse_resp.into_body();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(5), sse_body.frame())
        .await?
        .unwrap()?
        .into_data()
        .unwrap();
    assert!(std::str::from_utf8(&frame)?.contains("session_snapshot"));

    assert_eq!(
        crate::peer::forward(
            &a,
            Request::builder()
                .method(Method::POST)
                .uri(op("inputs"))
                .header("content-type", "application/json")
                .header("x-mink-boot", "boot-r")
                .body(Body::from(
                    json!({"text":"hello relay","request_id":"relay-r1","target_turn_id":null,"attachment_ids":[]}).to_string()
                ))?,
        )
        .await?
        .status(),
        200
    );
    let receipt = crate::peer::forward(
        &a,
        Request::builder()
            .uri(op("inputs") + "&request_id=relay-r1")
            .body(Body::empty())?,
    )
    .await?;
    let receipt_json: serde_json::Value =
        serde_json::from_slice(&receipt.into_body().collect().await?.to_bytes())?;
    assert_eq!(receipt_json["data"][0]["input_id"], "relay-r1");

    // Probing relay connectivity while live must NOT evict either peer from the relay.
    let _ = a.test_relay(None).await?;
    let _ = b.test_relay(None).await?;
    // Changing route_policy / relay.allow_incoming stays on the fast path without dropping SSE or mux.
    let mut sb_policy = b.settings().await;
    sb_policy.route_policy = mink_peer::RoutePolicy::Auto;
    b.configure(Some(sb_policy)).await?;
    let still_ok = crate::peer::forward(
        &a,
        Request::builder()
            .uri(format!("/api/peers/{bid}/status"))
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(still_ok.status(), 200);

    // Revoking allow_control closes active muxed SSE immediately.
    let mut sb = b.settings().await;
    sb.peers.get_mut(&aid).unwrap().allow_control = false;
    b.configure(Some(sb)).await?;
    let closed_frame = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match sse_body.frame().await {
                None | Some(Err(_)) => break true,
                Some(Ok(_)) => continue,
            }
        }
    })
    .await?;
    assert!(closed_frame);

    // Relay server restart & reconnect recovery.
    relay.shutdown().await;
    let relay2 = mink_relay::RelayServer::bind(mink_relay::RelayServerConfig {
        bind: relay_addr,
        allow_peers: vec![aid.clone(), bid.clone()],
        tokens: vec!["relay-secret".into()],
        ..Default::default()
    })
    .await?;
    a.on_network_changed().await;
    b.on_network_changed().await;
    let mut sb = b.settings().await;
    sb.peers.get_mut(&aid).unwrap().allow_control = true;
    b.configure(Some(sb)).await?;

    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        loop {
            let resp = crate::peer::forward(
                &a,
                Request::builder()
                    .uri(format!("/api/peers/{bid}/status"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
            if resp.status() == 200 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await?;

    a.close().await;
    b.close().await;
    relay2.shutdown().await;
    state.shutdown.send_replace(true);
    state.registry.shutdown_all().await?;
    Ok(())
}

#[cfg(feature = "peer-lan")]
#[tokio::test]
async fn status_exchange_records_lan_addrs_and_auto_mode_configures_without_ip()
-> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = Arc::new(ApiState {
        registry: Arc::new(Registry::with_llm_backend(
            tmp.path().into(),
            "flash".into(),
            4,
            Arc::new(MockRuntimeBackend),
        )),
        cwd: tmp.path().into(),
        shutdown: tokio::sync::watch::channel(false).0,
    });
    let (app, shutdown) = crate::peer::mount_managed(
        api_routes(state.clone()),
        state.clone(),
        tmp.path().into(),
        3030,
    )
    .await;

    // Enabling without specifying any IP succeeds in auto mode (`ip: null`).
    let (status, cfg_resp) = call(
        &app,
        Method::PATCH,
        "/api/peers/local",
        json!({ "enabled": true }),
    )
    .await;
    assert_eq!(status, 200, "{cfg_resp}");
    assert_eq!(cfg_resp["data"]["settings"]["enabled"], true);
    assert!(cfg_resp["data"]["settings"]["ip"].is_null());

    // Passing explicit `ip: null` keeps/resets auto mode.
    let (status2, cfg_resp2) = call(
        &app,
        Method::PATCH,
        "/api/peers/local",
        json!({ "ip": "127.0.0.1" }),
    )
    .await;
    assert_eq!(status2, 200, "{cfg_resp2}");
    assert_eq!(cfg_resp2["data"]["settings"]["ip"], "127.0.0.1");
    let (status3, cfg_resp3) = call(
        &app,
        Method::PATCH,
        "/api/peers/local",
        json!({ "ip": null }),
    )
    .await;
    assert_eq!(status3, 200, "{cfg_resp3}");
    assert!(cfg_resp3["data"]["settings"]["ip"].is_null());
    shutdown.close().await;

    // `forward()` records `lan_addrs` returned by `/status` via `PeerTransport::record_lan_hints`.
    struct RecordingTransport {
        source: mink_peer::PeerIdentity,
        destination: mink_peer::PeerIdentity,
        inbound: Router,
        recorded: tokio::sync::Mutex<Vec<(String, Vec<std::net::SocketAddr>)>>,
        stop: tokio::sync::watch::Sender<()>,
    }

    impl mink_peer::PeerTransport for RecordingTransport {
        async fn open_stream(
            &self,
            id: &str,
        ) -> std::result::Result<mink_peer::Incoming, mink_peer::DialError> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?;
            let addr = listener
                .local_addr()
                .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?;
            let client_tcp = tokio::net::TcpStream::connect(addr)
                .await
                .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?;
            let server_tcp = listener
                .accept()
                .await
                .map_err(|e| mink_peer::DialError::Unreachable(e.to_string()))?
                .0;
            let ((dst_id, client_tls), (_, server_tls)) = tokio::try_join!(
                self.source.client_handshake(
                    client_tcp,
                    id,
                    mink_peer::API,
                    std::time::Duration::from_secs(5),
                ),
                self.destination.server_handshake(
                    server_tcp,
                    Some(vec![self.source.id.clone()]),
                    mink_peer::API,
                    std::time::Duration::from_secs(5),
                )
            )?;
            let svc = hyper_util::service::TowerToHyperService::new(self.inbound.clone());
            tokio::spawn(async move {
                let _ = hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .serve_connection(hyper_util::rt::TokioIo::new(server_tls), svc)
                    .await;
            });
            Ok((
                mink_peer::VerifiedStream {
                    remote_id: dst_id,
                    purpose: mink_peer::ChannelPurpose::Api,
                    route: mink_peer::RouteKind::Relay {
                        provider: "mink-relay".into(),
                        endpoint: "wss://relay.invalid".into(),
                        relay_id: None,
                        relay_name: None,
                    },
                    pairing_ekm: None,
                    io: Box::new(client_tls),
                },
                self.stop.subscribe(),
            ))
        }

        async fn record_lan_hints(&self, peer_id: &str, addrs: Vec<std::net::SocketAddr>) {
            self.recorded.lock().await.push((peer_id.to_owned(), addrs));
        }
    }

    let (hub_dst, _) = mink_peer::PeerHub::new(tmp.path().join("hub-dst"))?;
    hub_dst
        .configure(Some(mink_peer::Settings {
            enabled: true,
            allow_incoming: true,
            ..Default::default()
        }))
        .await?;
    let expected_addrs = hub_dst.local_lan_api_addrs().await;
    let dst_id = hub_dst.settings().await.self_id;
    let dst_identity = mink_peer::PeerIdentity::load(&tmp.path().join("hub-dst"))?;
    let src_identity = mink_peer::PeerIdentity::load(&tmp.path().join("hub-src"))?;
    let transport = RecordingTransport {
        source: src_identity,
        destination: dst_identity,
        inbound: crate::peer::business_with_hub(
            state.clone(),
            "boot-h".into(),
            Some(hub_dst.clone()),
        ),
        recorded: tokio::sync::Mutex::new(Vec::new()),
        stop: tokio::sync::watch::channel(()).0,
    };

    let resp = crate::peer::forward(
        &transport,
        Request::builder()
            .uri(format!("/api/peers/{dst_id}/status"))
            .body(Body::empty())?,
    )
    .await?;
    assert_eq!(resp.status(), 200);
    let recorded = transport.recorded.lock().await.clone();
    if expected_addrs.is_empty() {
        assert!(recorded.is_empty());
    } else {
        assert_eq!(recorded, vec![(dst_id, expected_addrs)]);
    }

    hub_dst.close().await;
    state.shutdown.send_replace(true);
    state.registry.shutdown_all().await?;
    Ok(())
}

#[cfg(feature = "peer-relay")]
#[tokio::test]
async fn decision_grant_control_and_alias_sanitization_via_http() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = Arc::new(ApiState {
        registry: Arc::new(Registry::with_llm_backend(
            tmp.path().into(),
            "flash".into(),
            4,
            Arc::new(MockRuntimeBackend),
        )),
        cwd: tmp.path().into(),
        shutdown: tokio::sync::watch::channel(false).0,
    });
    let (app, shutdown) = crate::peer::mount_managed(
        api_routes(state.clone()),
        state.clone(),
        tmp.path().into(),
        3030,
    )
    .await;

    let (hub_a, _) = mink_peer::PeerHub::new(tmp.path().join("a"))?;
    let aid = mink_peer::PeerIdentity::load(&tmp.path().join("a"))?.id;
    let bid = mink_peer::PeerIdentity::load(&tmp.path().join("peer"))?.id;

    let relay = mink_relay::RelayServer::bind(mink_relay::RelayServerConfig {
        bind: "127.0.0.1:0".parse()?,
        allow_peers: vec![aid.clone(), bid.clone()],
        tokens: vec!["tok".into()],
        ..Default::default()
    })
    .await?;
    let relay_url = format!("ws://{}", relay.local_addr());

    let (s, resp) = call(
        &app,
        Method::PATCH,
        "/api/peers/local",
        json!({
            "enabled": true,
            "allow_incoming": false,
            "route_policy": "relay_only",
            "relay": { "enabled": true, "allow_incoming": false, "url": relay_url, "token": "tok" }
        }),
    )
    .await;
    assert_eq!(s, 200, "{resp}");

    hub_a
        .configure(Some(mink_peer::Settings {
            enabled: true,
            allow_incoming: false,
            route_policy: mink_peer::RoutePolicy::RelayOnly,
            relay: mink_peer::RelaySettings {
                enabled: true,
                provider: "mink-relay".into(),
                allow_incoming: false,
                url: relay_url,
                token: "tok".into(),
                spki_pin_sha256: None,
                extra: Default::default(),
                ..Default::default()
            },
            ..Default::default()
        }))
        .await?;
    hub_a
        .set_local_device_name(Some("My-Harmony-Phone".into()))
        .await;

    // Wait for both relay control connections to authenticate.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (_, la) = call(&app, Method::GET, "/api/peers", json!(null)).await;
            let lb = hub_a.list().await;
            let a_ok = la["data"]["backends"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|x| x["kind"] == "mink-relay" && x["connected"] == true)
            });
            let b_ok = lb["backends"].as_array().is_some_and(|arr| {
                arr.iter()
                    .any(|x| x["kind"] == "mink-relay" && x["connected"] == true)
            });
            if a_ok && b_ok {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;

    let (inv_status, inv_body) = call(&app, Method::POST, "/api/peers/invite", json!({})).await;
    assert_eq!(inv_status, 200, "{inv_body}");
    let code = inv_body["data"]["code"].as_str().unwrap().to_owned();
    let pair_task = tokio::spawn({
        let hub_a = hub_a.clone();
        async move { hub_a.pair(&code, None).await }
    });

    let pending_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (_, body) = call(&app, Method::GET, "/api/peers/pairing", json!(null)).await;
            if let Some(id) = body["data"]["pending"]["id"].as_str() {
                assert_eq!(body["data"]["pending"]["peer_name"], "My-Harmony-Phone");
                break id.to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;

    let (dec_status, dec_body) = call(
        &app,
        Method::POST,
        "/api/peers/pairing/decision",
        json!({ "id": pending_id, "approve": true, "grant_control": true }),
    )
    .await;
    assert_eq!(dec_status, 200, "{dec_body}");
    pair_task.await??;

    let (_, list_after) = call(&app, Method::GET, "/api/peers", json!(null)).await;
    assert_eq!(list_after["data"]["settings"]["allow_incoming"], true);
    assert_eq!(
        list_after["data"]["settings"]["relay"]["allow_incoming"],
        true
    );
    assert_eq!(
        list_after["data"]["settings"]["peers"][&aid]["alias"],
        "My-Harmony-Phone"
    );
    assert_eq!(
        list_after["data"]["settings"]["peers"][&aid]["allow_control"],
        true
    );

    // Blank alias is rejected with 400; valid alias strips control chars.
    let (bad_alias, _) = call(
        &app,
        Method::PATCH,
        &format!("/api/peers/{aid}"),
        json!({ "alias": "   \n\t  " }),
    )
    .await;
    assert_eq!(bad_alias, 400);

    let (ok_alias, _) = call(
        &app,
        Method::PATCH,
        &format!("/api/peers/{aid}"),
        json!({ "alias": "  Office\nMac  " }),
    )
    .await;
    assert_eq!(ok_alias, 200);
    let (_, list_renamed) = call(&app, Method::GET, "/api/peers", json!(null)).await;
    assert_eq!(
        list_renamed["data"]["settings"]["peers"][&aid]["alias"],
        "Office Mac"
    );

    // Malformed SPKI pin returns 400 without persisting; valid 64-hex uppercase normalizes to lowercase.
    for bad_pin in ["not-hex", "aa:bb:cc", "abcd"] {
        let (bad_status, _) = call(
            &app,
            Method::PATCH,
            "/api/peers/local",
            json!({ "relay": { "spki_pin_sha256": bad_pin } }),
        )
        .await;
        assert_eq!(bad_status, 400);
        let (test_bad, _) = call(
            &app,
            Method::POST,
            "/api/peers/relay/test",
            json!({ "spki_pin_sha256": bad_pin }),
        )
        .await;
        assert_eq!(test_bad, 400);
    }
    let valid_pin = "AB".repeat(32);
    let (pin_status, pin_body) = call(
        &app,
        Method::PATCH,
        "/api/peers/local",
        json!({ "relay": { "spki_pin_sha256": valid_pin } }),
    )
    .await;
    assert_eq!(pin_status, 200, "{pin_body}");
    assert_eq!(
        pin_body["data"]["settings"]["relay"]["spki_pin_sha256"],
        "ab".repeat(32)
    );

    for (patch, expected) in [
        (json!({}), json!("ab".repeat(32))),
        (json!({"spki_pin_sha256": null}), json!(null)),
    ] {
        let (status, body) = call(
            &app,
            Method::PATCH,
            "/api/peers/local",
            json!({"relay": patch}),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(
            body["data"]["settings"]["relay"]["spki_pin_sha256"],
            expected
        );
    }
    hub_a.close().await;
    shutdown.close().await;
    relay.shutdown().await;
    state.shutdown.send_replace(true);
    state.registry.shutdown_all().await?;
    Ok(())
}

#[cfg(feature = "peer-relay")]
#[tokio::test]
async fn multi_relay_preferred_failover_intersection_and_anti_lockout_commit_rollback()
-> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let state = Arc::new(ApiState {
        registry: Arc::new(Registry::with_llm_backend(
            tmp.path().into(),
            "flash".into(),
            4,
            Arc::new(MockRuntimeBackend),
        )),
        cwd: tmp.path().into(),
        shutdown: tokio::sync::watch::channel(false).0,
    });

    std::fs::create_dir_all(tmp.path().join("home-a"))?;
    std::fs::create_dir_all(tmp.path().join("home-b"))?;
    // Local device A mounted with full HTTP routes.
    let (app_a, shutdown_a) = crate::peer::mount_managed(
        api_routes(state.clone()),
        state.clone(),
        tmp.path().join("home-a"),
        3030,
    )
    .await;
    let aid = mink_peer::PeerIdentity::load(&tmp.path().join("home-a/peer"))?.id;

    // Remote device B with custom short commit timeout (400ms) for rollback fault testing.
    let (hub_b, rx_b) = mink_peer::PeerHub::new(tmp.path().join("home-b/peer"))?;
    let bid = mink_peer::PeerIdentity::load(&tmp.path().join("home-b/peer"))?.id;
    let relay_mgr_b = crate::peer::relays::RelayManager::with_commit_timeout(
        hub_b.clone(),
        Default::default(),
        std::time::Duration::from_millis(400),
    );
    crate::peer::spawn_inbound_with_relays(
        hub_b.clone(),
        rx_b,
        state.clone(),
        "boot-b".into(),
        relay_mgr_b.clone(),
        false,
    );

    // Start two independent mink-relay servers R1 and R2.
    let r1 = mink_relay::RelayServer::bind(mink_relay::RelayServerConfig {
        bind: "127.0.0.1:0".parse()?,
        allow_peers: vec![aid.clone(), bid.clone()],
        tokens: vec!["tok-r1".into()],
        ..Default::default()
    })
    .await?;
    let r2 = mink_relay::RelayServer::bind(mink_relay::RelayServerConfig {
        bind: "127.0.0.1:0".parse()?,
        allow_peers: vec![aid.clone(), bid.clone()],
        tokens: vec!["tok-r2".into()],
        ..Default::default()
    })
    .await?;
    // R3 is connected ONLY on B (NOT on A) to verify dual-end intersection rejects disabling R1!
    let r3 = mink_relay::RelayServer::bind(mink_relay::RelayServerConfig {
        bind: "127.0.0.1:0".parse()?,
        allow_peers: vec![bid.clone()],
        tokens: vec!["tok-r3".into()],
        ..Default::default()
    })
    .await?;
    let url_r1 = format!("ws://{}", r1.local_addr());
    let url_r2 = format!("ws://{}", r2.local_addr());
    let url_r3 = format!("ws://{}", r3.local_addr());

    // Configure A via new multi-relay REST API: add R1 and R2, set Preferred -> R1.
    let (st, c1) = call(
        &app_a,
        Method::POST,
        "/api/peers/relays",
        json!({ "name": "Primary R1", "url": url_r1, "token": "tok-r1", "enabled": true, "set_preferred": true }),
    )
    .await;
    assert_eq!(st, 200, "{c1}");
    let r1_id = c1["data"]["created_id"].as_str().unwrap().to_owned();

    let (st, c2) = call(
        &app_a,
        Method::POST,
        "/api/peers/relays",
        json!({ "name": "Backup R2", "url": url_r2, "token": "tok-r2", "enabled": true }),
    )
    .await;
    assert_eq!(st, 200, "{c2}");
    let r2_id = c2["data"]["created_id"].as_str().unwrap().to_owned();

    let (st, pol) = call(
        &app_a,
        Method::PATCH,
        "/api/peers/relays/policy",
        json!({
            "enabled": true,
            "allow_incoming": true,
            "route_policy": "relay_only",
            "mode": "preferred",
            "preferred_id": r1_id,
        }),
    )
    .await;
    assert_eq!(st, 200, "{pol}");

    // Configure B initially with R1 + an exclusive disabled relay R_excl (to verify Upsert never deletes it).
    let mut sb = mink_peer::Settings {
        enabled: true,
        allow_incoming: true,
        route_policy: mink_peer::RoutePolicy::RelayOnly,
        relay: mink_peer::RelaySettings {
            enabled: true,
            allow_incoming: true,
            mode: mink_peer::RelaySelectionMode::Preferred,
            ..Default::default()
        },
        ..Default::default()
    };
    let (b_r1_id, _) =
        sb.relay
            .upsert_by_url(Some("B-R1"), &url_r1, Some(true), Some("tok-r1"), None)?;
    sb.relay.preferred_id = Some(b_r1_id.clone());
    sb.relay.upsert_by_url(
        Some("B-Exclusive"),
        &url_r3,
        Some(true),
        Some("tok-r3"),
        None,
    )?;
    hub_b.configure(Some(sb)).await?;

    // Wait for A (R1+R2) and B (R1+R3) to connect.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (_, ra) = call(&app_a, Method::GET, "/api/peers/relays", json!(null)).await;
            let a_conn = ra["data"]["relay_statuses"]
                .as_array()
                .map(|a| a.iter().filter(|x| x["connected"] == true).count())
                .unwrap_or(0);
            let b_conn = hub_b
                .relay_statuses()
                .await
                .iter()
                .filter(|x| x.connected)
                .count();
            if a_conn == 2 && b_conn == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await?;

    // Pair A and B via multi-relay InvitationV2 intersection (A has R1+R2, B has R1 -> intersects on R1).
    let (inv_s, inv_body) = call(&app_a, Method::POST, "/api/peers/invite", json!({})).await;
    assert_eq!(inv_s, 200, "{inv_body}");
    let inv_code = inv_body["data"]["code"].as_str().unwrap().to_owned();
    let pair_task = tokio::spawn({
        let hub_b = hub_b.clone();
        async move { hub_b.pair(&inv_code, None).await }
    });
    let pending_id = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (_, body) = call(&app_a, Method::GET, "/api/peers/pairing", json!(null)).await;
            if let Some(id) = body["data"]["pending"]["id"].as_str() {
                break id.to_owned();
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;
    let (dec_s, _) = call(
        &app_a,
        Method::POST,
        "/api/peers/pairing/decision",
        json!({ "id": pending_id, "approve": true, "grant_control": true }),
    )
    .await;
    assert_eq!(dec_s, 200);
    pair_task.await??;

    // Authorize A on B.
    let mut sb = hub_b.settings().await;
    sb.peers.get_mut(&aid).unwrap().allow_control = true;
    hub_b.configure(Some(sb)).await?;

    // Status from A to B goes via Preferred R1 and reports relay_id/relay_name.
    let (st, status_body) = call(
        &app_a,
        Method::GET,
        &format!("/api/peers/{bid}/status"),
        json!(null),
    )
    .await;
    assert_eq!(st, 200, "{status_body}");
    assert_eq!(status_body["data"]["route"]["relay_id"], r1_id);
    assert_eq!(status_body["data"]["route"]["relay_name"], "Primary R1");

    // Helper for remote proxy calls with x-mink-boot.
    let call_remote = |method: Method, uri: String, body: serde_json::Value| {
        let app = app_a.clone();
        async move {
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .header("host", "127.0.0.1:3030")
                .header("content-type", "application/json")
                .header("x-mink-boot", "boot-b")
                .body(Body::from(body.to_string()))
                .unwrap();
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or(json!(null)),
            )
        }
    };

    // 1. Remote read NEVER exposes tokens.
    let (st, remote_view) = call_remote(
        Method::GET,
        format!("/api/peers/{bid}/proxy/api/peer-relays"),
        json!(null),
    )
    .await;
    assert_eq!(st, 200, "{remote_view}");
    assert!(!remote_view.to_string().contains("tok-r1"));
    assert!(!remote_view.to_string().contains("tok-r3"));

    // 2. Dual-end intersection check: B has R1+R3 connected, A has R1+R2 connected.
    // Even though B still has R3 connected, (B_surviving={R3} ∩ A_connected={R1,R2}) is EMPTY -> MUST return 409!
    let (st, lock_err) = call_remote(
        Method::PATCH,
        format!("/api/peers/{bid}/proxy/api/peer-relays/{b_r1_id}"),
        json!({ "enabled": false }),
    )
    .await;
    assert_eq!(
        st, 409,
        "must refuse disabling sole common relay even when remote has another relay: {lock_err}"
    );

    // 3. Server-side Sync (URL Upsert) pushes R2 (with tok-r2) from A -> B without deleting B-Exclusive!
    let (st, sync_res) = call(
        &app_a,
        Method::POST,
        "/api/peers/relays/sync",
        json!({
            "target_peer_ids": [bid],
            "relay_ids": [r2_id],
            "enable_relay": true,
        }),
    )
    .await;
    assert_eq!(st, 200, "{sync_res}");
    assert_eq!(sync_res["data"]["results"][0]["ok"], true);
    assert_eq!(sync_res["data"]["results"][0]["added"], 1);
    let b_eps = hub_b.settings().await.relay.normalized().endpoints;
    assert_eq!(
        b_eps.len(),
        3,
        "B-Exclusive must be preserved alongside R1 and synced R2"
    );
    assert!(
        b_eps
            .iter()
            .any(|e| e.name == "B-Exclusive" && e.token == "tok-r3")
    );

    // Wait for B to connect to synced R2 as well (now B has R1+R3+R2 = 3 connected).
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let b_conn = hub_b
                .relay_statuses()
                .await
                .iter()
                .filter(|x| x.connected)
                .count();
            if b_conn == 3 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await?;

    // 4. Two-phase commit TIMEOUT ROLLBACK: disable R1 on B while traffic uses R1 -> returns committed=false.
    // Do NOT commit -> after 400ms B automatically rolls back to R1 enabled!
    let (st, staged) = call_remote(
        Method::PATCH,
        format!("/api/peers/{bid}/proxy/api/peer-relays/{b_r1_id}"),
        json!({ "enabled": false }),
    )
    .await;
    assert_eq!(st, 200, "{staged}");
    assert_eq!(staged["data"]["committed"], false);
    assert!(staged["data"]["commit_token"].as_str().is_some());
    // Wait briefly for the 80ms response-flush grace delay to apply the staged disconnect of R1.
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let r1_off = hub_b
                .settings()
                .await
                .relay
                .endpoints
                .iter()
                .find(|e| e.id == b_r1_id)
                .is_some_and(|e| !e.enabled);
            if r1_off {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await?;

    // Wait past the 400ms fault-injected rollback window -> R1 is automatically restored!
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        loop {
            let r1_on = hub_b
                .settings()
                .await
                .relay
                .endpoints
                .iter()
                .find(|e| e.id == b_r1_id)
                .is_some_and(|e| e.enabled);
            let r1_connected = hub_b
                .relay_statuses()
                .await
                .iter()
                .any(|s| s.id == b_r1_id && s.connected);
            if r1_on && r1_connected {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await?;

    // 5. Two-phase commit ANTI-BYPASS + HAPPY PATH:
    // (a) Stage disabling R1 again.
    let (st, staged2) = call_remote(
        Method::PATCH,
        format!("/api/peers/{bid}/proxy/api/peer-relays/{b_r1_id}"),
        json!({ "enabled": false }),
    )
    .await;
    assert_eq!(st, 200, "{staged2}");
    assert_eq!(staged2["data"]["committed"], false);
    let commit_token = staged2["data"]["commit_token"].as_str().unwrap().to_owned();

    // (b) Immediate /commit BEFORE the 80ms staged teardown MUST be rejected with 409
    // so the old relay cannot self-confirm before being torn down, and pending_commit stays intact.
    let (early_st, early_body) = call_remote(
        Method::POST,
        format!("/api/peers/{bid}/proxy/api/peer-relays/commit"),
        json!({ "commit_token": commit_token }),
    )
    .await;
    assert_eq!(
        early_st, 409,
        "early commit before staged teardown must be rejected: {early_body}"
    );

    tokio::time::sleep(std::time::Duration::from_millis(140)).await;

    // (c) Even AFTER staged apply, a commit arriving via the old active relay R1 MUST be rejected with 409!
    let old_route = mink_peer::RouteKind::Relay {
        provider: "mink-relay".into(),
        endpoint: url_r1.clone(),
        relay_id: Some(b_r1_id.clone()),
        relay_name: Some("B-R1".into()),
    };
    let old_route_err = relay_mgr_b
        .commit_staged(&commit_token, Some(&old_route))
        .await
        .expect_err("commit arriving via old active relay must be rejected");
    assert_eq!(old_route_err.0, 409);

    // (d) Commit call via surviving R2 succeeds and persists!
    let (st, committed) = call_remote(
        Method::POST,
        format!("/api/peers/{bid}/proxy/api/peer-relays/commit"),
        json!({ "commit_token": commit_token }),
    )
    .await;
    assert_eq!(st, 200, "{committed}");
    assert_eq!(committed["data"]["committed"], true);

    // Wait past 500ms to confirm it stays disabled and persisted!
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(
        !hub_b
            .settings()
            .await
            .relay
            .endpoints
            .iter()
            .find(|e| e.id == b_r1_id)
            .unwrap()
            .enabled
    );
    // And status from A to B now transparently fails over from Preferred R1 to Backup R2!
    let (st, failover_status) = call(
        &app_a,
        Method::GET,
        &format!("/api/peers/{bid}/status"),
        json!(null),
    )
    .await;
    assert_eq!(st, 200, "{failover_status}");
    assert_eq!(failover_status["data"]["route"]["relay_id"], r2_id);
    assert_eq!(failover_status["data"]["route"]["relay_name"], "Backup R2");

    // 6. Test batch probe endpoint (`all: true`).
    let (st, batch_test) = call(
        &app_a,
        Method::POST,
        "/api/peers/relays/test",
        json!({ "all": true }),
    )
    .await;
    assert_eq!(st, 200, "{batch_test}");
    let results = batch_test["data"]["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r["ok"] == true));

    // 7. Concurrent multi-peer sync: an unknown/offline peer does not prevent the online peer from succeeding.
    let (st, multi_sync) = call(
        &app_a,
        Method::POST,
        "/api/peers/relays/sync",
        json!({
            "target_peer_ids": ["f".repeat(64), bid],
            "relay_ids": [r2_id],
            "enable_relay": true,
        }),
    )
    .await;
    assert_eq!(st, 200, "{multi_sync}");
    let sync_items = multi_sync["data"]["results"].as_array().unwrap();
    assert_eq!(sync_items.len(), 2);
    assert_eq!(sync_items[0]["ok"], false);
    assert_eq!(sync_items[1]["ok"], true);

    // 8. Legacy PATCH /api/peers/local clearing primary URL must NOT overwrite the next relay's token/SPKI pin!
    let pin_keep = "aa".repeat(32);
    let (st, _) = call(
        &app_a,
        Method::PATCH,
        &format!("/api/peers/relays/{r2_id}"),
        json!({ "spki_pin_sha256": pin_keep }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, cleared) = call(
        &app_a,
        Method::PATCH,
        "/api/peers/local",
        json!({
            "relay": {
                "url": "",
                "token": "should-not-clobber-r2",
                "spki_pin_sha256": "bb".repeat(32),
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "{cleared}");
    let remaining_eps = cleared["data"]["settings"]["relay"]["endpoints"]
        .as_array()
        .unwrap();
    assert_eq!(remaining_eps.len(), 1);
    assert_eq!(remaining_eps[0]["id"], r2_id);
    assert_eq!(remaining_eps[0]["spki_pin_sha256"], pin_keep);
    // Probe R2 to verify its stored token ("tok-r2") was NOT overwritten by "should-not-clobber-r2".
    let (st, r2_probe) = call(
        &app_a,
        Method::POST,
        "/api/peers/relays/test",
        json!({ "id": r2_id, "spki_pin_sha256": null }),
    )
    .await;
    assert_eq!(st, 200, "R2 token must remain untouched: {r2_probe}");

    // 9. Staged apply failure clears pending_commit so subsequent /commit returns 409 (never 200).
    let (st, _) = call_remote(
        Method::PATCH,
        format!("/api/peers/{bid}/proxy/api/peer-relays/{b_r1_id}"),
        json!({ "enabled": true }),
    )
    .await;
    assert_eq!(st, 200);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if hub_b
                .relay_statuses()
                .await
                .iter()
                .any(|s| s.id == b_r1_id && s.connected)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await?;
    // Re-add R1 on A so both share R1+R2, then stage a destructive change on B and close hub_b
    // before the 80ms apply fires so `configure_staged` fails.
    let (st, _) = call(
        &app_a,
        Method::POST,
        "/api/peers/relays",
        json!({ "name": "Primary R1 Again", "url": url_r1, "token": "tok-r1", "enabled": true }),
    )
    .await;
    assert_eq!(st, 200);
    // Clear R2's SPKI pin on A first, then wait until A has both R1 and R2 connected.
    let (st, _) = call(
        &app_a,
        Method::PATCH,
        &format!("/api/peers/relays/{r2_id}"),
        json!({ "spki_pin_sha256": null }),
    )
    .await;
    assert_eq!(st, 200);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (_, ra) = call(&app_a, Method::GET, "/api/peers/relays", json!(null)).await;
            let a_conn = ra["data"]["relay_statuses"]
                .as_array()
                .map(|a| a.iter().filter(|x| x["connected"] == true).count())
                .unwrap_or(0);
            if a_conn == 2 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await?;
    // Query which relay A's current route to B uses, then disable that exact active relay on B.
    let (st, active_status) = call(
        &app_a,
        Method::GET,
        &format!("/api/peers/{bid}/status"),
        json!(null),
    )
    .await;
    assert_eq!(st, 200, "{active_status}");
    let active_url = active_status["data"]["route"]["endpoint"]
        .as_str()
        .unwrap()
        .to_owned();
    let b_active_id = hub_b
        .settings()
        .await
        .relay
        .normalized()
        .endpoints
        .into_iter()
        .find(|e| e.url == active_url)
        .unwrap()
        .id;
    let (st, staged_fail) = call_remote(
        Method::PATCH,
        format!("/api/peers/{bid}/proxy/api/peer-relays/{b_active_id}"),
        json!({ "enabled": false }),
    )
    .await;
    assert_eq!(st, 200, "{staged_fail}");
    assert_eq!(staged_fail["data"]["committed"], false);
    let fail_token = staged_fail["data"]["commit_token"]
        .as_str()
        .unwrap()
        .to_owned();
    // Force `configure_staged` inside the 80ms background task to fail by closing hub_b.
    hub_b.close().await;
    tokio::time::sleep(std::time::Duration::from_millis(160)).await;
    let commit_after_fail = relay_mgr_b
        .commit_staged(&fail_token, None)
        .await
        .expect_err("commit after failed configure_staged must return 409, never 200");
    assert_eq!(commit_after_fail.0, 409);

    shutdown_a.close().await;
    r1.shutdown().await;
    r2.shutdown().await;
    r3.shutdown().await;
    state.shutdown.send_replace(true);
    state.registry.shutdown_all().await?;
    Ok(())
}
