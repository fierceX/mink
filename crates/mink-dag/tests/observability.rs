use anyhow::{Result, bail};
use mink_dag::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Mutex, time::Duration};

/// Offline driver. `spec.emit` is returned as the node outputs, `spec.sleep_ms`
/// makes an attempt slow, `spec.fail_times` fails the first N attempts.
#[derive(Default)]
struct Mock {
    calls: Mutex<Vec<String>>,
    attempts: Mutex<BTreeMap<String, u32>>,
}
impl Mock {
    fn calls(&self, action: &str) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|a| *a == action)
            .count()
    }
}
#[async_trait]
impl Driver for Mock {
    fn fingerprint(&self, action: &str, spec: &Value) -> Result<String> {
        if spec["no_fingerprint"] == true {
            bail!("fingerprint failure")
        }
        Ok(format!("{action}:{spec}"))
    }
    async fn execute(&self, action: &str, r: Attempt) -> Result<ExecuteResult> {
        self.calls.lock().unwrap().push(action.to_owned());
        let attempt = {
            let mut attempts = self.attempts.lock().unwrap();
            let n = attempts.entry(action.to_owned()).or_default();
            *n += 1;
            *n
        };
        if let Some(ms) = r.spec["sleep_ms"].as_u64() {
            tokio::select! {
                _ = r.cancel.cancelled() => bail!("cancelled"),
                _ = tokio::time::sleep(Duration::from_millis(ms)) => (),
            }
        } else {
            tokio::task::yield_now().await;
        }
        if r.spec["fail_times"]
            .as_u64()
            .is_some_and(|n| attempt <= n as u32)
        {
            bail!("transient {action}")
        }
        let outputs = match r.spec.get("emit") {
            Some(emit) => serde_json::from_value(emit.clone())?,
            None => Values::new(),
        };
        Ok(ExecuteResult::outputs(outputs)
            .with_metrics(Values::from([("driver".into(), json!("mock"))])))
    }
}
fn node(action: &str, spec: Value, outputs: &[(&str, &str)]) -> Node {
    Node {
        action: Some(action.into()),
        spec,
        outputs: outputs
            .iter()
            .map(|(k, t)| ((*k).into(), (*t).into()))
            .collect(),
        ..Default::default()
    }
}
fn plan(nodes: Vec<(&str, Node)>) -> Result<Plan> {
    let mut g = Graph::new();
    for (id, n) in nodes {
        g = g.node(id, n);
    }
    g.compile(Default::default())
}
fn hash(bytes: impl AsRef<[u8]>) -> String {
    use sha2::Digest;
    use std::fmt::Write;
    sha2::Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut s, b| {
            write!(s, "{b:02x}").unwrap();
            s
        })
}

/// 1. Titles are presentation only: renaming never invalidates the cache.
#[tokio::test]
async fn title_is_excluded_from_provenance() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let driver = Mock::default();
    let build = |title: &str| {
        plan(vec![(
            "work",
            Node {
                title: Some(title.into()),
                ..node(
                    "work",
                    json!({"emit": {"result": 1}}),
                    &[("result", "json")],
                )
            },
        )])
        .unwrap()
    };
    let first = build("旧标题");
    let second = build("归一化记录");
    assert_eq!(first.fingerprint(&driver)?, second.fingerprint(&driver)?);
    let root = tmp.path();
    let run = || Run::new(root, "titles", &driver);
    let a = first.run(run(), Values::new()).await?;
    assert!(!a.instances["work"].reused);
    assert_eq!(a.instances["work"].title.as_deref(), Some("旧标题"));
    let b = second.run(run(), Values::new()).await?;
    assert_eq!(b.instances["work"].title.as_deref(), Some("归一化记录"));
    assert!(b.instances["work"].reused);
    assert_eq!(driver.calls("work"), 1);
    Ok(())
}

