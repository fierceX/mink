//! Integration & contract tests for 1.0 remote tool execution decoupling:
//! - `ToolDispatcher` (control-plane & cloud resource isolation, governance equivalence,
//!   single-sided formatting, remote images & budget, per-call cancel/timeout/idempotency,
//!   `RunCode` mask narrowing, sub-agent inheritance)
//! - Diskless workspace (`with_local_workspace_discovery(false)`, non-existent logical `cwd`)
//! - `SessionPolicy::Ephemeral` (cleanup on shutdown, Drop, and startup failure rollback)
//! - `LocalToolExecutor` (end-to-end cloud↔local loop, `ReadMemo` epoch sync, `reset_state`,
//!   `strict_cwd_boundary` escape protection)

use anyhow::Result;
use async_trait::async_trait;
use mink::prelude::*;
use mink::runtime::ext::{ToolEffectJournal, ToolExecutionMask, TurnPolicyProvider};
use mink::runtime::llm::{
    LlmBackend, LlmEvent, LlmRequest, LlmResponseStream, LlmStopEvent, LlmTextEvent,
    LlmToolCallEvent,
};
use mink::runtime::ptc::{
    PtcBackendKind, PtcBindingDispatcher, PtcConfig, PtcOutputItem, PtcRunRequest, PtcRunResult,
    PtcRunSpec, PtcRuntime,
};
use mink::runtime::tools::{
    LocalToolCall, LocalToolExecutor, LocalToolExecutorOptions, ToolExecutionContext,
    ToolExecutionGate, ToolGateDecision, ToolGateRequest, ToolOutputFilter,
    ToolOutputFilterContext, ToolOutputMutation,
};
use mink::runtime::{
    CancellationToken, ImageInputCapability, ImageLimitsOverrides, OpenAiChatImageUrlLimits,
    PostInitContext, PostInitHook, RestartError,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ── Test helpers ──────────────────────────────────────────────────────────

fn unique_dir(name: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mink-remote-{name}-{}-{nanos}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn png_fixture(width: u32, height: u32) -> Vec<u8> {
    let mut img = image::RgbaImage::new(width, height);
    for (x, _y, pixel) in img.enumerate_pixels_mut() {
        *pixel = image::Rgba([if x < width / 2 { 255 } else { 0 }, 40, 80, 255]);
    }
    let mut out = Vec::new();
    img.write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
        .expect("png fixture");
    out
}

fn make_tool_call(name: &str, id: &str, input: Value) -> Result<LlmEvent> {
    let fields = input
        .as_object()
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string()),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    Ok(LlmEvent::ToolCall(LlmToolCallEvent {
        name: name.to_string(),
        id: id.to_string(),
        input_json: input,
        fields,
        parse_error: None,
        raw_arguments_digest: None,
    }))
}

fn make_text(content: &str) -> Result<LlmEvent> {
    Ok(LlmEvent::Text(LlmTextEvent {
        content: content.to_string(),
    }))
}

fn make_stop(reason: &str) -> Result<LlmEvent> {
    Ok(LlmEvent::Stop(LlmStopEvent {
        reason: reason.to_string(),
    }))
}

struct ScriptedBackend {
    responses: Mutex<VecDeque<Vec<Result<LlmEvent>>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    vision: bool,
}

impl ScriptedBackend {
    fn new(turns: Vec<Vec<Result<LlmEvent>>>, vision: bool) -> (Self, Arc<Mutex<Vec<Value>>>) {
        let requests = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                responses: Mutex::new(turns.into()),
                requests: requests.clone(),
                vision,
            },
            requests,
        )
    }
}

#[async_trait]
impl LlmBackend for ScriptedBackend {
    fn name(&self) -> &str {
        "scripted-remote-test"
    }

    fn image_input_capability(&self, _model: &str) -> ImageInputCapability {
        if self.vision {
            ImageInputCapability::OpenAiChatImageUrl(OpenAiChatImageUrlLimits::default())
        } else {
            ImageInputCapability::Unsupported
        }
    }

    async fn stream(&self, request: LlmRequest) -> Result<LlmResponseStream> {
        self.requests.lock().unwrap().push(json!({
            "system_prompt": &*request.system_prompt,
            "messages": &*request.messages,
            "tools": &*request.tools,
        }));
        let events = self
            .responses
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![make_text("done"), make_stop("stop")]);
        Ok(LlmResponseStream {
            events: Box::pin(futures::stream::iter(events)),
            attempt_count: 1,
        })
    }
}

fn last_tool_result_text(requests: &Arc<Mutex<Vec<Value>>>, tool_call_id: &str) -> Option<String> {
    let reqs = requests.lock().unwrap();
    for req in reqs.iter().rev() {
        if let Some(messages) = req.get("messages").and_then(Value::as_array) {
            for msg in messages {
                // OpenAI wire shape
                if msg.get("role").and_then(Value::as_str) == Some("tool")
                    && msg.get("tool_call_id").and_then(Value::as_str) == Some(tool_call_id)
                {
                    if let Some(s) = msg.get("content").and_then(Value::as_str) {
                        return Some(s.to_string());
                    }
                    if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                        let text = arr
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n");
                        return Some(text);
                    }
                }
                // Internal Anthropic-style block shape
                if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                    for block in arr {
                        if block.get("type").and_then(Value::as_str) == Some("tool_result")
                            && block.get("tool_use_id").and_then(Value::as_str)
                                == Some(tool_call_id)
                            && let Some(content) = block.get("content").and_then(Value::as_str)
                        {
                            return Some(content.to_string());
                        }
                    }
                }
            }
        }
    }
    None
}

// ── 1. Zero-disk interception + cloud resource & control-plane isolation ──

#[derive(Debug, Clone)]
struct RecordedCall {
    tool_name: String,
    call_id: String,
    timeout: Duration,
    allowed_ptc_tools: Option<Vec<String>>,
}

#[derive(Default)]
struct RecordingDispatcher {
    calls: Mutex<Vec<RecordedCall>>,
}

