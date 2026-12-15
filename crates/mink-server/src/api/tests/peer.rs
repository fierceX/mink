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
    source: mink_peer::LanTransport,
    destination: mink_peer::LanTransport,
    inbound: Router,
    stop: tokio::sync::watch::Sender<()>,
}

impl mink_peer::PeerTransport for PinnedPair {
    async fn open_stream(&self, id: &str) -> anyhow::Result<mink_peer::Incoming> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let (client, server) =
            tokio::try_join!(self.source.dial(listener.local_addr()?, id, false), async {
                self.destination
                    .accept(
                        listener.accept().await?.0,
                        Some(vec![self.source.id.clone()]),
                    )
                    .await
            })?;
        let svc = hyper_util::service::TowerToHyperService::new(self.inbound.clone());
        tokio::spawn(async move {
            let _ = hyper::server::conn::http1::Builder::new()
                .keep_alive(false)
                .serve_connection(hyper_util::rt::TokioIo::new(server.io), svc)
                .await;
        });
        Ok((client, self.stop.subscribe()))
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
        source: mink_peer::LanTransport::load(&tmp.path().join("source"))?,
        destination: mink_peer::LanTransport::load(&tmp.path().join("destination"))?,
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