fn child() -> Result<Plan> {
    let mut g = Graph::new();
    g.inputs.insert("record".into(), "json".into());
    g.outputs.insert("answer".into(), "report.answer".into());
    let g = g
        .node(
            "work",
            Node {
                title: Some("计算".into()),
                inputs: [("record".into(), "input.record".into())].into(),
                ..node(
                    "work",
                    json!({"emit": {"result": {"ok": true}}}),
                    &[("result", "json")],
                )
            },
        )
        .node(
            "report",
            Node {
                inputs: [("result".into(), "work.result".into())].into(),
                ..node(
                    "report",
                    json!({"emit": {"answer": 1}}),
                    &[("answer", "json")],
                )
            },
        );
    g.compile(Default::default())
}
fn structured() -> Result<Plan> {
    let mut g = Graph::new();
    g.inputs.insert("records".into(), "list".into());
    g.inputs.insert("mode".into(), "string".into());
    g.outputs.insert("answer".into(), "join.summary".into());
    let mut join = Node {
        join: Some("all_success".into()),
        after: BTreeMap::from([
            ("batch".to_owned(), vec![Status::Succeeded]),
            ("route".to_owned(), vec![Status::Succeeded]),
            ("sub".to_owned(), vec![Status::Succeeded]),
        ]),
        outputs: [
            ("summary".to_owned(), "json".to_owned()),
            ("results".to_owned(), "json".to_owned()),
        ]
        .into(),
        ..Default::default()
    };
    join.title = Some("汇合".into());
    let g = g
        .node(
            "collect",
            Node {
                title: Some("清点".into()),
                ..node(
                    "collect",
                    json!({"emit": {"record": {"id": 0}}}),
                    &[("record", "json")],
                )
            },
        )
        .node(
            "batch",
            Node {
                graph: Some("child".into()),
                map: Some("input.records".into()),
                key: vec!["id".into()],
                max_items: 8,
                limit: 2,
                title: Some("逐本".into()),
                inputs: [("record".into(), "item".into())].into(),
                ..Default::default()
            },
        )
        .node(
            "route",
            Node {
                switch: Some("input.mode".into()),
                cases: [("t".into(), "child".into())].into(),
                inputs: [("record".into(), "collect.record".into())].into(),
                ..Default::default()
            },
        )
        .node(
            "sub",
            Node {
                graph: Some("child".into()),
                inputs: [("record".into(), "collect.record".into())].into(),
                outputs: [("answer".into(), "json".into())].into(),
                ..Default::default()
            },
        )
        .node("join", join);
    g.compile([("child".into(), child()?)].into())
}
/// 2. `kind` / `node_id` / `step_id` / `item_key` describe the topology without
/// string parsing, and the trace edges match the instance dependencies.
#[tokio::test]
async fn map_attribution_and_trace_edges() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let driver = Mock::default();
    let plan = structured()?;
    let report = plan
        .run(
            Run::new(tmp.path(), "topology", &driver).with_concurrency(4),
            BTreeMap::from([
                ("records".into(), json!([{"id": 0}, {"id": 1}])),
                ("mode".into(), json!("t")),
            ]),
        )
        .await?;
    assert_eq!(report.status, RunStatus::Succeeded);
    let key = |id: i64| -> String { hash(serde_json::to_vec(&vec![json!(id)]).unwrap()) };
    for (id, kind, node_id) in [
        ("collect", InstanceKind::Task, "collect"),
        ("batch", InstanceKind::Map, "batch"),
        ("route", InstanceKind::Switch, "route"),
        ("sub", InstanceKind::Graph, "sub"),
        ("join", InstanceKind::Join, "join"),
        ("route.work", InstanceKind::Task, "work"),
        ("sub.report", InstanceKind::Task, "report"),
    ] {
        let instance = &report.instances[id];
        assert_eq!(
            (instance.kind, instance.node_id.as_str()),
            (kind, node_id),
            "{id}"
        );
    }
    for id in [0, 1] {
        let key = key(id);
        for (step, node_id) in [("work", "work"), ("report", "report")] {
            let instance = &report.instances[&format!("batch[{key}].{step}")];
            assert_eq!(instance.kind, InstanceKind::Task);
            assert_eq!(instance.node_id, node_id);
            assert_eq!(instance.step_id.as_deref(), Some(&*format!("batch.{step}")));
            assert_eq!(instance.item_key.as_deref(), Some(&*key));
        }
    }
    // Instances outside a map keep the neutral identity.
    assert!(report.instances["route.work"].step_id.is_none());
    assert!(report.instances["route.work"].item_key.is_none());
    assert_eq!(
        report.instances[&format!("batch[{}].report", key(0))].dependencies,
        [format!("batch[{}].work", key(0))]
    );
    assert_eq!(
        report.instances["join"].dependencies,
        ["batch", "route", "sub"]
    );
    let trace = report.to_trace_json();
    assert_eq!(trace["schema"], "mink-dag-trace/v1");
    assert_eq!(trace["run_id"], "topology");
    assert_eq!(trace["status"], "succeeded");
    assert_eq!(trace["timed_out"], false);
    assert_eq!(
        trace["instances"].as_object().unwrap().len(),
        report.instances.len()
    );
    let expected: Vec<Value> = report
        .instances
        .iter()
        .flat_map(|(id, instance)| {
            instance
                .dependencies
                .iter()
                .map(move |d| json!({"from": d, "to": id}))
        })
        .collect();
    assert_eq!(trace["edges"], json!(expected));
    assert!(trace["edges"].as_array().unwrap().len() >= 7);
    Ok(())
}