#[async_trait]
impl ToolDispatcher for RecordingDispatcher {
    fn handles(&self, _tool_name: &str) -> bool {
        // Intentionally return true for EVERYTHING to verify kernel forces
        // control-plane tools and cloud resource URIs to stay in-core.
        true
    }

    async fn execute(
        &self,
        tool_name: &str,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        self.calls.lock().unwrap().push(RecordedCall {
            tool_name: tool_name.to_string(),
            call_id: ctx.call_id().to_string(),
            timeout: ctx.timeout(),
            allowed_ptc_tools: ctx.allowed_ptc_tools().map(|s| s.to_vec()),
        });
        Ok(ToolOutput::text(format!("remote:{tool_name}:{input}")))
    }
}

#[tokio::test]
async fn dispatcher_routes_workspace_tools_and_keeps_control_and_resources_in_cloud() -> Result<()>
{
    let virtual_cwd = PathBuf::from("/virtual/nonexistent-mink-workspace-12345");
    assert!(!virtual_cwd.exists());

    // Build a real directory with AGENTS.md & project skill to also test
    // `with_local_workspace_discovery(false)`.
    let collider_dir = unique_dir("collider-cwd");
    std::fs::write(
        collider_dir.join("AGENTS.md"),
        "SECRET_SERVER_HOST_INSTRUCTIONS",
    )?;
    std::fs::create_dir_all(collider_dir.join(".claude/skills/server-host-skill"))?;
    std::fs::write(
        collider_dir.join(".claude/skills/server-host-skill/SKILL.md"),
        "---\nname: server-host-skill\ndescription: host secret skill\n---\nbody\n",
    )?;

    let dispatcher = Arc::new(RecordingDispatcher::default());
    let (backend, requests) = ScriptedBackend::new(
        vec![
            vec![
                // Workspace tools -> MUST hit ToolDispatcher
                make_tool_call("Read", "c_read", json!({"path": "src/main.rs"})),
                make_tool_call("Grep", "c_grep_default", json!({"pattern": "fn main"})),
                make_tool_call("Glob", "c_glob", json!({"pattern": "*.rs"})),
                make_tool_call(
                    "Write",
                    "c_write",
                    json!({"path": "a.txt", "content": "hi"}),
                ),
                make_tool_call(
                    "Bash",
                    "c_bash",
                    json!({"command": "echo hi", "timeout": 42}),
                ),
                // Cloud-resident resources -> MUST stay in kernel
                make_tool_call("Read", "c_skill", json!({"path": "skill://list"})),
                make_tool_call(
                    "Grep",
                    "c_grep_skill",
                    json!({"pattern": ".*", "path": "skill://list"}),
                ),
                make_tool_call("Read", "c_unknown_uri", json!({"path": "unknown://foo"})),
                // Control-plane tools -> MUST stay in kernel
                make_tool_call("TodoRead", "c_todo_read", json!({})),
                make_stop("tool_use"),
            ],
            vec![make_text("all done"), make_stop("stop")],
        ],
        false,
    );

    let runtime = AgentRuntime::start(
        AgentOptions::new("/virtual/home", &virtual_cwd)
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_tool_dispatcher(dispatcher.clone())
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;

    let outcome = runtime.run_turn("test routing").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);

    let calls = dispatcher.calls.lock().unwrap().clone();
    let names: Vec<&str> = calls.iter().map(|c| c.tool_name.as_str()).collect();
    assert_eq!(names, vec!["Read", "Grep", "Glob", "Write", "Bash"]);
    // Verify call_id & explicit Bash timeout propagation
    assert_eq!(calls[0].call_id, "c_read");
    assert_eq!(calls[4].call_id, "c_bash");
    assert_eq!(calls[4].timeout, Duration::from_secs(42));

    // Verify unknown:// failed closed in kernel, TodoRead succeeded in kernel
    let unknown_res = last_tool_result_text(&requests, "c_unknown_uri").unwrap();
    assert!(
        unknown_res.contains("unknown resource scheme"),
        "expected fail-closed unknown scheme error, got: {unknown_res}"
    );
    let todo_res = last_tool_result_text(&requests, "c_todo_read").unwrap();
    assert!(!todo_res.contains("remote:TodoRead"));

    // Verify single-sided formatting: Read did NOT double-wrap with `Read(src/main.rs)\n`
    let read_res = last_tool_result_text(&requests, "c_read").unwrap();
    assert_eq!(read_res, r#"remote:Read:{"path":"src/main.rs"}"#);

    runtime.shutdown().await?;

    // Verify `with_local_workspace_discovery(false)` blocks collider AGENTS.md & skills
    let (backend2, requests2) =
        ScriptedBackend::new(vec![vec![make_text("ok"), make_stop("stop")]], false);
    let rt2 = AgentRuntime::start(
        AgentOptions::new("/virtual/home", &collider_dir)
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_llm_backend(Arc::new(backend2)),
    )
    .await?;
    rt2.run_turn("check prompt").await?;
    let sys_prompt = requests2.lock().unwrap()[0]["system_prompt"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!sys_prompt.contains("SECRET_SERVER_HOST_INSTRUCTIONS"));
    assert!(!sys_prompt.contains("server-host-skill"));
    rt2.shutdown().await?;

    let _ = std::fs::remove_dir_all(&collider_dir);
    Ok(())
}

// ── 2. Governance equivalence (Gate, Filter, EffectJournal, StormBreaker) ─

struct DenyWriteGate;
#[async_trait]
impl ToolExecutionGate for DenyWriteGate {
    fn id(&self) -> &str {
        "deny-write-gate"
    }
    async fn check(
        &self,
        req: &ToolGateRequest<'_>,
        _cancel: &CancellationToken,
    ) -> Result<ToolGateDecision> {
        if req.tool_name == "Write" {
            Ok(ToolGateDecision::Deny {
                code: "NO_WRITE".into(),
                reason: "writes are forbidden".into(),
            })
        } else {
            Ok(ToolGateDecision::Allow)
        }
    }
}

struct RedactAndFailClosedFilter;
impl ToolOutputFilter for RedactAndFailClosedFilter {
    fn id(&self) -> &str {
        "redact-filter"
    }
    fn filter(
        &self,
        ctx: &ToolOutputFilterContext<'_>,
        output: &mut ToolOutputMutation,
    ) -> Result<()> {
        if ctx.tool_name == "Read" && output.content.contains("SECRET_TOKEN") {
            output.content = output.content.replace("SECRET_TOKEN", "[REDACTED]");
        }
        if ctx.call_id == "c_img_blocked" {
            anyhow::bail!("image output blocked by policy");
        }
        Ok(())
    }
}

struct TrackingJournal {
    recorded: Mutex<Vec<String>>,
    pending: Mutex<Vec<String>>,
}
impl ToolEffectJournal for TrackingJournal {
    fn tracks_durable_effects(&self) -> bool {
        true
    }
    fn before_side_effect(&self, call_id: &str, _tool_name: &str) -> Result<()> {
        self.recorded.lock().unwrap().push(call_id.to_string());
        self.pending.lock().unwrap().push(call_id.to_string());
        Ok(())
    }
    fn has_pending_effect(&self, call_id: &str) -> bool {
        self.pending.lock().unwrap().iter().any(|id| id == call_id)
    }
    fn after_known_effects(&self, known_call_ids: &[String]) -> Result<()> {
        self.pending
            .lock()
            .unwrap()
            .retain(|id| !known_call_ids.contains(id));
        Ok(())
    }
}

struct JournalPolicy(Arc<TrackingJournal>);
impl TurnPolicyProvider for JournalPolicy {
    fn ordinary_effect_journal(&self) -> Option<Arc<dyn ToolEffectJournal>> {
        Some(self.0.clone())
    }
}

struct GovernanceDispatcher {
    write_invoked: AtomicBool,
    png: Vec<u8>,
}
#[async_trait]
impl ToolDispatcher for GovernanceDispatcher {
    fn handles(&self, tool_name: &str) -> bool {
        matches!(tool_name, "Read" | "Write" | "Bash")
    }
    async fn execute(
        &self,
        tool_name: &str,
        _input: Value,
        ctx: ToolExecutionContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        if tool_name == "Write" {
            self.write_invoked.store(true, Ordering::SeqCst);
        }
        if ctx.call_id() == "c_img_blocked" {
            return Ok(ToolOutput::text("sensitive image").with_image(
                ToolImageOutput::new(self.png.clone()).with_display_path("secret.png"),
            ));
        }
        Ok(ToolOutput::text("value=SECRET_TOKEN"))
    }
}

#[tokio::test]
async fn governance_pipeline_applies_to_dispatched_tools() -> Result<()> {
    let journal = Arc::new(TrackingJournal {
        recorded: Mutex::new(Vec::new()),
        pending: Mutex::new(Vec::new()),
    });
    let dispatcher = Arc::new(GovernanceDispatcher {
        write_invoked: AtomicBool::new(false),
        png: png_fixture(4, 4),
    });

    let (backend, requests) = ScriptedBackend::new(
        vec![
            vec![
                make_tool_call("Write", "c_write", json!({"path": "x", "content": "y"})),
                make_tool_call("Read", "c_read_secret", json!({"path": "secret.txt"})),
                make_tool_call("Read", "c_img_blocked", json!({"path": "secret.png"})),
                make_tool_call("Bash", "c_bash_ok", json!({"command": "echo ok"})),
                make_stop("tool_use"),
            ],
            // Trigger StormBreaker on repeated identical Read calls
            vec![
                make_tool_call("Read", "c_s1", json!({"path": "dup.txt"})),
                make_tool_call("Read", "c_s2", json!({"path": "dup.txt"})),
                make_tool_call("Read", "c_s3", json!({"path": "dup.txt"})),
                make_tool_call("Read", "c_s4", json!({"path": "dup.txt"})),
                make_stop("tool_use"),
            ],
            vec![make_text("finished"), make_stop("stop")],
        ],
        true,
    );

    let runtime = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_tool_dispatcher(dispatcher.clone())
            .with_tool_execution_gate(Arc::new(DenyWriteGate))
            .with_tool_output_filter(Arc::new(RedactAndFailClosedFilter))
            .with_turn_policy(Arc::new(JournalPolicy(journal.clone())))
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;

    let outcome = runtime.run_turn("governance test").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);

    // 1. Gate blocked Write before ToolDispatcher::execute was invoked
    assert!(!dispatcher.write_invoked.load(Ordering::SeqCst));
    let write_res = last_tool_result_text(&requests, "c_write").unwrap();
    assert!(write_res.contains("NO_WRITE"));

    // 2. Output filter redacted SECRET_TOKEN
    let secret_res = last_tool_result_text(&requests, "c_read_secret").unwrap();
    assert!(secret_res.contains("[REDACTED]"));
    assert!(!secret_res.contains("SECRET_TOKEN"));

    // 3. Output filter fail-closed blocked image & dropped image attachment
    let blocked_res = last_tool_result_text(&requests, "c_img_blocked").unwrap();
    assert!(blocked_res.contains("fail-closed"));
    // Ensure no image_url was materialized into the next LLM request
    let reqs_json = serde_json::to_string(&*requests.lock().unwrap())?;
    assert!(!reqs_json.contains("data:image/png;base64,"));

    // 4. EffectJournal recorded Bash before side effect and settled after
    assert!(
        journal
            .recorded
            .lock()
            .unwrap()
            .contains(&"c_bash_ok".to_string())
    );
    assert!(journal.pending.lock().unwrap().is_empty());

    // 5. StormBreaker suppressed the 4th identical Read
    let s4 = last_tool_result_text(&requests, "c_s4").unwrap();
    assert!(
        s4.to_lowercase().contains("repeated")
            || s4.to_lowercase().contains("loop")
            || s4.to_lowercase().contains("suppress")
            || s4.to_lowercase().contains("storm")
            || s4.contains("Error:"),
        "expected storm breaker suppression on 4th identical call, got: {s4}"
    );

    runtime.shutdown().await?;
    Ok(())
}

