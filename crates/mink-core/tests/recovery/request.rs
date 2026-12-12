use super::*;
struct ErrorBackend(AtomicUsize, u8);
#[async_trait::async_trait]
impl LlmBackend for ErrorBackend {
    fn name(&self) -> &str {
        "mock"
    }
    async fn stream(&self, _: LlmRequest) -> anyhow::Result<LlmResponseStream> {
        let n = self.0.fetch_add(1, Ordering::SeqCst);
        if n > 0 {
            return Err(LlmUpstreamError::permanent("unexpected extra call").into());
        }
        if self.1 == 0 {
            return Err(LlmUpstreamError::permanent(
                "HTTP 401: invalid key; maximum context length unknown",
            )
            .with_status(401)
            .into());
        }
        let e = LlmErrorEvent {
            message: "request failed".into(),
            provider_code: Some("context_length_exceeded".into()),
            status: Some(400),
        };
        Ok(LlmResponseStream {
            events: Box::pin(futures::stream::iter(vec![Ok(LlmEvent::Error(e))])),
            attempt_count: 1,
        })
    }
}
#[tokio::test]
async fn structured_status_and_codes_precede_overflow_text() {
    let f = Fixture::new("classification");
    for i in 0..2 {
        let m = Arc::new(ErrorBackend(AtomicUsize::new(0), i));
        let a = AgentRuntime::start(f.opts(&format!("case-{i}")).with_llm_backend(m.clone()))
            .await
            .unwrap();
        let o = a
            .run_turn("A simple question about an ordinary task. ".repeat(300))
            .await
            .unwrap();
        assert_eq!(
            m.0.load(Ordering::SeqCst),
            if i == 0 { 1 } else { 2 },
            "{o:?}"
        );
        let dir = a.session_info().session_dir();
        a.shutdown().await.unwrap();
        let report = mink::runtime::SessionReader::new(dir)
            .integrity_check()
            .unwrap();
        assert_eq!(
            report.status,
            mink::runtime::IntegrityStatus::Ok,
            "{report:?}"
        );
    }
}
#[test]
fn impossible_timeout_is_invalid() {
    assert!(
        LlmRecoveryPolicy {
            request_timeout_secs: Some(u64::MAX),
            ..Default::default()
        }
        .validate()
        .is_err()
    );
}
