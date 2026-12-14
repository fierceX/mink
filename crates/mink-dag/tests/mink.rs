#![cfg(feature = "mink")]
use anyhow::Result;
use mink::runtime::llm::*;
use mink_dag::*;
use serde_json::json;
use std::sync::Arc;
struct Mock;
#[async_trait]
impl LlmBackend for Mock {
    fn name(&self) -> &str {
        "mock"
    }
    async fn stream(&self, r: LlmRequest) -> Result<LlmResponseStream> {
        assert_eq!(
            r.tools
                .iter()
                .map(|v| v["name"].as_str())
                .collect::<Vec<_>>(),
            vec![Some("Read")]
        );
        assert_eq!(r.model, "mock-model");
        Ok(LlmResponseStream {
            events: Box::pin(futures::stream::iter(vec![
                Ok(LlmEvent::Text(LlmTextEvent {
                    content: "reply".into(),
                })),
                Ok(LlmEvent::Stop(LlmStopEvent {
                    reason: "stop".into(),
                })),
            ])),
            attempt_count: 1,
        })
    }
}
#[tokio::test]
async fn isolated_turns_trace_and_validation() -> Result<()> {
    let d = tempfile::tempdir()?;
    let mut driver = MinkDriver::new(d.path(), "mock");
    driver.backend = Some(Arc::new(Mock));
    let spec =
        json!({"model":"mock-model","prompts":["first","second"],"tools":["Read"],"max_turns":3});
    assert!(
        driver
            .validate("mink", &json!({"prompts":["x"],"api_key":"invalid"}))
            .is_err()
    );
    assert!(
        driver
            .validate("mink", &json!({"prompts":["x"],"cwd":"../outside"}))
            .is_err()
    );
    let dir = d.path().join("attempt");
    let v = driver
        .execute(
            "mink",
            Attempt {
                id: "pipeline".into(),
                dir: dir.clone(),
                spec,
                number: 3,
                retry: 1,
                inputs: Default::default(),
                cancel: Default::default(),
            },
        )
        .await?;
    assert_eq!(v.outputs["text"], "reply");
    assert_eq!(v.metrics["driver"], "mink");
    assert_eq!(v.metrics["usage"]["request_count"], 2);
    assert!(v.metrics["usage"]["input_tokens"].is_number());
    assert!(v.metrics["sessions"].is_array());
    assert!(dir.join(".mink_home").is_dir());
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("mink-session.json"))?)?;
    assert_eq!(meta["attempt"], 3);
    assert_eq!(meta["retry"], 1);
    assert_eq!(meta["usage"].as_array().unwrap().len(), 2);
    assert!(!attempt_trace(&dir)?.spans.is_empty());
    Ok(())
}