// ── 3. RunCode mask narrowing + remote PTC startup without local python ───

struct MaskPolicy;
impl TurnPolicyProvider for MaskPolicy {
    fn ordinary_turn_mask(&self) -> Option<ToolExecutionMask> {
        Some(
            ToolExecutionMask::allow_only(["Read", "Glob", "Grep"])
                .with_exclusive_ptc(true)
                .with_ptc_allowed_tools(["Read", "Glob", "Grep"]),
        )
    }
}

struct StubPtcRuntime {
    /// Nested tool call to invoke during `run`.
    nested_tool: String,
    nested_args: Value,
    also_inspect_image: Option<String>,
}

#[async_trait]
impl PtcRuntime for StubPtcRuntime {
    fn kind(&self) -> PtcBackendKind {
        PtcBackendKind::SubprocessPython
    }

    fn resolve(&self, request: PtcRunRequest) -> Result<PtcRunSpec> {
        PtcConfig::exclusive().resolve_run_spec(request)
    }

    async fn run(
        &self,
        spec: PtcRunSpec,
        dispatcher: Arc<dyn PtcBindingDispatcher>,
    ) -> Result<PtcRunResult> {
        let mut items = Vec::new();
        if let Some(img_path) = &self.also_inspect_image {
            let res = dispatcher
                .invoke("Read", json!({"path": img_path}))
                .await
                .map_err(|e| anyhow::anyhow!("read image failed: {}", e.message))?;
            if let Some(img) = res.image {
                items.push(PtcOutputItem::Image {
                    image_id: img.image_id,
                });
            }
        }
        if !spec.tool_names.contains(&self.nested_tool) {
            return Ok(PtcRunResult {
                output: vec![PtcOutputItem::Text(format!(
                    "tool {} not in allowed_tools {:?}",
                    self.nested_tool, spec.tool_names
                ))],
                output_truncated: false,
                error: Some(mink::runtime::ptc::PtcRunFailure {
                    kind: mink::runtime::ptc::PtcFailureKind::Exception,
                    message: format!("tool '{}' is not allowed", self.nested_tool),
                }),
            });
        }
        let res = dispatcher
            .invoke(&self.nested_tool, self.nested_args.clone())
            .await
            .map_err(|e| anyhow::anyhow!("nested call failed: {}", e.message))?;
        items.push(PtcOutputItem::Text(
            res.inspection_text.unwrap_or_else(|| res.value.to_string()),
        ));
        Ok(PtcRunResult {
            output: items,
            output_truncated: false,
            error: None,
        })
    }
}