/// 3a. Timing and metrics are persisted, reused and never re-derived.
#[tokio::test]
async fn timing_metrics_and_reuse() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let driver = Mock::default();
    let plan = plan(vec![(
        "work",
        node(
            "work",
            json!({"emit": {"result": 1}}),
            &[("result", "json")],
        ),
    )])?;
    let root = tmp.path();
    let run = || Run::new(root, "timing", &driver);
    let first = plan.run(run(), Values::new()).await?;
    let instance = &first.instances["work"];
    assert!(!instance.reused);
    assert!(instance.started_at_ms.unwrap() <= instance.finished_at_ms.unwrap());
    assert_eq!(instance.attempts.len(), 1);
    assert_eq!(instance.attempts[0].status, Status::Succeeded);
    assert!(instance.duration_ms.is_some());
    assert_eq!(instance.metrics["driver"], "mock");
    assert_eq!(
        first.nodes["work"].timing.as_ref().unwrap().number,
        instance.attempts[0].number
    );
    let second = plan.run(run(), Values::new()).await?;
    let instance = &second.instances["work"];
    assert!(instance.reused);
    assert!(instance.attempts.is_empty());
    assert_eq!(instance.metrics["driver"], "mock");
    assert_eq!(driver.calls("work"), 1);
    // The persisted outcome keeps the original attempt span.
    let journal = std::fs::read_to_string(root.join("journal.jsonl"))?;
    let last: Value = serde_json::from_str(journal.lines().last().unwrap())?;
    assert_eq!(last[0]["value"]["status"], "succeeded");
    assert_eq!(last[0]["value"]["timing"]["number"], 1);
    assert!(last[0]["value"]["timing"]["duration_ms"].is_number());
    Ok(())
}

/// 3b. A version 1 journal without `timing` / `metrics` still resumes.
#[tokio::test]
async fn v1_journal_resumes_without_new_fields() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let driver = Mock::default();
    let outputs: BTreeMap<String, String> = BTreeMap::from([("result".into(), "json".into())]);
    let spec = json!({"emit": {"result": 1}});
    let mut plan_graph = Graph::new();
    plan_graph = plan_graph.node(
        "work",
        Node {
            action: Some("work".into()),
            spec: spec.clone(),
            outputs: outputs.clone(),
            ..Default::default()
        },
    );
    let plan = plan_graph.compile(Default::default())?;
    let key = hash(serde_json::to_vec(&(
        "work",
        &outputs,
        &std::collections::BTreeSet::<String>::new(),
        false,
        &Values::new(),
        driver.fingerprint("work", &spec)?,
    ))?);
    let record = format!(
        r#"{{"seq":1,"run":"v1","id":"work","key":"{key}","value":{{"status":"succeeded","outputs":{{"result":1}},"diagnostic":""}},"files":{{}},"previous":"{previous}"}}"#,
        previous = hash("mink-dag/v1")
    );
    let digest = hash(&record);
    std::fs::write(
        root.join("journal.jsonl"),
        format!("[{record},\"{digest}\"]\n"),
    )?;
    let report = plan
        .run(Run::new(root, "v1", &driver), Values::new())
        .await?;
    let instance = &report.instances["work"];
    assert_eq!(instance.status, Status::Succeeded);
    assert!(instance.reused);
    assert!(instance.attempts.is_empty());
    assert!(instance.metrics.is_empty());
    assert!(report.nodes["work"].timing.is_none());
    assert_eq!(driver.calls("work"), 0);
    Ok(())
}

