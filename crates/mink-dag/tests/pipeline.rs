use anyhow::Result;
use mink_dag::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
struct Mock(std::sync::Mutex<Vec<String>>);
#[async_trait]
impl Driver for Mock {
    fn fingerprint(&self, a: &str, _: &serde_json::Value) -> Result<String> {
        Ok(a.into())
    }
    async fn execute(&self, a: &str, r: Attempt) -> Result<ExecuteResult> {
        self.0.lock().unwrap().push(a.into());
        let out = match a {
            "normalize" => json!({"items":r.inputs["records"]}),
            "filter" => json!({"picked":true}),
            "route" => json!({"batches":true}),
            "index" => json!({"items":r.inputs["records"]}),
            "prepare" => {
                json!({"context":r.inputs["item"],"enabled":r.inputs["item"]["detailed"]})
            }
            "transform" | "validate" => json!({"result":r.inputs["context"]}),
            "report" => json!({"findings":[]}),
            "rollup" => json!({"summary":r.inputs["results"]["items"]["outputs"]["summary"]}),
            "publish" => json!({"draft":r.inputs["summary"]}),
            _ => json!({"report":true}),
        };
        Ok(ExecuteResult::outputs(serde_json::from_value(out)?))
    }
}
#[tokio::test]
async fn pipeline() -> Result<()> {
    let plan = Graph::load("examples/pipeline/pipeline.toml".as_ref())?;
    let tmp = tempfile::tempdir()?;
    let driver = Mock(Default::default());
    let run = || Run::new(tmp.path(), "pipeline", &driver).with_concurrency(12);
    let records: Vec<_> = (0..7)
        .map(|i| json!({"id":i,"group":"a","page":i,"detailed":i%2==0}))
        .collect();
    for enabled in [false, true, true] {
        let r = plan
            .run(
                run(),
                BTreeMap::from([
                    ("records".into(), json!(records)),
                    ("enrich_enabled".into(), json!(enabled)),
                ]),
            )
            .await?;
        assert_eq!(r.outputs["findings"], json!([]));
        assert_eq!(
            r.instances["analysis.report"].dependencies,
            ["analysis.checks"]
        );
        if enabled {
            assert_eq!(r.outputs["draft"]["items"], 7);
            assert_eq!(r.outputs["draft"]["success"], 7);
        } else {
            assert_eq!(r.nodes["enrich"].status, Status::Skipped)
        }
    }
    let calls = driver.0.lock().unwrap();
    assert_eq!(calls.iter().filter(|x| *x == "transform").count(), 4);
    assert_eq!(calls.iter().filter(|x| *x == "validate").count(), 7);
    Ok(())
}
#[test]
fn invalid_graphs() {
    for s in [
        r#"[nodes.a]
action="a"
after={a=["succeeded"]}"#,
        r#"[nodes.a]
action="a"
when="input.unknown""#,
        r#"[nodes.a]
action="a"
inputs={bad="no.output"}"#,
    ] {
        let g: Graph = toml::from_str(&format!("schema='mink-dag/v1'\n{s}")).unwrap();
        assert!(g.compile(Default::default()).is_err())
    }
}
#[tokio::test]
async fn truncated_journal_fails_closed() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let driver = Mock(Default::default());
    let run = || Run::new(tmp.path(), "single", &driver).with_concurrency(1);
    let plan = Graph::new()
        .node(
            "one",
            Node {
                action: Some("basis".into()),
                ..Default::default()
            },
        )
        .compile(Default::default())?;
    plan.run(run(), Default::default()).await?;
    std::fs::write(tmp.path().join("journal.jsonl"), "")?;
    assert!(plan.run(run(), Default::default()).await.is_err());
    Ok(())
}
struct Fault(std::sync::atomic::AtomicUsize);
#[async_trait]
impl Driver for Fault {
    fn fingerprint(&self, a: &str, _: &serde_json::Value) -> Result<String> {
        Ok(a.into())
    }
    async fn execute(&self, _: &str, r: Attempt) -> Result<ExecuteResult> {
        let i = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if i == 0 {
            anyhow::bail!("interrupted")
        }
        std::fs::write(r.dir.join("data"), "test")?;
        Ok(ExecuteResult::outputs(BTreeMap::from([(
            "data".into(),
            json!("data"),
        )])))
    }
}
#[tokio::test]
async fn effects_and_artifact_recovery() -> Result<()> {
    for external in [false, true] {
        let tmp = tempfile::tempdir()?;
        let driver = Fault(Default::default());
        let run = || Run::new(tmp.path(), "effect", &driver).with_concurrency(1);
        let plan = Graph::new()
            .node(
                "write",
                Node {
                    action: Some("write".into()),
                    outputs: BTreeMap::from([("data".into(), "file".into())]),
                    external,
                    retries: 1,
                    ..Default::default()
                },
            )
            .compile(Default::default())?;
        let r = plan.run(run(), Default::default()).await?;
        if external {
            assert_eq!(r.nodes["write"].status, Status::NeedsReconciliation);
            let again = plan.run(run(), Default::default()).await?;
            assert_eq!(again.nodes["write"].status, Status::NeedsReconciliation);
            assert_eq!(driver.0.load(std::sync::atomic::Ordering::SeqCst), 1);
            let mut confirmed = run();
            confirmed.retry_confirmed.insert("write".into());
            assert_eq!(
                plan.run(confirmed, Default::default()).await?.nodes["write"].status,
                Status::Succeeded
            );
        } else {
            let path = tmp
                .path()
                .join("artifacts")
                .join(r.nodes["write"].outputs["data"].as_str().unwrap());
            std::fs::write(&path, "bad")?;
            plan.run(run(), Default::default()).await?;
            assert_eq!(std::fs::read_to_string(path)?, "test");
            assert_eq!(driver.0.load(std::sync::atomic::Ordering::SeqCst), 3);
        }
    }
    Ok(())
}