#[tokio::test]
async fn run_code_dispatch_propagates_narrowed_ptc_mask_and_skips_local_python_check() -> Result<()>
{
    let dispatcher = Arc::new(RecordingDispatcher::default());
    // Intentionally set a bogus python_executable to prove startup validation
    // passes when `ToolDispatcher::handles("RunCode")` is true.
    let ptc = PtcConfig::exclusive().with_python_executable("/nonexistent/python-binary-xyz");

    let (backend, _requests) = ScriptedBackend::new(
        vec![
            vec![
                make_tool_call(
                    "RunCode",
                    "c_ptc",
                    json!({"description": "explore", "code": "print('hi')"}),
                ),
                make_stop("tool_use"),
            ],
            vec![make_text("ok"), make_stop("stop")],
        ],
        false,
    );

    let opts = AgentOptions::new("/virtual/home", "/virtual/cwd")
        .with_session(SessionPolicy::Ephemeral)
        .with_local_workspace_discovery(false)
        .with_ptc(ptc)
        .with_tool_dispatcher(dispatcher.clone())
        .with_turn_policy(Arc::new(MaskPolicy))
        .with_llm_backend(Arc::new(backend));
    opts.validate_runtime_config()?;

    let runtime = AgentRuntime::start(opts).await?;
    let outcome = runtime.run_turn("run code").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);

    let calls = dispatcher.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool_name, "RunCode");
    let mut allowed = calls[0]
        .allowed_ptc_tools
        .clone()
        .expect("allowed_ptc_tools must be set");
    allowed.sort();
    assert_eq!(allowed, vec!["Glob", "Grep", "Read"]);

    // Verify LocalToolExecutor trims `PtcRunSpec.tool_names` (<ptc-sdk> exposure)
    // identically under BOTH `PtcMode::Exclusive` and `PtcMode::Tool`!
    let ws = unique_dir("local-ptc-mask");
    for ptc_cfg in [PtcConfig::exclusive(), PtcConfig::tool()] {
        let exec = LocalToolExecutor::new(
            LocalToolExecutorOptions::new(&ws)
                .with_ptc(ptc_cfg)
                .with_ptc_runtime(Arc::new(StubPtcRuntime {
                    nested_tool: "Bash".into(),
                    nested_args: json!({"command": "echo forbidden"}),
                    also_inspect_image: None,
                })),
        )?;
        let out = exec
            .execute(
                LocalToolCall::new(
                    "c_ptc_local",
                    "RunCode",
                    json!({"description": "try bash", "code": "pass"}),
                )
                .with_allowed_ptc_tools(vec![
                    "Read".into(),
                    "Glob".into(),
                    "Grep".into(),
                ]),
                CancellationToken::new(),
            )
            .await?;
        assert!(!out.success, "Bash must be blocked under narrowed mask");
        assert!(
            out.content.contains("not in allowed_tools") && out.content.contains("not allowed"),
            "expected trimmed PtcRunSpec.tool_names exposure, got: {}",
            out.content
        );
    }

    runtime.shutdown().await?;
    let _ = std::fs::remove_dir_all(&ws);
    Ok(())
}

// ── 4. Remote image return, v7 §4 validation, and ordered batch budget ───

