use anyhow::Result;
use mink_dag::*;
use std::time::Instant;
struct Noop;
#[async_trait]
impl Driver for Noop {
    fn fingerprint(&self, _: &str, _: &serde_json::Value) -> Result<String> {
        Ok("1".into())
    }
    async fn execute(&self, _: &str, _: Attempt) -> Result<ExecuteResult> {
        Ok(ExecuteResult::default())
    }
}
#[tokio::main]
async fn main() -> Result<()> {
    for n in [10, 100, 1000, 5000] {
        for persistent in [false, true] {
            let mut graph = Graph::new();
            for i in 0..n {
                let mut node = Node::default();
                if persistent {
                    node.action = Some("noop".into())
                } else {
                    node.join = Some("all_success".into())
                }
                graph = graph.node(&format!("n{i}"), node)
            }
            let plan = graph.compile(Default::default())?;
            let tmp = tempfile::tempdir()?;
            let run = || Run::new(tmp.path(), "bench", &Noop).with_concurrency(16);
            let start = Instant::now();
            let report = plan.run(run(), Default::default()).await?;
            assert_eq!(report.nodes.len(), n);
            assert!(report.nodes.values().all(|o| o.status == Status::Succeeded));
            println!(
                "nodes={n} persistent={persistent} elapsed={:?}",
                start.elapsed()
            );
            if persistent {
                let path = tmp.path().join("journal.jsonl");
                let len = path.metadata()?.len();
                let start = Instant::now();
                let resumed = plan.run(run(), Default::default()).await?;
                assert_eq!(resumed.nodes.len(), n);
                assert_eq!(path.metadata()?.len(), len);
                println!("nodes={n} resume={:?} journal={len}", start.elapsed());
            }
        }
    }
    Ok(())
}