#[tokio::test]
async fn empty_map_and_standalone_select() -> Result<()> {
    let driver = Mock(Default::default());
    for entry in ["select", "pipeline"] {
        let tmp = tempfile::tempdir()?;
        let plan = Graph::load(std::path::Path::new(&format!(
            "examples/pipeline/{entry}.toml"
        )))?;
        let r = plan
            .run(
                Run::new(tmp.path(), "entry", &driver).with_concurrency(1),
                BTreeMap::from([
                    ("records".into(), json!([])),
                    ("enrich_enabled".into(), json!(true)),
                ]),
            )
            .await?;
        assert_eq!(r.outputs["picked"], true);
        if entry == "pipeline" {
            assert_eq!(r.outputs["draft"]["items"], 0)
        }
    }
    Ok(())
}

struct Pending;
#[async_trait]
impl Driver for Pending {
    fn fingerprint(&self, _: &str, _: &serde_json::Value) -> Result<String> {
        Ok("test".into())
    }
    async fn execute(&self, _: &str, _: Attempt) -> Result<ExecuteResult> {
        std::future::pending().await
    }
}
#[tokio::test]
async fn lease_timeout_and_cancelled_external() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let run = || Run::new(tmp.path(), "lease", &Pending).with_concurrency(1);
    let graph = Graph::new()
        .node(
            "pending",
            Node {
                action: Some("pending".into()),
                external: true,
                ..Default::default()
            },
        )
        .compile(Default::default())?;
    {
        let mut active = Box::pin(graph.run(run(), Default::default()));
        assert!(futures::poll!(&mut active).is_pending());
        assert!(graph.run(run(), Default::default()).await.is_err());
    }
    assert_eq!(
        graph.run(run(), Default::default()).await?.nodes["pending"].status,
        Status::NeedsReconciliation
    );
    let graph = Graph::new()
        .node(
            "slow",
            Node {
                action: Some("slow".into()),
                timeout_ms: 5,
                ..Default::default()
            },
        )
        .compile(Default::default())?;
    assert_eq!(
        graph.run(run(), Default::default()).await?.nodes["slow"].status,
        Status::TimedOut
    );
    let log = std::fs::read_to_string(tmp.path().join("journal.jsonl"))?;
    let statuses = log
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()[0].clone())
        .filter(|v| v["id"] == "slow")
        .map(|v| v["value"]["status"].clone())
        .collect::<Vec<_>>();
    assert_eq!(statuses, vec![json!("running"), json!("timed_out")]);
    Ok(())
}
struct Degraded(Mock);
#[async_trait]
impl Driver for Degraded {
    fn fingerprint(&self, a: &str, _: &serde_json::Value) -> Result<String> {
        Ok(a.into())
    }
    async fn execute(&self, a: &str, r: Attempt) -> Result<ExecuteResult> {
        if matches!(a, "check-risk" | "index") {
            anyhow::bail!("fault")
        }
        if a == "report" {
            assert_eq!(r.inputs["checks"]["risk"]["status"], "failed")
        }
        self.0.execute(a, r).await
    }
}
#[tokio::test]
async fn failed_enrich_and_partial_analysis_settle_independently() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let driver = Degraded(Mock(Default::default()));
    let plan = Graph::load("examples/pipeline/pipeline.toml".as_ref())?;
    let r = plan
        .run(
            Run::new(tmp.path(), "fault", &driver).with_concurrency(2),
            BTreeMap::from([
                ("records".into(), json!([])),
                ("enrich_enabled".into(), json!(true)),
            ]),
        )
        .await?;
    assert_eq!(r.nodes["analysis"].status, Status::Succeeded);
    assert_eq!(r.nodes["enrich"].status, Status::Failed);
    assert_eq!(r.nodes["finish"].status, Status::Succeeded);
    assert_eq!(r.outputs["draft"], Value::Null);
    Ok(())
}