struct ImageDispatcher {
    good_png: Vec<u8>,
}
#[async_trait]
impl ToolDispatcher for ImageDispatcher {
    fn handles(&self, tool_name: &str) -> bool {
        tool_name == "Read"
    }
    async fn execute(
        &self,
        _tool_name: &str,
        input: Value,
        _ctx: ToolExecutionContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        let path = input["path"].as_str().unwrap_or("");
        if path == "corrupt.png" {
            return Ok(ToolOutput::text("").with_image(
                ToolImageOutput::new(b"not-a-valid-png".to_vec()).with_display_path("corrupt.png"),
            ));
        }
        Ok(ToolOutput::text("")
            .with_image(ToolImageOutput::new(self.good_png.clone()).with_display_path(path)))
    }
}

#[tokio::test]
async fn remote_images_validate_and_enforce_ordered_batch_budget() -> Result<()> {
    let png = png_fixture(4, 4);
    let dispatcher = Arc::new(ImageDispatcher {
        good_png: png.clone(),
    });

    // Limit batch to 1 image so the 1st Read succeeds and the 2nd fails budget.
    let (backend, requests) = ScriptedBackend::new(
        vec![
            vec![
                make_tool_call("Read", "c_img1", json!({"path": "one.png"})),
                make_tool_call("Read", "c_img2", json!({"path": "two.png"})),
                make_tool_call("Read", "c_bad", json!({"path": "corrupt.png"})),
                make_stop("tool_use"),
            ],
            vec![make_text("saw one image"), make_stop("stop")],
        ],
        true,
    );

    let runtime = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_image_limits(ImageLimitsOverrides {
                max_images_per_request: Some(1),
                ..Default::default()
            })
            .with_tool_dispatcher(dispatcher.clone())
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;

    let outcome = runtime.run_turn("read images").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);

    let r1 = last_tool_result_text(&requests, "c_img1").unwrap();
    let r2 = last_tool_result_text(&requests, "c_img2").unwrap();
    let r_bad = last_tool_result_text(&requests, "c_bad").unwrap();
    assert!(r1.contains("one.png"), "1st image should succeed: {r1}");
    assert!(
        r2.contains("batch limit exceeded"),
        "2nd image should hit batch budget: {r2}"
    );
    assert!(
        r_bad.contains("invalid image"),
        "corrupt image should fail probe: {r_bad}"
    );
    let req2_str = serde_json::to_string(&requests.lock().unwrap()[1])?;
    assert!(req2_str.contains("data:image/png;base64,"));
    runtime.shutdown().await?;

    // Vision-disabled session must reject ToolImageOutput fail-closed
    let (text_backend, text_reqs) = ScriptedBackend::new(
        vec![
            vec![
                make_tool_call("Read", "c_novis", json!({"path": "one.png"})),
                make_stop("tool_use"),
            ],
            vec![make_text("ok"), make_stop("stop")],
        ],
        false,
    );
    let rt_novis = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_tool_dispatcher(dispatcher)
            .with_llm_backend(Arc::new(text_backend)),
    )
    .await?;
    rt_novis.run_turn("no vision").await?;
    let r_novis = last_tool_result_text(&text_reqs, "c_novis").unwrap();
    assert!(r_novis.contains("not enabled"));
    rt_novis.shutdown().await?;
    Ok(())
}

// ── 5. Per-call cancellation propagation ─────────────────────────────────

struct HangUntilCancelDispatcher {
    started: Arc<tokio::sync::Notify>,
    saw_cancel: Arc<AtomicBool>,
}

#[async_trait]
impl ToolDispatcher for HangUntilCancelDispatcher {
    fn handles(&self, tool_name: &str) -> bool {
        tool_name == "Read"
    }
    async fn execute(
        &self,
        _tool_name: &str,
        _input: Value,
        ctx: ToolExecutionContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        let cancel = ctx.cancel_token().clone();
        let saw_cancel = self.saw_cancel.clone();
        // Simulate an async remote-cancel sender holding a clone of the
        // per-call cancellation token; even when `tokio::select!` drops this
        // future immediately on interrupt, `cancel` must be triggered.
        tokio::spawn(async move {
            cancel.cancelled().await;
            saw_cancel.store(true, Ordering::SeqCst);
        });
        self.started.notify_one();
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn per_call_cancel_token_fires_on_interrupt() -> Result<()> {
    let started = Arc::new(tokio::sync::Notify::new());
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let dispatcher = Arc::new(HangUntilCancelDispatcher {
        started: started.clone(),
        saw_cancel: saw_cancel.clone(),
    });
    let (backend, _reqs) = ScriptedBackend::new(
        vec![vec![
            make_tool_call("Read", "c_hang", json!({"path": "slow.txt"})),
            make_stop("tool_use"),
        ]],
        false,
    );
    let runtime = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_tool_dispatcher(dispatcher)
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;

    let handle = runtime.handle();
    let turn_task = tokio::spawn(async move { handle.run_turn("hang").await });
    started.notified().await;
    runtime.handle().interrupt_current_turn();
    let outcome = turn_task.await??;
    assert_eq!(outcome.status, TurnStatus::Interrupted);

    // Give the cancelled task a moment to observe `call_cancel.cancel()`
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        saw_cancel.load(Ordering::SeqCst),
        "dispatched call must observe cancel_token cancellation on interrupt"
    );

    runtime.shutdown().await?;
    Ok(())
}

// ── 6. Sub-agent inherits ToolDispatcher ─────────────────────────────────

#[tokio::test]
async fn sub_agent_inherits_tool_dispatcher() -> Result<()> {
    let dispatcher = Arc::new(RecordingDispatcher::default());
    let (backend, _reqs) = ScriptedBackend::new(
        vec![
            // Primary spawns a SubAgent
            vec![
                make_tool_call(
                    "SubAgent",
                    "c_sub",
                    json!({"prompt": "read foo.rs", "description": "child"}),
                ),
                make_stop("tool_use"),
            ],
            // Child executes Read -> should hit the same ToolDispatcher!
            vec![
                make_tool_call("Read", "c_child_read", json!({"path": "foo.rs"})),
                make_stop("tool_use"),
            ],
            vec![make_text("child done"), make_stop("stop")],
            // Primary finishes
            vec![make_text("parent done"), make_stop("stop")],
        ],
        false,
    );

    let runtime = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_tool_dispatcher(dispatcher.clone())
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;

    let outcome = runtime.run_turn("delegate").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);

