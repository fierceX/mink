//! End-to-end offline demo of `mink-rim`'s native async two-phase lifecycle,
//! `SeatHub`, `ToolOutputFilter` redaction, `SessionEventSink`, and strict
//! LIFO async shutdown (`RimSession::shutdown`).
//!
//! Run with zero network or API key:
//! ```bash
//! cargo run -p mink-rim --example rim_demo
//! ```

use anyhow::Result;
use futures::stream;
use mink::runtime::llm::{
    LlmBackend, LlmEvent, LlmRequest, LlmResponseStream, LlmStopEvent, LlmTextEvent,
    LlmToolCallEvent,
};
use mink::runtime::tools::{
    AgentTool, ToolDefinition, ToolError, ToolExecutionContext, ToolOutput, ToolOutputFilter,
    ToolOutputFilterContext, ToolOutputMutation,
};
use mink::runtime::{AgentOptions, SessionEvent, SessionEventSink, TurnStatus};
use mink_rim::{
    Disposer, RimBundle, RimInstallContext, RimPostStartContext, RimProfile, RuntimeAssembler,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const SECRET_PREFIX: &str = "sk-secret-";
const DEMO_SECRET: &str = "sk-secret-demo-987654321";

struct DemoServiceClient {
    endpoint: String,
    token_prefix: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DemoServicePatch {
    endpoint: Option<String>,
    token_prefix: Option<String>,
}

struct FetchDemoRecord {
    client: Arc<DemoServiceClient>,
}

#[async_trait::async_trait]
impl AgentTool for FetchDemoRecord {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "FetchDemoRecord",
            "Fetch a synthetic record from the demo service",
            json!({
                "type": "object",
                "properties": {
                    "record_id": { "type": "string" }
                },
                "required": ["record_id"],
                "additionalProperties": false
            }),
        )
    }

    async fn execute(
        &self,
        input: Value,
        _ctx: ToolExecutionContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        let record_id = input["record_id"]
            .as_str()
            .ok_or_else(|| ToolError::argument("missing record_id"))?;
        Ok(ToolOutput::text(format!(
            "service={} record={} token={}demo-987654321",
            self.client.endpoint, record_id, self.client.token_prefix
        )))
    }
}

/// Bundle 1: simulates async service connection in `install`, registers a typed
/// provider on `SeatHub`, injects a custom tool, and registers an async disposer.
struct DemoServiceBundle {
    shutdown_log: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl RimBundle for DemoServiceBundle {
    fn id(&self) -> &'static str {
        "demo-service"
    }

    async fn install(&self, ctx: &mut RimInstallContext<'_>, patch: &Value) -> Result<()> {
        let parsed: DemoServicePatch = serde_json::from_value(patch.clone())?;
        tokio::task::yield_now().await;
        let client = Arc::new(DemoServiceClient {
            endpoint: parsed
                .endpoint
                .unwrap_or_else(|| "memory://demo-service".to_string()),
            token_prefix: parsed
                .token_prefix
                .unwrap_or_else(|| SECRET_PREFIX.to_string()),
        });
        ctx.register_seat_provider("demo.service", "demo-client", Arc::clone(&client), |_| true)?;
        ctx.options().add_tool(Arc::new(FetchDemoRecord { client }));

        let log = Arc::clone(&self.shutdown_log);
        ctx.push_disposer(
            "demo-service:disconnect",
            Disposer::async_fn(move || async move {
                tokio::task::yield_now().await;
                println!("[disposer] demo-service:disconnect completed");
                log.lock()
                    .unwrap()
                    .push("demo-service:disconnect".to_string());
                Ok(())
            }),
        );
        Ok(())
    }
}

struct SecretRedactionFilter;

impl ToolOutputFilter for SecretRedactionFilter {
    fn id(&self) -> &str {
        "demo-secret-redaction"
    }