/// 3c. `join` results must not carry run-local state: otherwise the
/// reuse flip changes the downstream cache key and replays a paid task.
#[tokio::test]
async fn join_results_are_stable_across_reuse() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let driver = Mock::default();
    let mut graph = Graph::new();
    graph
        .outputs
        .insert("answer".into(), "summary.answer".into());
    let plan = graph
        .node(
            "work",
            node(
                "work",
                json!({"emit": {"result": 1}}),
                &[("result", "json")],
            ),
        )
        .node(
            "join",
            Node {
                join: Some("all_success".into()),
                after: [("work".to_owned(), vec![Status::Succeeded])].into(),
                outputs: [("results".to_owned(), "json".to_owned())].into(),
                ..Default::default()
            },
        )
        .node(
            "summary",
            Node {
                inputs: [("results".into(), "join.results".into())].into(),
                ..node(
                    "summary",
                    json!({"emit": {"answer": 2}}),
                    &[("answer", "json")],
                )
            },
        )
        .compile(Default::default())?;
    let run = || Run::new(root, "join-reuse", &driver);
    let first = plan.run(run(), Values::new()).await?;
    assert_eq!(first.outputs["answer"], 2);
    assert!(first.nodes["join"].outputs.contains_key("results"));
    assert!(!first.instances["summary"].reused);
    let second = plan.run(run(), Values::new()).await?;
    assert_eq!(
        first.nodes["join"].outputs["results"], second.nodes["join"].outputs["results"],
        "join results changed across reuse"
    );
    assert!(second.instances["work"].reused);
    assert!(second.instances["summary"].reused);
    assert_eq!(driver.calls("summary"), 1);
    Ok(())
}

/// 3d. The same stability must hold for map -> join -> summary: the nested
/// per-item `Report` and the upstream outcomes inside `results` may not carry
/// anything that changes on a cache hit.
#[tokio::test]
async fn map_join_results_are_stable_across_reuse() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let driver = Mock::default();
    let mut graph = Graph::new();
    graph.inputs.insert("records".into(), "list".into());
    graph
        .outputs
        .insert("answer".into(), "summary.answer".into());
    let plan = graph
        .node(
            "batch",
            Node {
                graph: Some("child".into()),
                map: Some("input.records".into()),
                key: vec!["id".into()],
                max_items: 8,
                limit: 2,
                inputs: [("record".into(), "item".into())].into(),
                outputs: [
                    ("results".to_owned(), "json".to_owned()),
                    ("summary".to_owned(), "json".to_owned()),
                ]
                .into(),
                ..Default::default()
            },
        )
        .node(
            "join",
            Node {
                join: Some("all_success".into()),
                after: [("batch".to_owned(), vec![Status::Succeeded])].into(),
                outputs: [
                    ("results".to_owned(), "json".to_owned()),
                    ("summary".to_owned(), "json".to_owned()),
                ]
                .into(),
                ..Default::default()
            },
        )
        .node(
            "summary",
            Node {
                inputs: [("results".into(), "join.results".into())].into(),
                ..node(
                    "summary",
                    json!({"emit": {"answer": 2}}),
                    &[("answer", "json")],
                )
            },
        )
        .compile([("child".into(), child()?)].into())?;
    let records = || {
        BTreeMap::from([(
            "records".to_owned(),
            json!([{"id": 0}, {"id": 1}, {"id": 2}]),
        )])
    };
    let run = || Run::new(root, "map-join", &driver).with_concurrency(2);
    let first = plan.run(run(), records()).await?;
    assert_eq!(first.outputs["answer"], 2);
    assert!(!first.instances["summary"].reused);
    assert_eq!(driver.calls("work"), 3);
    let second = plan.run(run(), records()).await?;
    // Every item and every consumer of `results` is reused: nothing in the
    // embedded nested reports or outcomes moved between runs.
    assert_eq!(
        first.nodes["batch"].outputs["results"], second.nodes["batch"].outputs["results"],
        "map results changed across reuse"
    );
    assert_eq!(
        first.nodes["join"].outputs["results"], second.nodes["join"].outputs["results"],
        "join results changed across reuse"
    );
    assert!(second.instances["summary"].reused);
    assert_eq!(driver.calls("work"), 3);
    assert_eq!(driver.calls("report"), 3);
    assert_eq!(driver.calls("summary"), 1);
    Ok(())
}