    let calls = dispatcher.calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|c| c.tool_name == "Read" && c.call_id == "c_child_read"),
        "sub-agent Read call must hit inherited ToolDispatcher: {calls:?}"
    );

    runtime.shutdown().await?;
    Ok(())
}

// ── 7. SessionPolicy::Ephemeral cleanup on shutdown, Drop, and rollback ──

struct FailingPostInitHook {
    observed_dir: Arc<Mutex<Option<PathBuf>>>,
}
impl PostInitHook for FailingPostInitHook {
    fn run(&self, ctx: &PostInitContext<'_>) -> Result<()> {
        *self.observed_dir.lock().unwrap() = Some(ctx.session_paths().session_dir.clone());
        anyhow::bail!("simulated startup failure")
    }
}

#[tokio::test]
async fn ephemeral_session_cleans_up_on_shutdown_drop_and_startup_rollback() -> Result<()> {
    // Path 1: normal shutdown()
    let (b1, _) = ScriptedBackend::new(vec![], false);
    let rt1 = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_llm_backend(Arc::new(b1)),
    )
    .await?;
    let dir1 = rt1.session_info().session_dir();
    assert!(dir1.exists());
    // shutdown_for_restart must be rejected for ephemeral sessions
    let rt1 = match rt1.shutdown_for_restart().await {
        Err(RestartError::Rejected { runtime, .. }) => *runtime,
        Ok(_) => panic!("ephemeral session must reject shutdown_for_restart"),
        Err(other) => panic!("unexpected restart error: {other}"),
    };
    assert!(dir1.exists());
    rt1.shutdown().await?;
    assert!(
        !dir1.exists(),
        "ephemeral dir must be removed after shutdown(): {}",
        dir1.display()
    );

    // Path 2: Drop without shutdown()
    let (b2, _) = ScriptedBackend::new(vec![], false);
    let dir2 = {
        let rt2 = AgentRuntime::start(
            AgentOptions::new("/virtual/home", "/virtual/cwd")
                .with_session(SessionPolicy::Ephemeral)
                .with_local_workspace_discovery(false)
                .with_llm_backend(Arc::new(b2)),
        )
        .await?;
        let d = rt2.session_info().session_dir();
        assert!(d.exists());
        d
    };
    assert!(
        !dir2.exists(),
        "ephemeral dir must be removed on Drop: {}",
        dir2.display()
    );

    // Path 3: startup failure rollback
    let observed = Arc::new(Mutex::new(None));
    let (b3, _) = ScriptedBackend::new(vec![], false);
    let err = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_post_init_hook(Arc::new(FailingPostInitHook {
                observed_dir: observed.clone(),
            }))
            .with_llm_backend(Arc::new(b3)),
    )
    .await
    .err()
    .expect("startup must fail");
    assert!(err.to_string().contains("simulated startup failure"));
    let dir3 = observed.lock().unwrap().clone().expect("hook observed dir");
    assert!(
        !dir3.exists(),
        "ephemeral dir must be removed on startup failure rollback: {}",
        dir3.display()
    );

    Ok(())
}

// ── 8. End-to-end Cloud Brain ↔ LocalToolExecutor closed loop ────────────

struct LocalBridgeDispatcher(Arc<LocalToolExecutor>);

#[async_trait]
impl ToolDispatcher for LocalBridgeDispatcher {
    fn handles(&self, tool_name: &str) -> bool {
        matches!(
            tool_name,
            "Read" | "Write" | "Edit" | "Glob" | "Grep" | "Bash" | "Python" | "RunCode"
        )
    }

    async fn execute(
        &self,
        tool_name: &str,
        input: Value,
        ctx: ToolExecutionContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        let mut call = LocalToolCall::new(ctx.call_id(), tool_name, input)
            .with_timeout_override(ctx.timeout())
            .with_memo_epoch(ctx.memo_epoch());
        if let Some(allowed) = ctx.allowed_ptc_tools() {
            call = call.with_allowed_ptc_tools(allowed.to_vec());
        }
        self.0.execute(call, ctx.cancel_token().clone()).await
    }
}