struct Files;
#[async_trait]
impl Driver for Files {
    fn fingerprint(&self, a: &str, _: &serde_json::Value) -> Result<String> {
        Ok(a.into())
    }
    async fn execute(&self, a: &str, r: Attempt) -> Result<ExecuteResult> {
        if a == "produce" {
            std::fs::create_dir_all(r.dir.join("tree/sub"))?;
            std::fs::write(r.dir.join("tree/sub/a"), "abc")?;
            return Ok(ExecuteResult::outputs(BTreeMap::from([(
                "tree".into(),
                json!("tree"),
            )])));
        }
        let p = std::path::Path::new(r.inputs["tree"].as_str().unwrap()).join("sub/a");
        assert!(p.starts_with(r.dir.canonicalize()?));
        assert!(p.metadata()?.permissions().readonly());
        assert_eq!(std::fs::read_to_string(p)?, "abc");
        Ok(ExecuteResult::default())
    }
}
#[tokio::test]
async fn directory_mount_and_checkpoint_suffix() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let g: Graph = toml::from_str(
        r#"schema="mink-dag/v1"
[nodes.a]
action="produce"
outputs={tree="directory"}
[nodes.b]
action="consume"
inputs={tree="a.tree"}
mounts=["tree"]
"#,
    )?;
    let p = g.compile(Default::default())?;
    let run = || Run::new(root, "files", &Files).with_concurrency(2);
    p.run(run(), Default::default()).await?;
    let cp = std::fs::read(root.join("checkpoint.json"))?;
    let mut reset = run();
    reset.reset.insert("b".into());
    p.run(reset, Default::default()).await?;
    std::fs::write(root.join("checkpoint.json"), cp)?;
    let len = std::fs::metadata(root.join("journal.jsonl"))?.len();
    p.run(run(), Default::default()).await?;
    assert_eq!(len, std::fs::metadata(root.join("journal.jsonl"))?.len());
    Ok(())
}