struct ReadOnce(std::sync::atomic::AtomicUsize);
#[async_trait]
impl LlmBackend for ReadOnce {
    fn name(&self) -> &str {
        "reader"
    }
    async fn stream(&self, r: LlmRequest) -> Result<LlmResponseStream> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(
            r.system_prompt.contains("dag-skill")
                || json!(r.messages.as_ref()).to_string().contains("dag-skill")
        );
        Ok(LlmResponseStream {
            events: Box::pin(futures::stream::iter(vec![
                Ok(LlmEvent::ToolCall(LlmToolCallEvent {
                    name: "Read".into(),
                    id: "call1".into(),
                    input_json: json!({"path":"input.txt"}),
                    fields: Default::default(),
                    parse_error: None,
                    raw_arguments_digest: None,
                })),
                Ok(LlmEvent::Stop(LlmStopEvent {
                    reason: "tool_calls".into(),
                })),
            ])),
            attempt_count: 1,
        })
    }
}
fn attempt(dir: std::path::PathBuf, spec: serde_json::Value) -> Attempt {
    Attempt {
        id: "node".into(),
        dir,
        spec,
        number: 1,
        retry: 0,
        inputs: Default::default(),
        cancel: Default::default(),
    }
}
#[tokio::test]
async fn shared_cwd_skill_and_turn_limit() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    std::fs::create_dir_all(root.join("skills/dag-skill"))?;
    std::fs::write(root.join("skills/dag-skill/SKILL.md"), "dag-skill contents")?;
    std::fs::create_dir(root.join("shared"))?;
    std::fs::write(root.join("shared/input.txt"), "sample")?;
    let backend = Arc::new(ReadOnce(Default::default()));
    let mut driver = MinkDriver::new(root, "v1");
    driver.backend = Some(backend.clone());
    let req = attempt(
        root.join("attempt"),
        json!({"prompts":["read"],"cwd":"shared","tools":["Read"],"skills":["dag-skill"],"skill_dir":"skills","max_turns":1}),
    );
    std::fs::create_dir(&req.dir)?;
    let err = driver.execute("mink", req).await.unwrap_err();
    assert!(err.to_string().contains("MaxTurnsExceeded"), "{err}");
    assert_eq!(backend.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    let meta: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("attempt/mink-session.json"))?)?;
    let session = std::path::Path::new(meta["session_dir"].as_str().unwrap());
    assert!(std::fs::read_to_string(session.join("session.json"))?.contains("shared"));
    Ok(())
}
struct Pending(Arc<tokio::sync::Notify>);
#[async_trait]
impl LlmBackend for Pending {
    fn name(&self) -> &str {
        "pending"
    }
    async fn stream(&self, r: LlmRequest) -> Result<LlmResponseStream> {
        self.0.notify_one();
        r.cancel.cancelled().await;
        anyhow::bail!("cancelled")
    }
}
#[tokio::test]
async fn interrupts_active_turn() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let ready = Arc::new(tokio::sync::Notify::new());
    let mut driver = MinkDriver::new(tmp.path(), "v1");
    driver.backend = Some(Arc::new(Pending(ready.clone())));
    let req = attempt(tmp.path().into(), json!({"prompts":["hello"]}));
    let signal = req.cancel.clone();
    let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        tokio::join!(
            async {
                ready.notified().await;
                signal.cancel()
            },
            driver.execute("mink", req)
        )
    })
    .await?;
    assert!(result.unwrap_err().to_string().contains("cancelled"));
    assert!(tmp.path().join("mink-session.json").is_file());
    Ok(())
}

struct WriteReport {
    output: std::path::PathBuf,
    calls: std::sync::atomic::AtomicUsize,
}
#[async_trait]
impl LlmBackend for WriteReport {
    fn name(&self) -> &str {
        "partial-output"
    }
    async fn stream(&self, req: LlmRequest) -> Result<LlmResponseStream> {
        let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        anyhow::ensure!(!self.output.exists(), "stale output");
        std::fs::write(&self.output, if first { "{" } else { "{\"valid\":true}" })?;
        Mock.stream(req).await
    }
}
#[tokio::test]
async fn shared_invalid_json_is_archived_only_for_retry() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let cwd = root.join("shared");
    std::fs::create_dir_all(cwd.join("reports"))?;
    let output = cwd.join("reports/result.json");
    let mut driver = MinkDriver::new(root, "retry");
    driver.backend = Some(Arc::new(WriteReport {
        output: output.clone(),
        calls: Default::default(),
    }));
    let node = Node {
        action: Some("mink".into()),
        spec: json!({"model":"mock-model","prompts":["produce"],"cwd":"shared","tools":["Read"],"required_outputs":{"report":"reports/result.json"}}),
        retries: 1,
        outputs: [("report".into(), "file".into())].into(),
        ..Default::default()
    };
    let spec = node.spec.clone();
    let plan = Graph::new()
        .node("writer", node)
        .compile(Default::default())?;
    let report = plan
        .run(
            Run::new(root, "retry", &driver).with_concurrency(1),
            Values::new(),
        )
        .await?;
    assert_eq!(report.nodes["writer"].status, Status::Succeeded);
    assert_eq!(
        std::fs::read_to_string(root.join("attempts/3/previous/reports/result.json"))?,
        "{"
    );
    let digest = report.nodes["writer"].outputs["report"].as_str().unwrap();
    assert_eq!(
        std::fs::read(root.join("artifacts").join(digest))?,
        std::fs::read(&output)?
    );
    assert!(
        driver
            .execute("mink", attempt(root.join("fresh"), spec))
            .await
            .is_err()
    );
    assert!(output.is_file());
    Ok(())
}
#[cfg(unix)]
#[test]
fn isolated_keyword_does_not_access_root_symlink() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    std::os::unix::fs::symlink(tmp.path(), tmp.path().join("isolated"))?;
    let driver = MinkDriver::new(tmp.path(), "test");
    driver.validate("mink", &json!({"prompts":["hello"],"cwd":"isolated"}))?;
    assert!(
        driver
            .validate("mink", &json!({"prompts":["hello"],"cwd":"isolated/child"}))
            .is_err()
    );
    Ok(())
}