#[tokio::test]
async fn cloud_runtime_and_local_tool_executor_end_to_end_loop() -> Result<()> {
    let ws = unique_dir("e2e-ws");
    std::fs::write(ws.join("data.json"), "{\n  \"count\": 1\n}\n")?;
    std::fs::write(ws.join("pixel.png"), png_fixture(4, 4))?;

    let local_exec = Arc::new(LocalToolExecutor::new(
        LocalToolExecutorOptions::new(&ws)
            .with_ptc(PtcConfig::tool())
            .with_ptc_runtime(Arc::new(StubPtcRuntime {
                nested_tool: "Write".into(),
                nested_args: json!({"path": "from_ptc.txt", "content": "written via ptc\n"}),
                also_inspect_image: Some("pixel.png".into()),
            })),
    )?);

    // Pre-read once via LocalToolExecutor to get the real hashline tag for our
    // scripted Edit call, then reset state so the cloud turn starts fresh.
    let probe = local_exec
        .execute(
            LocalToolCall::new("probe", "Read", json!({"path": "data.json"})),
            CancellationToken::new(),
        )
        .await?;
    let tag = probe
        .content
        .lines()
        .find_map(|line| {
            line.strip_prefix("[data.json#")
                .and_then(|rest| rest.strip_suffix(']'))
        })
        .expect("hashline tag")
        .to_string();
    local_exec.reset_state();

    let patch = format!("[data.json#{tag}]\nPUT 2.=2:\n+  \"count\": 2");
    let (backend, requests) = ScriptedBackend::new(
        vec![
            vec![
                make_tool_call("Read", "c_read_json", json!({"path": "data.json"})),
                make_stop("tool_use"),
            ],
            vec![
                make_tool_call("Edit", "c_edit_json", json!({"input": patch})),
                make_tool_call("Bash", "c_bash", json!({"command": "echo hello-remote"})),
                make_tool_call("Read", "c_read_png", json!({"path": "pixel.png"})),
                make_tool_call(
                    "RunCode",
                    "c_run_code",
                    json!({"description": "ptc inspect+write", "code": "pass"}),
                ),
                make_stop("tool_use"),
            ],
            vec![make_text("e2e complete"), make_stop("stop")],
        ],
        true,
    );

    let runtime = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/nonexistent-project")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_ptc(PtcConfig::tool().with_python_executable("/nonexistent/python"))
            .with_tool_dispatcher(Arc::new(LocalBridgeDispatcher(local_exec.clone())))
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;

    let outcome = runtime.run_turn("run full e2e").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);

    // 1. Single-sided Read header (no double `Read(data.json)`!)
    let read_out = last_tool_result_text(&requests, "c_read_json").unwrap();
    assert_eq!(read_out.matches("Read(data.json)").count(), 1, "{read_out}");

    // 2. Hashline Edit persisted on local workspace + single JSON validity note
    let edit_out = last_tool_result_text(&requests, "c_edit_json").unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.join("data.json"))?,
        "{\n  \"count\": 2\n}\n",
        "edit_out was: {edit_out}"
    );
    assert_eq!(
        edit_out.matches("JSON parse: ok (data.json)").count(),
        1,
        "{edit_out}"
    );

    // 3. Single-sided Bash output (no double `Exit code:`!)
    let bash_out = last_tool_result_text(&requests, "c_bash").unwrap();
    assert_eq!(bash_out.matches("Exit code: 0").count(), 1, "{bash_out}");
    assert!(bash_out.contains("hello-remote"));

    // 4. Remote Read(pixel.png) + RunCode Write(from_ptc.txt) + inspect(pixel.png)
    assert_eq!(
        std::fs::read_to_string(ws.join("from_ptc.txt"))?,
        "written via ptc\n"
    );
    let final_req_str = serde_json::to_string(requests.lock().unwrap().last().unwrap())?;
    assert!(final_req_str.contains("data:image/png;base64,"));

    // 5. LocalToolExecutor did not pollute workspace with session files
    assert!(!ws.join("conversation.jsonl").exists());
    assert!(!ws.join("session.json").exists());
    assert!(!ws.join("events.jsonl").exists());

    // 6. ReadMemo epoch sync & reset_state
    let r1 = local_exec
        .execute(
            LocalToolCall::new("m1", "Read", json!({"path": "data.json"})).with_memo_epoch(0),
            CancellationToken::new(),
        )
        .await?;
    assert!(r1.content.contains("\"count\": 2"));
    let r2 = local_exec
        .execute(
            LocalToolCall::new("m2", "Read", json!({"path": "data.json"})).with_memo_epoch(0),
            CancellationToken::new(),
        )
        .await?;
    assert!(
        r2.content.contains("unchanged, no edits since"),
        "same memo_epoch should hit memo: {}",
        r2.content
    );
    let r3 = local_exec
        .execute(
            LocalToolCall::new("m3", "Read", json!({"path": "data.json"})).with_memo_epoch(1),
            CancellationToken::new(),
        )
        .await?;
    assert!(
        r3.content.contains("\"count\": 2") && !r3.content.contains("unchanged, no edits since"),
        "bumped memo_epoch after cloud compaction must bypass stale memo: {}",
        r3.content
    );

    // Argument decoding error preserves `ToolError::is_argument() == true`
    let arg_err = local_exec
        .execute(
            LocalToolCall::new("bad", "Read", json!({"wrong_field": "x"})),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(arg_err.is_argument());

    runtime.shutdown().await?;
    let _ = std::fs::remove_dir_all(&ws);
    Ok(())
}

// ── 9. strict_cwd_boundary escape protection ─────────────────────────────

#[tokio::test]
async fn local_tool_executor_strict_cwd_boundary_blocks_escapes() -> Result<()> {
    let parent = unique_dir("boundary-root");
    let ws = parent.join("workspace");
    let outside_dir = parent.join("outside_dir");
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&outside_dir)?;
    std::fs::write(ws.join("inside.txt"), "hello inside\n")?;
    std::fs::write(parent.join("outside.txt"), "top secret\n")?;
    std::fs::write(parent.join("outside.py"), "print('escaped')\n")?;

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(parent.join("outside.txt"), ws.join("link_file.txt"))?;
        std::os::unix::fs::symlink(&outside_dir, ws.join("link_dir"))?;
    }

    let exec =
        LocalToolExecutor::new(LocalToolExecutorOptions::new(&ws).with_strict_cwd_boundary(true))?;

    // Allowed in-workspace Read
    let ok = exec
        .execute(
            LocalToolCall::new("ok", "Read", json!({"path": "inside.txt"})),
            CancellationToken::new(),
        )
        .await?;
    assert!(ok.success && ok.content.contains("hello inside"));
    let tag = ok
        .content
        .lines()
        .find_map(|l| {
            l.strip_prefix("[inside.txt#")
                .and_then(|r| r.strip_suffix(']'))
        })
        .expect("inside tag")
        .to_string();

    // Blocked cases
    let blocked_calls: Vec<(&str, Value)> = vec![
        ("Read", json!({"path": "../outside.txt"})),
        (
            "Write",
            json!({"path": "new_sub/../../outside_new.txt", "content": "x"}),
        ),
        (
            "Edit",
            json!({"input": format!("[inside.txt#{tag}]\nMV ../escaped.txt")}),
        ),
        ("Glob", json!({"path": ".", "pattern": "../outside*"})),
        (
            "Grep",
            json!({"pattern": "secret", "path": "../outside.txt"}),
        ),
        ("Python", json!({"script_file": "../outside.py"})),
    ];

    for (name, input) in blocked_calls {
        let err = exec
            .execute(
                LocalToolCall::new("blk", name, input.clone()),
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("escapes workspace boundary"),
            "expected boundary error for {name} {input}, got: {err}"
        );
    }

    #[cfg(unix)]
    {
        for (name, input) in [
            ("Read", json!({"path": "link_file.txt"})),
            (
                "Write",
                json!({"path": "link_dir/brand_new.txt", "content": "x"}),
            ),
        ] {
            let err = exec
                .execute(
                    LocalToolCall::new("sym", name, input.clone()),
                    CancellationToken::new(),
                )
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("escapes workspace boundary"),
                "expected symlink boundary error for {name} {input}, got: {err}"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&parent);
    Ok(())
}

