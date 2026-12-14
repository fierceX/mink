use anyhow::{Context, Result, bail};
use mink_dag::*;
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicUsize, Ordering::SeqCst},
    time::Duration,
};

#[derive(Default)]
struct Worker {
    active: AtomicUsize,
    peak: AtomicUsize,
    cancelled: AtomicUsize,
    calls: AtomicUsize,
}
#[async_trait]
impl Driver for Worker {
    fn fingerprint(&self, _: &str, spec: &Value) -> Result<String> {
        Ok(spec.to_string())
    }
    async fn execute(&self, _: &str, r: Attempt) -> Result<ExecuteResult> {
        self.calls.fetch_add(1, SeqCst);
        self.peak
            .fetch_max(self.active.fetch_add(1, SeqCst) + 1, SeqCst);
        let item = &r.inputs["record"];
        if item["wait"] == true {
            r.cancel.cancelled().await;
            self.cancelled.fetch_add(1, SeqCst);
        } else {
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        self.active.fetch_sub(1, SeqCst);
        if item["bad"] == true {
            return Err(anyhow::anyhow!("exit 17")).context("script failed");
        }
        if r.spec["version"] != 1 {
            bail!("spec")
        }
        Ok(ExecuteResult::outputs(Values::from([(
            "result".into(),
            item.clone(),
        )])))
    }
}
async fn run(
    worker: &Worker,
    items: Value,
    policy: &str,
    root: &std::path::Path,
) -> Result<Report> {
    let child: Graph = toml::from_str(
        r#"schema="mink-dag/v1"
inputs={record="json"}
outputs={result="work.result"}
[nodes.work]
action="run"
when="!item.meta.disabled"
pool="llm"
spec={version=1}
inputs={record="input.record"}
outputs={result="json"}"#,
    )?;
    let g: Graph = toml::from_str(&format!(
        r#"schema="mink-dag/v1"
resources={{llm=2}}
inputs={{records="list",config="json"}}
[nodes.batch]
graph="child"
map="input.records"
when="input.config.enabled == true"
max_items=99
limit=8
key=["id"]
inputs={{record="item"}}
{policy}"#
    ))?;
    let plan = g.compile([("child".into(), child.compile(Default::default())?)].into())?;
    plan.run(
        Run::new(root, "run", worker).with_concurrency(16),
        Values::from([
            ("records".into(), items),
            ("config".into(), json!({"enabled":true})),
        ]),
    )
    .await
}
#[tokio::test]
async fn thresholds_pool_reuse_and_diagnostic() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let w = Worker::default();
    let mut items: Vec<_> = (0..8)
        .map(|id| json!({"id":id,"meta":{"disabled":false},"bad":id==0}))
        .collect();
    for (p, status) in [
        ("", Status::Failed),
        ("on_failure='partial'", Status::Succeeded),
        ("min_success=8", Status::Failed),
        ("min_ratio=0.875", Status::Succeeded),
    ] {
        let r = run(&w, json!(items), p, tmp.path()).await?;
        assert_eq!(r.nodes["batch"].status, status);
        assert!(
            r.nodes["batch"].outputs["results"]
                .to_string()
                .contains("script failed: exit 17")
        );
        items.reverse();
    }
    assert_eq!(w.peak.load(SeqCst), 2);
    assert_eq!(w.calls.load(SeqCst), 11);
    for i in &mut items {
        i["bad"] = json!(true);
    }
    let r = run(&w, json!(items), "on_failure='partial'", tmp.path()).await?;
    assert_eq!(r.nodes["batch"].status, Status::Failed);
    Ok(())
}
#[tokio::test]
async fn timeout_drains_and_journals() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let w = Worker::default();
    let r = run(
        &w,
        json!([{"id":1,"meta":{"disabled":false}},{"id":2,"meta":{"disabled":false},"wait":true}]),
        "timeout_ms=250\non_timeout='partial'",
        tmp.path(),
    )
    .await?;
    assert_eq!(r.nodes["batch"].status, Status::TimedOut);
    assert_eq!(r.nodes["batch"].outputs["summary"]["success"], 1);
    assert_eq!(w.cancelled.load(SeqCst), 1);
    let log = std::fs::read_to_string(tmp.path().join("journal.jsonl"))?;
    let last: Value = serde_json::from_str(log.lines().last().unwrap())?;
    assert_eq!(last[0]["value"]["status"], "timed_out");
    Ok(())
}

#[tokio::test]
async fn switch_builder_and_toml_agree() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("child.toml");
    std::fs::write(
        &file,
        r#"schema="mink-dag/v1"
inputs={record="json"}
outputs={answer="worker.result"}
[nodes.worker]
action="local:work"
inputs={record="input.record"}
outputs={result="json"}
spec={version=1}"#,
    )?;
    let root = tmp.path().join("root.toml");
    std::fs::write(
        &root,
        r#"schema="mink-dag/v1"
imports={child="child.toml"}
inputs={mode="string",record="json"}
[nodes.select]
switch="input.mode"
cases={read="child"}
inputs={record="input.record"}
outputs={answer="json"}"#,
    )?;
    let plan = Graph::load(&root)?;
    let mut g = Graph::new().node(
        "select",
        Node {
            switch: Some("input.mode".into()),
            cases: [("read".into(), "child".into())].into(),
            inputs: [("record".into(), "input.record".into())].into(),
            outputs: [("answer".into(), "json".into())].into(),
            ..Default::default()
        },
    );
    g.inputs = [
        ("mode".into(), "string".into()),
        ("record".into(), "json".into()),
    ]
    .into();
    g.imports.insert("child".into(), "child.toml".into());
    let compile = |g: Graph| g.compile([("child".into(), Graph::load(&file)?)].into());
    let built = compile(g.clone())?;
    assert_eq!(json!(plan), json!(built));
    let driver = CompositeDriver::default().prefix("local:", Worker::default());
    assert!(plan.validate_driver(&CompositeDriver::default()).is_err());
    g.nodes.get_mut("select").unwrap().timeout_ms = 500;
    assert_eq!(
        plan.fingerprint(&driver)?,
        compile(g)?.fingerprint(&driver)?
    );
    let report = plan
        .run(
            Run::new(tmp.path(), "switch", &driver).with_concurrency(1),
            [("mode".into(), json!("read")), ("record".into(), json!(7))].into(),
        )
        .await?;
    assert_eq!(report.nodes["select"].outputs["answer"], 7);
    Ok(())
}