/// 4. A run level deadline settles finished nodes, marks the rest timed out and
/// keeps the partial progress resumable.
#[tokio::test]
async fn run_deadline_settles_what_finished() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let driver = Mock::default();
    // The resumed plan keeps `fast` identical (still cacheable) and shortens the
    // `slow` node so the test does not wait for the original duration.
    let build = |slow_ms: u64| {
        plan(vec![
            (
                "fast",
                node(
                    "fast",
                    json!({"sleep_ms": 10, "emit": {"result": 1}}),
                    &[("result", "json")],
                ),
            ),
            (
                "slow",
                node(
                    "slow",
                    json!({"sleep_ms": slow_ms, "emit": {"result": 2}}),
                    &[("result", "json")],
                ),
            ),
        ])
        .unwrap()
    };
    let report = build(1500)
        .run(
            Run::new(root, "deadline", &driver)
                .with_concurrency(2)
                .with_deadline_ms(Some(300)),
            Values::new(),
        )
        .await?;
    assert!(report.timed_out);
    assert_eq!(report.status, RunStatus::TimedOut);
    assert_eq!(report.instances["fast"].status, Status::Succeeded);
    assert_eq!(report.instances["slow"].status, Status::TimedOut);
    // The run ends at the deadline instead of waiting for the slow node.
    assert!(report.duration_ms >= 300);
    assert!(report.duration_ms < 1200, "{}", report.duration_ms);
    let checkpoint: Value = serde_json::from_slice(&std::fs::read(root.join("checkpoint.json"))?)?;
    assert_eq!(checkpoint[0]["last"]["fast"]["status"], "succeeded");
    // A later run with a wider deadline reuses the node that already settled.
    let resumed = build(10)
        .run(
            Run::new(root, "deadline", &driver)
                .with_concurrency(2)
                .with_deadline_ms(None),
            Values::new(),
        )
        .await?;
    assert_eq!(resumed.status, RunStatus::Succeeded);
    assert!(!resumed.timed_out);
    assert!(resumed.instances["fast"].reused);
    assert!(!resumed.instances["slow"].reused);
    assert_eq!(driver.calls("fast"), 1);
    assert_eq!(driver.calls("slow"), 2);
    Ok(())
}
#[tokio::test]
async fn partial_and_failed_status() -> Result<()> {
    let driver = Mock::default();
    let ok = || node("good", json!({}), &[]);
    let failing = || node("bad", json!({"fail_times": 99}), &[]);
    // No declared outputs, one failed task: nothing settled successfully.
    let tmp = tempfile::tempdir()?;
    let report = Graph::new()
        .node("work", failing())
        .compile(Default::default())?
        .run(Run::new(tmp.path(), "failed", &driver), Values::new())
        .await?;
    assert_eq!(report.instances["work"].status, Status::Failed);
    assert_eq!(report.status, RunStatus::Failed);
    assert!(!report.timed_out);
    // One success plus one failure: partial progress.
    let tmp = tempfile::tempdir()?;
    let report = Graph::new()
        .node("good", ok())
        .node("bad", failing())
        .compile(Default::default())?
        .run(Run::new(tmp.path(), "partial", &driver), Values::new())
        .await?;
    assert_eq!(report.instances["good"].status, Status::Succeeded);
    assert_eq!(report.instances["bad"].status, Status::Failed);
    assert_eq!(report.status, RunStatus::Partial);
    Ok(())
}