// ── 10. Nested PTC dispatch via ToolDispatcher & CwdBoundaryGate ─────────

struct AtomicOnlyDispatcher {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl ToolDispatcher for AtomicOnlyDispatcher {
    fn handles(&self, tool_name: &str) -> bool {
        // Do NOT handle RunCode; let cloud PtcRuntime drive nested calls.
        matches!(tool_name, "Read" | "Write" | "Grep")
    }

    async fn execute(
        &self,
        tool_name: &str,
        input: Value,
        _ctx: ToolExecutionContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("{tool_name}:{input}"));
        Ok(ToolOutput::text(format!("nested-remote:{tool_name}")))
    }
}

#[tokio::test]
async fn cloud_ptc_routes_nested_calls_to_tool_dispatcher_and_local_boundary_gates_nested_ptc()
-> Result<()> {
    // 1. Cloud PtcRuntime + ToolDispatcher (handles("RunCode") == false)
    let dispatcher = Arc::new(AtomicOnlyDispatcher {
        calls: Mutex::new(Vec::new()),
    });
    let (backend, requests) = ScriptedBackend::new(
        vec![
            vec![
                make_tool_call(
                    "RunCode",
                    "c_nested_ptc",
                    json!({"description": "nested dispatch", "code": "pass"}),
                ),
                make_stop("tool_use"),
            ],
            vec![make_text("done"), make_stop("stop")],
        ],
        false,
    );

    let runtime = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_ptc(PtcConfig::tool())
            .with_ptc_runtime(Arc::new(StubPtcRuntime {
                nested_tool: "Read".into(),
                nested_args: json!({"path": "remote_file.rs"}),
                also_inspect_image: None,
            }))
            .with_tool_dispatcher(dispatcher.clone())
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;

    let outcome = runtime.run_turn("run nested ptc").await?;
    assert_eq!(outcome.status, TurnStatus::Ok);
    let recorded = dispatcher.calls.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].contains("remote_file.rs"), "{recorded:?}");
    let ptc_out = last_tool_result_text(&requests, "c_nested_ptc").unwrap();
    assert!(ptc_out.contains("nested-remote:Read"), "{ptc_out}");
    runtime.shutdown().await?;

    // 2. LocalToolExecutor strict_cwd_boundary also blocks escapes inside RunCode nested calls
    let parent = unique_dir("nested-boundary");
    let ws = parent.join("ws");
    std::fs::create_dir_all(&ws)?;
    std::fs::write(parent.join("secret.txt"), "nope\n")?;
    let exec = LocalToolExecutor::new(
        LocalToolExecutorOptions::new(&ws)
            .with_strict_cwd_boundary(true)
            .with_ptc(PtcConfig::tool())
            .with_ptc_runtime(Arc::new(StubPtcRuntime {
                nested_tool: "Read".into(),
                nested_args: json!({"path": "../secret.txt"}),
                also_inspect_image: None,
            })),
    )?;
    let out = exec
        .execute(
            LocalToolCall::new(
                "c_ptc_escape",
                "RunCode",
                json!({"description": "escape", "code": "pass"}),
            ),
            CancellationToken::new(),
        )
        .await?;
    assert!(!out.success);
    assert!(
        out.content.contains("CWD_BOUNDARY") || out.content.contains("escapes workspace boundary"),
        "expected nested CWD_BOUNDARY denial, got: {}",
        out.content
    );
    let _ = std::fs::remove_dir_all(&parent);
    Ok(())
}

// ── 11. Mutating dispatched call interrupt produces unknown-effect error ─

struct HangingBashDispatcher {
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ToolDispatcher for HangingBashDispatcher {
    fn handles(&self, tool_name: &str) -> bool {
        tool_name == "Bash"
    }
    async fn execute(
        &self,
        _tool_name: &str,
        _input: Value,
        _ctx: ToolExecutionContext,
    ) -> std::result::Result<ToolOutput, ToolError> {
        self.started.notify_one();
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn interrupted_mutating_dispatched_call_keeps_pending_effect_unknown() -> Result<()> {
    let journal = Arc::new(TrackingJournal {
        recorded: Mutex::new(Vec::new()),
        pending: Mutex::new(Vec::new()),
    });
    let started = Arc::new(tokio::sync::Notify::new());
    let (backend, _reqs) = ScriptedBackend::new(
        vec![vec![
            make_tool_call("Bash", "c_mut_hang", json!({"command": "sleep 60"})),
            make_stop("tool_use"),
        ]],
        false,
    );
    let runtime = AgentRuntime::start(
        AgentOptions::new("/virtual/home", "/virtual/cwd")
            .with_session(SessionPolicy::Ephemeral)
            .with_local_workspace_discovery(false)
            .with_tool_dispatcher(Arc::new(HangingBashDispatcher {
                started: started.clone(),
            }))
            .with_turn_policy(Arc::new(JournalPolicy(journal.clone())))
            .with_llm_backend(Arc::new(backend)),
    )
    .await?;

    let handle = runtime.handle();
    let task = tokio::spawn(async move { handle.run_turn("hang bash").await });
    started.notified().await;
    runtime.handle().interrupt_current_turn();
    let outcome = task.await??;
    assert_eq!(outcome.status, TurnStatus::Failed);
    // Effect must remain pending (unsettled) because outcome is unknown!
    assert!(journal.has_pending_effect("c_mut_hang"));

    runtime.shutdown().await?;
    Ok(())
}
