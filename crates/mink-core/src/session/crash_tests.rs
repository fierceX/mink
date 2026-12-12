//! The child exits with a live session lease, skipping destructors and shutdown.
use super::{
    artifacts::ArtifactManager,
    compaction::CompactionState,
    input::{HumanInput, InputInbox, InputStatus},
    persistence::{PersistenceFault, publish_state},
    plan::PlanStore,
    store::ConversationStore,
    todo::{TodoAdd, TodoChanges, TodoStore},
};
use crate::runtime::{
    AgentOptions, AgentRuntime, IntegrityStatus, SessionLease, SessionPolicy, SessionReader,
};
use std::{fs, io::Write, path::Path};

const CHILD: &str = "MINK_UNIT_CRASH_CASE";

async fn interrupt(dir: &Path, case: &str) -> anyhow::Result<()> {
    let _lease = SessionLease::acquire_directory(dir)?;
    let store = ConversationStore::new(dir.join("conversation.jsonl"));
    let fault = PersistenceFault::default();
    match case {
        "receipt" => {
            let inbox = InputInbox::load(dir.join("inputs.json"), fault)?;
            inbox.accept(
                HumanInput {
                    request_id: "interrupted".into(),
                    text: "do not run".into(),
                    target_turn_id: None,
                    attachment_ids: vec![],
                },
                Some("one"),
            )?;
        }
        "plan_unbound" | "plan_bound" => {
            let plan = PlanStore::new(dir.join("plan.md"), dir.join("plan.draft"));
            plan.set_draft("# Plan\n", 1024)?;
            let call = crate::sse::toolcall::build_tool_call_event("PlanConfirm", "c", "{}")?;
            store.add_assistant("", "", &[call]).await?;
            plan.confirm()?;
            if case == "plan_bound" {
                let mut result = crate::tools::runner::ToolExecution::test_result(
                    "c",
                    "PlanConfirm",
                    "confirmed",
                );
                result.plan_command = Some(crate::tools::plan::PlanCommand::Confirm);
                plan.bind_transition(&mut result)?;
            }
        }
        "todos" => {
            let todos = TodoStore::load(dir.join("todos.json"))?;
            todos.apply_structure(
                0,
                TodoChanges {
                    add: vec![TodoAdd {
                        content: "durable".into(),
                    }],
                    ..Default::default()
                },
            )?;
        }
        "projection" => {
            store.add_user("old").await?;
            store.add_user("tail").await?;
            let state = CompactionState {
                active_start: 1,
                summary: "durable".into(),
                view_generation: 1,
                ..Default::default()
            };
            publish_state(
                &dir.join("context-state.json"),
                &serde_json::to_vec(&state)?,
                &fault,
            )?;
        }
        "artifact" => {
            let artifacts = ArtifactManager::new(dir.join("artifacts"));
            super::faults::exit_before_index();
            artifacts.write_text("test", "orphan", "durable")?;
            panic!("missed artifact interruption");
        }
        "events" => {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(dir.join("events.jsonl"))?;
            file.write_all(b"{\"type\":\"prefix_")?;
        }
        _ => unreachable!(),
    }
    std::process::exit(76);
}

#[tokio::test]
async fn reopen_after_process_exit() -> anyhow::Result<()> {
    if let Ok(case) = std::env::var(CHILD) {
        return interrupt(&std::env::current_dir()?, &case).await;
    }
    for case in [
        "receipt",
        "plan_unbound",
        "plan_bound",
        "todos",
        "projection",
        "artifact",
        "events",
    ] {
        let root = std::env::temp_dir().join(format!(
            "mink-process-{}-{case}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir_all(&root)?;
        let opts = || {
            AgentOptions::new(root.join("home"), &root)
                .with_session(SessionPolicy::UseOrCreate(case.into()))
        };
        let runtime = AgentRuntime::start(opts()).await?;
        let dir = runtime.session_info().session_dir();
        runtime.shutdown().await?;
        let child = std::process::Command::new(std::env::current_exe()?)
            .current_dir(&dir)
            .env(CHILD, case)
            .args([
                "--exact",
                "session::crash_tests::reopen_after_process_exit",
                "--nocapture",
            ])
            .status()?;
        assert_eq!(child.code(), Some(76), "{case}");
        let reader = SessionReader::new(&dir);
        let mut previous = None;
        for _ in 0..2 {
            let runtime = AgentRuntime::start(opts()).await?;
            runtime
                .handle()
                .ext()
                .emit_extension_event("probe", serde_json::Value::Null);
            runtime.shutdown().await?;
            let report = reader.integrity_check()?;
            assert!(
                report.status <= IntegrityStatus::NeedsReview,
                "{case} {report:?}"
            );
            match case {
                "receipt" => assert_eq!(reader.inputs()?[0].status, InputStatus::Unapplied),
                "plan_unbound" => {
                    assert!(!dir.join("plan.md").exists());
                    assert_eq!(fs::read_to_string(dir.join("plan.draft"))?, "# Plan\n");
                    assert!(report.findings.iter().any(|f| f.code == "outcome_unknown"))
                }
                "plan_bound" => {
                    assert_eq!(fs::read_to_string(dir.join("plan.md"))?, "# Plan\n");
                    assert_eq!(report.status, IntegrityStatus::Ok, "{report:?}");
                    assert_eq!(reader.conversation()?.len(), 3)
                }
                "todos" => assert_eq!(reader.todo()?.revision, 1),
                "projection" => {
                    assert_eq!(fs::read_to_string(dir.join("summary.txt"))?, "durable\n")
                }
                "artifact" => assert!(report.findings.iter().any(|f| f.code == "unindexed_body")),
                "events" => assert_eq!(report.status, IntegrityStatus::Ok, "{report:?}"),
                _ => unreachable!(),
            }
            let files = [
                "conversation.jsonl",
                "inputs.json",
                "plan-transaction.json",
                "todos.json",
                "context-state.json",
                "artifacts/index.jsonl",
            ];
            let current = files.map(|name| fs::read(dir.join(name)).ok());
            if let Some(last) = previous {
                assert_eq!(current, last, "{case}")
            }
            previous = Some(current);
        }
        fs::remove_dir_all(root)?;
    }
    Ok(())
}