/// 5. Observers receive owned, payload free events in settle order.
#[tokio::test]
async fn observer_reports_attempt_and_instance_lifecycle() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let driver = Mock::default();
    let mut graph = Graph::new();
    graph.inputs.insert("secret".into(), "json".into());
    let plan = graph
        .node(
            "work",
            Node {
                retries: 1,
                inputs: [("secret".into(), "input.secret".into())].into(),
                ..node(
                    "work",
                    json!({"fail_times": 1, "emit": {"result": 1}}),
                    &[("result", "json")],
                )
            },
        )
        .compile(Default::default())?;
    let (bus, mut rx) = BroadcastObserver::new(64);
    let run = || Run::new(root, "events", &driver).with_observer(bus.clone());
    let inputs = || BTreeMap::from([("secret".to_owned(), json!("TOP-SECRET-INPUT"))]);
    let first = plan.run(run(), inputs()).await?;
    assert_eq!(first.instances["work"].attempts.len(), 2);
    assert_eq!(first.instances["work"].attempts[0].status, Status::Failed);
    assert_eq!(
        first.instances["work"].attempts[1].status,
        Status::Succeeded
    );
    assert!(
        first.instances["work"].attempts[1].number > first.instances["work"].attempts[0].number
    );
    assert_eq!(first.instances["work"].attempts[0].retry, 0);
    assert_eq!(first.instances["work"].attempts[1].retry, 1);
    assert!(
        first.instances["work"].attempts[0]
            .diagnostic
            .contains("transient")
    );
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(serde_json::to_value(event)?);
    }
    let types: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types[0], "run_started");
    assert_eq!(types[types.len() - 1], "run_finished");
    let position = |kind: &str| types.iter().position(|t| *t == kind).unwrap();
    assert!(position("attempt_started") < position("attempt_finished"));
    assert!(position("attempt_finished") < position("instance_settled"));
    assert_eq!(types.iter().filter(|t| **t == "attempt_started").count(), 2);
    assert_eq!(events[events.len() - 1]["status"], "succeeded");
    let encoded = json!(events).to_string();
    assert!(!encoded.contains("TOP-SECRET-INPUT"));
    assert!(!encoded.contains("\"outputs\""));
    // A fully reused run emits no attempt events.
    let mut reused = Vec::new();
    let reused_report = plan.run(run(), inputs()).await?;
    assert!(reused_report.instances["work"].attempts.is_empty());
    while let Ok(event) = rx.try_recv() {
        reused.push(serde_json::to_value(event)?);
    }
    let types: Vec<&str> = reused.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(types, ["run_started", "instance_settled", "run_finished"]);
    assert_eq!(reused[1]["reused"], true);
    Ok(())
}

/// A run that fails internally still ends with a terminal event.
#[tokio::test]
async fn observer_sees_a_terminal_event_on_error() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let driver = Mock::default();
    let plan = plan(vec![(
        "work",
        node("work", json!({"no_fingerprint": true}), &[]),
    )])?;
    let (bus, mut rx) = BroadcastObserver::new(8);
    let error = plan
        .run(
            Run::new(tmp.path(), "error", &driver).with_observer(bus),
            Values::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("fingerprint failure"));
    let mut types = Vec::new();
    while let Ok(event) = rx.try_recv() {
        let event = serde_json::to_value(event)?;
        types.push(event["type"].as_str().unwrap().to_owned());
        if event["type"] == "run_finished" {
            assert_eq!(event["status"], "failed");
        }
    }
    assert_eq!(types, ["run_started", "run_finished"]);
    Ok(())
}

#[cfg(all(feature = "command", unix))]
mod command {
    use super::*;
    use anyhow::Context;
    use std::{
        path::PathBuf,
        time::{Duration, Instant},
    };

