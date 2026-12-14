// Compiled twice as an external host. The released library creates the fixture;
// the checkout must resume it using only public APIs and the runtime feature.
use anyhow::{Result, ensure};
use mink::runtime::{AgentOptions, AgentRuntime, SessionPolicy, TurnStatus, llm::*};
use std::{path::PathBuf, sync::Arc, time::Instant};

struct Local;
#[async_trait::async_trait]
impl LlmBackend for Local {
    fn name(&self) -> &str {
        "compat-local"
    }
    async fn stream(&self, _: LlmRequest) -> Result<LlmResponseStream> {
        Ok(LlmResponseStream {
            attempt_count: 1,
            events: Box::pin(futures::stream::iter([
                Ok(LlmEvent::Text(LlmTextEvent {
                    content: "fixture answer".into(),
                })),
                Ok(LlmEvent::Stop(LlmStopEvent {
                    reason: "end_turn".into(),
                })),
            ])),
        })
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let home = PathBuf::from(args.next().unwrap());
    let cycles: usize = args.next().unwrap().parse()?;
    let history = home.join("sample/conversation.jsonl");
    let mut elapsed = Vec::new();
    for i in 0..cycles {
        let policy = if cfg!(feature = "candidate") {
            SessionPolicy::Resume("sample".into())
        } else {
            SessionPolicy::UseOrCreate("sample".into())
        };
        let opts = AgentOptions::new(&home, &home)
            .with_direct_sessions()
            .with_session(policy)
            .with_llm_backend(Arc::new(Local));
        let start = Instant::now();
        let rt = AgentRuntime::start(opts).await?;
        elapsed.push(start.elapsed().as_micros());
        ensure!(rt.session_info().session_id == "sample");
        if i == 0 {
            let result = rt.run_turn("offline fixture prompt").await?;
            ensure!(matches!(result.status, TurnStatus::Ok), "turn failed");
        }
        rt.shutdown().await?;
        #[cfg(feature = "candidate")]
        if (i + 1) % 100 == 0 || i + 1 == cycles {
            use mink::runtime::{IntegrityStatus, SessionReader};
            let report = SessionReader::new(home.join("sample")).integrity_check()?;
            ensure!(report.status == IntegrityStatus::Ok, "{report:?}");
            ensure!(
                report.messages == 4,
                "unexpected message count: {}",
                report.messages
            );
        }
    }
    ensure!(std::fs::read_to_string(history)?.contains("fixture answer"));
    elapsed.sort_unstable();
    println!(
        "cycles={cycles} start_us_p50={} start_us_p95={}",
        elapsed[cycles / 2],
        elapsed[cycles * 95 / 100]
    );
    Ok(())
}