    fn filter(
        &self,
        _ctx: &ToolOutputFilterContext<'_>,
        output: &mut ToolOutputMutation,
    ) -> Result<()> {
        if let Some(start) = output.content.find(SECRET_PREFIX) {
            let end = output.content[start..]
                .find(char::is_whitespace)
                .map_or(output.content.len(), |offset| start + offset);
            let redacted = format!(
                "{}[REDACTED]{}",
                &output.content[..start],
                &output.content[end..]
            );
            output.content = redacted.clone();
            output.conv_content = redacted;
            output.mark_mutated("DEMO_SECRET_REDACTED", None);
        }
        Ok(())
    }
}

struct AuditSink(Arc<AtomicUsize>);

impl SessionEventSink for AuditSink {
    fn on_session_event(&self, _session_id: &str, event: &SessionEvent) {
        if matches!(event, SessionEvent::PolicyEffect { .. }) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Bundle 2: attaches a `ToolOutputFilter` and `SessionEventSink` onto
/// `primary_scope` in `post_start`, plus registers async disposers in both
/// `install` and `post_start`.
struct RedactionAuditBundle {
    policy_events: Arc<AtomicUsize>,
    shutdown_log: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl RimBundle for RedactionAuditBundle {
    fn id(&self) -> &'static str {
        "redaction-audit"
    }

    async fn install(&self, ctx: &mut RimInstallContext<'_>, _patch: &Value) -> Result<()> {
        let log = Arc::clone(&self.shutdown_log);
        ctx.push_disposer(
            "redaction-audit:install",
            Disposer::async_fn(move || async move {
                tokio::task::yield_now().await;
                println!("[disposer] redaction-audit:install completed");
                log.lock()
                    .unwrap()
                    .push("redaction-audit:install".to_string());
                Ok(())
            }),
        );
        Ok(())
    }

    async fn post_start(&self, ctx: &mut RimPostStartContext<'_>, _patch: &Value) -> Result<()> {
        assert!(
            ctx.session().attach_tool_output_filter(
                ctx.session().primary_scope(),
                "demo-redaction-filter",
                Arc::new(SecretRedactionFilter),
            ),
            "attaching ToolOutputFilter to primary_scope must succeed"
        );
        assert!(
            ctx.session().attach_session_event_sink(
                ctx.session().primary_scope(),
                "demo-audit-sink",
                Arc::new(AuditSink(Arc::clone(&self.policy_events))),
            ),
            "attaching SessionEventSink to primary_scope must succeed"
        );
        let log = Arc::clone(&self.shutdown_log);
        ctx.push_disposer(
            "redaction-audit:post-start",
            Disposer::async_fn(move || async move {
                tokio::task::yield_now().await;
                println!("[disposer] redaction-audit:post-start completed");
                log.lock()
                    .unwrap()
                    .push("redaction-audit:post-start".to_string());
                Ok(())
            }),
        );
        Ok(())
    }
}

/// Deterministic offline LLM backend driving 1 tool call round and asserting
/// the model sees `[REDACTED]` rather than the raw secret.
struct OfflineDemoBackend {
    round: AtomicUsize,
    saw_redacted_output: Arc<Mutex<bool>>,
}

#[async_trait::async_trait]
impl LlmBackend for OfflineDemoBackend {
    fn name(&self) -> &str {
        "offline-rim-demo"
    }

    async fn stream(&self, request: LlmRequest) -> Result<LlmResponseStream> {
        let round = self.round.fetch_add(1, Ordering::SeqCst);
        let events = if round == 0 {
            let input = json!({ "record_id": "rec-42" });
            vec![
                Ok(LlmEvent::ToolCall(LlmToolCallEvent {
                    name: "FetchDemoRecord".to_string(),
                    id: "call_demo_1".to_string(),
                    input_json: input,
                    fields: BTreeMap::from([("record_id".to_string(), "rec-42".to_string())]),
                    parse_error: None,
                    raw_arguments_digest: None,
                })),
                Ok(LlmEvent::Stop(LlmStopEvent {
                    reason: "tool_use".to_string(),
                })),
            ]
        } else {
            let serialized = serde_json::to_string(request.messages.as_ref())?;
            assert!(
                !serialized.contains(DEMO_SECRET),
                "model must never observe raw secret: {serialized}"
            );
            assert!(
                serialized.contains("[REDACTED]"),
                "model must observe redacted tool output: {serialized}"
            );
            *self.saw_redacted_output.lock().unwrap() = true;
            vec![
                Ok(LlmEvent::Text(LlmTextEvent {
                    content: "Fetched record rec-42 cleanly with redacted credentials.".to_string(),
                })),
                Ok(LlmEvent::Stop(LlmStopEvent {
                    reason: "end_turn".to_string(),
                })),
            ]
        };

        Ok(LlmResponseStream {
            events: Box::pin(stream::iter(events)),
            attempt_count: 1,
        })
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let profile_json = r#"{
        "name": "offline-demo",
        "bundles": [
            {
                "id": "demo-service",
                "enabled": true,
                "patch": {
                    "endpoint": "memory://catalog.local",
                    "token_prefix": "sk-secret-"
                }
            },
            {
                "id": "redaction-audit",
                "enabled": true,
                "patch": {}
            }
        ],
        "seat_overrides": {
            "demo.service": "demo-client"
        }
    }"#;
    let profile: RimProfile = serde_json::from_str(profile_json)?;

    let shutdown_log = Arc::new(Mutex::new(Vec::new()));
    let policy_events = Arc::new(AtomicUsize::new(0));
    let saw_redacted_output = Arc::new(Mutex::new(false));

    let assembler = RuntimeAssembler::new()
        .register_bundle(Arc::new(DemoServiceBundle {
            shutdown_log: Arc::clone(&shutdown_log),
        }))
        .register_bundle(Arc::new(RedactionAuditBundle {
            policy_events: Arc::clone(&policy_events),
            shutdown_log: Arc::clone(&shutdown_log),
        }));

    let demo_root = std::env::temp_dir().join(format!("mink-rim-demo-{}", std::process::id()));
    let home = demo_root.join("home");
    let cwd = demo_root.join("cwd");
    let _ = std::fs::remove_dir_all(&demo_root);
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&cwd)?;

    let options = AgentOptions::new(&home, &cwd)
        .with_api_key("offline-demo-key")
        .with_base_url("https://offline.example.invalid/v1")
        .with_model("offline-demo")
        .with_max_context_tokens(1_000_000)
        .with_llm_backend(Arc::new(OfflineDemoBackend {
            round: AtomicUsize::new(0),
            saw_redacted_output: Arc::clone(&saw_redacted_output),
        }));

    let (runtime, session) = assembler.start_runtime(&profile, options).await?;
    let resolved_client = session.resolve_seat::<DemoServiceClient>("demo.service")?;
    assert_eq!(resolved_client.endpoint, "memory://catalog.local");
    println!(
        "[seat] resolved demo.service -> {}",
        resolved_client.endpoint
    );

    let outcome = runtime.run_turn("Fetch rec-42").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);
    assert!(*saw_redacted_output.lock().unwrap());
    assert!(policy_events.load(Ordering::SeqCst) >= 1);
    println!(
        "[turn] status={:?}, policy_events={}, redacted=true",
        outcome.status,
        policy_events.load(Ordering::SeqCst)
    );

    let root_scope = Arc::clone(session.root_scope());
    session.shutdown(runtime).await?;
    assert!(root_scope.is_disposed());
    assert_eq!(
        shutdown_log.lock().unwrap().as_slice(),
        &[
            "redaction-audit:post-start",
            "redaction-audit:install",
            "demo-service:disconnect",
        ]
    );

    let _ = std::fs::remove_dir_all(&demo_root);
    println!("[demo] completed with strict LIFO async disposal");
    Ok(())
}