    fn driver(root: &std::path::Path) -> CommandDriver {
        let mut driver = CommandDriver::new(root, "test");
        driver.programs = BTreeMap::from([
            ("echo".to_owned(), PathBuf::from("/bin/echo")),
            ("env".to_owned(), PathBuf::from("/usr/bin/env")),
            ("cp".to_owned(), PathBuf::from("/bin/cp")),
            ("sh".to_owned(), PathBuf::from("/bin/sh")),
        ]);
        driver
    }
    fn graph(spec: Value, outputs: &[(&str, &str)], timeout_ms: u64) -> Result<Plan> {
        Graph::new()
            .node(
                "run",
                Node {
                    action: Some("cmd".into()),
                    spec,
                    timeout_ms,
                    outputs: outputs
                        .iter()
                        .map(|(k, t)| ((*k).into(), (*t).into()))
                        .collect(),
                    ..Default::default()
                },
            )
            .compile(Default::default())
    }
    /// 6a. Only registered executables are reachable; no implicit shell.
    #[test]
    fn rejects_unregistered_program() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let driver = driver(tmp.path());
        assert!(driver.validate("cmd", &json!({"program": "bash"})).is_err());
        assert!(
            driver
                .validate("cmd", &json!({"program": "echo", "shell": true}))
                .is_err()
        );
        assert!(
            driver
                .validate("cmd", &json!({"program": "echo", "cwd": "../escape"}))
                .is_err()
        );
        driver.validate("cmd", &json!({"program": "echo", "args": ["hi"]}))?;
        Ok(())
    }
    /// 6b. The child environment is cleared except for the two whitelists.
    #[tokio::test]
    async fn environment_is_explicit_only() -> Result<()> {
        let spec = json!({
            "program": "env",
            "env": {"MINK_DAG_EXPLICIT": "1"},
            "outputs": {"text": "stdout_text"},
        });
        let bare = graph(spec.clone(), &[("text", "json")], 0)?;
        let first = tempfile::tempdir()?;
        let report = bare
            .run(
                Run::new(first.path(), "env", &driver(first.path())),
                Values::new(),
            )
            .await?;
        let text = report.nodes["run"].outputs["text"].as_str().unwrap();
        assert!(text.contains("MINK_DAG_EXPLICIT=1"), "{text}");
        assert!(!text.contains("HOME="), "{text}");
        let inherited = graph(spec, &[("text", "json")], 0)?;
        let second = tempfile::tempdir()?;
        let mut driver = driver(second.path());
        driver.inherit_env.push("HOME".into());
        let report = inherited
            .run(Run::new(second.path(), "env", &driver), Values::new())
            .await?;
        let text = report.nodes["run"].outputs["text"].as_str().unwrap();
        assert!(text.contains("HOME="), "{text}");
        Ok(())
    }
    /// 6c. All three output ports reach the content store, including files.
    #[tokio::test]
    async fn output_ports_enter_the_content_store() -> Result<()> {
        let json_plan = graph(
            json!({"program": "echo", "args": ["{\"ok\":true}"], "outputs": {"data": "stdout_json"}}),
            &[("data", "json")],
            0,
        )?;
        let text_plan = graph(
            json!({"program": "echo", "args": ["plain"], "outputs": {"data": "stdout_text"}}),
            &[("data", "json")],
            0,
        )?;
        let file_plan = graph(
            json!({
                "program": "cp",
                "args": ["seed.txt", "out.txt"],
                "cwd": "shared",
                "outputs": {"data": "file:out.txt"},
            }),
            &[("data", "file")],
            0,
        )?;
        // Each run owns its directory: the journal lease and checkpoint are per root.
        for (plan, check) in [(json_plan, 0), (text_plan, 1), (file_plan, 2)] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            std::fs::create_dir_all(root.join("shared"))?;
            std::fs::write(root.join("shared/seed.txt"), "seed-body")?;
            let report = plan
                .run(Run::new(root, "ports", &driver(root)), Values::new())
                .await?;
            let output = &report.nodes["run"].outputs["data"];
            match check {
                0 => assert_eq!(*output, json!({"ok": true})),
                1 => assert_eq!(output.as_str().unwrap().trim_end(), "plain"),
                _ => assert_eq!(
                    std::fs::read(root.join("artifacts").join(output.as_str().unwrap()))?,
                    b"seed-body"
                ),
            }
        }
        Ok(())
    }
    /// 6d. Output port specs are rejected before a run acquires a lease.
    #[test]
    fn rejects_unsafe_output_specs() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let driver = driver(tmp.path());
        for spec in [
            json!({"program": "echo", "outputs": {"data": "file:../escape"}}),
            json!({"program": "echo", "outputs": {"data": "file:/abs"}}),
            json!({"program": "echo", "outputs": {"data": "file:"}}),
            json!({"program": "echo", "outputs": {"data": "stderr_text"}}),
            json!({"program": "echo", "outputs": {"bad name": "stdout_text"}}),
        ] {
            assert!(driver.validate("cmd", &spec).is_err(), "{spec}");
        }
        driver.validate(
            "cmd",
            &json!({"program": "echo", "outputs": {"data": "file:sub/out.txt"}}),
        )?;
        Ok(())
    }
    /// 6e. A shared working directory must not publish a leftover file.
    #[tokio::test]
    async fn shared_outputs_fail_closed_and_archive_on_retry() -> Result<()> {
        let spec = |script: &str| {
            json!({
                "program": "sh",
                "args": ["-c", script],
                "cwd": "shared",
                "outputs": {"data": "file:out.txt"},
            })
        };
        // Initial invocation with a stale target: fail closed, leave it alone.
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        std::fs::create_dir_all(root.join("shared"))?;
        std::fs::write(root.join("shared/out.txt"), "stale")?;
        let plan = graph(spec("echo fresh > out.txt"), &[("data", "file")], 0)?;
        let report = plan
            .run(Run::new(root, "stale", &driver(root)), Values::new())
            .await?;
        assert_eq!(report.nodes["run"].status, Status::Failed);
        assert!(
            report.nodes["run"]
                .diagnostic
                .contains("required output already exists")
        );
        assert_eq!(
            std::fs::read_to_string(root.join("shared/out.txt"))?,
            "stale"
        );
        // A retry archives the leftover, so only this attempt's file is published.
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        std::fs::create_dir_all(root.join("shared"))?;
        let plan = Graph::new()
            .node(
                "run",
                Node {
                    retries: 1,
                    outputs: [("data".to_owned(), "file".to_owned())].into(),
                    ..Node {
                        action: Some("cmd".into()),
                        spec: spec(
                            "if [ -f marker ]; then echo fresh > out.txt; \
                             else touch marker; echo stale > out.txt; exit 1; fi",
                        ),
                        ..Default::default()
                    }
                },
            )
            .compile(Default::default())?;
        let report = plan
            .run(Run::new(root, "retry", &driver(root)), Values::new())
            .await?;
        assert_eq!(report.nodes["run"].status, Status::Succeeded);
        let digest = report.nodes["run"].outputs["data"].as_str().unwrap();
        assert_eq!(
            std::fs::read(root.join("artifacts").join(digest))?,
            b"fresh\n"
        );
        let retry = report.instances["run"].attempts[1].number;
        assert_eq!(
            std::fs::read_to_string(root.join(format!("attempts/{retry}/previous/out.txt")))?,
            "stale\n"
        );
        Ok(())
    }
    /// 6f. A flooding command is drained and rejected instead of growing memory.
    #[tokio::test]
    async fn oversized_output_fails_closed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let plan = graph(
            json!({
                "program": "sh",
                "args": ["-c", "yes xyz | head -c 65536"],
                "outputs": {"text": "stdout_text"},
            }),
            &[("text", "json")],
            0,
        )?;
        let driver = driver(root).with_max_output_bytes(1024);
        let started = Instant::now();
        let report = plan
            .run(Run::new(root, "cap", &driver), Values::new())
            .await?;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(report.nodes["run"].status, Status::Failed);
        assert!(
            report.nodes["run"]
                .diagnostic
                .contains("stdout exceeds 1024 bytes"),
            "{}",
            report.nodes["run"].diagnostic
        );
        // The bounded capture still leaves a truncated log behind.
        let logs: Vec<_> = std::fs::read_dir(root.join("attempts"))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path().join("stdout.log"))
            .filter(|path| path.is_file())
            .collect();
        assert_eq!(logs.len(), 1);
        assert_eq!(std::fs::metadata(&logs[0])?.len(), 1024);
        Ok(())
    }
    /// 6g. Cancelling a long command reaps the whole process group.
    #[tokio::test]
    async fn cancel_reaps_the_process_group() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        std::fs::create_dir_all(root.join("shared"))?;
        let driver = driver(root);
        let plan = graph(
            json!({
                "program": "sh",
                "args": ["-c", "echo $$ > pid.txt; sleep 30 & wait"],
                "cwd": "shared",
            }),
            &[],
            500,
        )?;
        let started = Instant::now();
        let report = plan
            .run(Run::new(root, "cancel", &driver), Values::new())
            .await?;
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(report.nodes["run"].status, Status::TimedOut);
        // The driver finishes its own cleanup inside the runtime's grace window,
        // so the attempt still writes its logs before the future is dropped.
        let logs: Vec<_> = std::fs::read_dir(root.join("attempts"))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path().join("stdout.log"))
            .filter(|path| path.is_file())
            .collect();
        assert_eq!(logs.len(), 1);
        // The shell writes its pid before sleeping; allow a loaded host to be slow.
        let mut pid = None;
        for _ in 0..40 {
            if let Ok(log) = std::fs::read_to_string(root.join("shared/pid.txt"))
                && let Ok(value) = log.trim().parse::<i32>()
            {
                pid = Some(value);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let pid = pid.context("shell never recorded its pid")?;
        let mut reaped = false;
        for _ in 0..40 {
            if unsafe { libc::kill(-pid, 0) } == -1 {
                reaped = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(reaped, "process group {pid} still alive");
        Ok(())
    }
}
