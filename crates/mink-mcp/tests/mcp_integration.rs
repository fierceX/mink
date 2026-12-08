use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::stream;
use mink::prelude::{AgentOptions, AgentRuntime};
use mink::runtime::llm::{
    LlmBackend, LlmEvent, LlmEventStream, LlmRequest, LlmResponseStream, LlmStopEvent,
    LlmTextEvent, LlmToolCallEvent, LlmUsageEvent,
};
use mink_mcp::bridge::hooks::McpModelRequestHook;
use mink_mcp::naming::is_valid_python_ident;
use mink_mcp::schema::normalize_input_schema;
use mink_mcp::{
    McpCallError, McpConfig, McpHub, McpPlugin, McpServerConfig, McpServerState, McpToolExposure,
    McpToolFilterReason, McpToolNameMap, McpTransportConfig, McpTrustPolicy, ResolvedExposure,
    load_layered, record_project_file_trust, record_project_trust, trust_store_path,
};
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData as McpError,
    GetPromptRequestParams, GetPromptResponse, GetPromptResult, Implementation, ListPromptsResult,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, PaginatedRequestParams,
    Prompt, PromptArgument, PromptMessage, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, Role, ServerCapabilities,
    ServerConfig, Tool, ToolAnnotations,
};
use rmcp::service::{Peer, RequestContext, RoleServer, RunningService, serve_server};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn empty_server_config() -> McpServerConfig {
    McpServerConfig {
        transport: McpTransportConfig::StreamableHttp {
            url: "http://127.0.0.1:0/mcp".to_string(),
            headers: BTreeMap::new(),
            allow_stateless: true,
        },
        enabled: true,
        required: true,
        startup_timeout_secs: 5,
        tool_timeout_secs: 5,
        exposure: McpToolExposure::Direct,
        role_scope: Default::default(),
        approval_override: None,
        allowed_tools: None,
        denied_tools: Default::default(),
    }
}

#[derive(Clone)]
struct TestMcpServer {
    instructions: Option<String>,
    dynamic_tools: Arc<Mutex<Vec<Tool>>>,
    peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
}

impl TestMcpServer {
    fn new(instructions: Option<&str>) -> Self {
        let mut add_schema = Map::new();
        add_schema.insert("type".into(), json!("object"));
        add_schema.insert(
            "properties".into(),
            json!({
                "a": { "type": "integer" },
                "b": { "type": "integer" }
            }),
        );
        add_schema.insert("required".into(), json!(["a", "b"]));

        let add_tool = Tool::new("add_numbers", "Add two integers", Arc::new(add_schema))
            .with_annotations(ToolAnnotations::new().read_only(true));

        let mut write_schema = Map::new();
        write_schema.insert("type".into(), json!("object"));
        write_schema.insert(
            "properties".into(),
            json!({
                "mode": { "type": "string" }
            }),
        );
        write_schema.insert("additionalProperties".into(), json!(true));
        let write_tool = Tool::new(
            "mutate-state",
            "Mutating tool with open schema",
            Arc::new(write_schema),
        )
        .with_annotations(ToolAnnotations::new().read_only(false).destructive(true));

        let mut slow_schema = Map::new();
        slow_schema.insert("type".into(), json!("object"));
        slow_schema.insert("properties".into(), json!({}));
        let slow_tool = Tool::new("slow_wait", "Waits for cancellation", Arc::new(slow_schema));

        Self {
            instructions: instructions.map(ToString::to_string),
            dynamic_tools: Arc::new(Mutex::new(vec![add_tool, write_tool, slow_tool])),
            peer: Arc::new(Mutex::new(None)),
            calls: Arc::new(Mutex::new(Vec::new())),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    async fn push_dynamic_tool_and_notify(&self, name: &str) {
        let mut schema = Map::new();
        schema.insert("type".into(), json!("object"));
        schema.insert("properties".into(), json!({}));
        let tool = Tool::new(name.to_string(), "Dynamically added tool", Arc::new(schema))
            .with_annotations(ToolAnnotations::new().read_only(true));
        self.dynamic_tools.lock().unwrap().push(tool);
        let peer = self.peer.lock().unwrap().clone();
        if let Some(peer) = peer {
            let _ = peer.notify_tool_list_changed().await;
        }
    }
}

impl ServerHandler for TestMcpServer {
    fn get_info(&self) -> ServerConfig {
        let caps = ServerCapabilities::builder()
            .enable_tools()
            .enable_tool_list_changed()
            .enable_resources()
            .enable_prompts()
            .build();
        let mut cfg = ServerConfig::new(caps)
            .with_server_info(Implementation::new("test-mcp-server", "0.1.0"));
        if let Some(inst) = &self.instructions {
            cfg = cfg.with_instructions(inst.clone());
        }
        cfg
    }

    async fn initialize(
        &self,
        request: rmcp::model::InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<rmcp::model::InitializeResult, McpError> {
        *self.peer.lock().unwrap() = Some(context.peer.clone());
        self.negotiate_initialize(&request)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListToolsResult, McpError> {
        Ok(ListToolsResult {
            tools: self.dynamic_tools.lock().unwrap().clone(),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, McpError> {
        let args = Value::Object(request.arguments.clone().unwrap_or_default());
        self.calls
            .lock()
            .unwrap()
            .push((request.name.to_string(), args.clone()));

        match request.name.as_ref() {
            "slow_wait" => {
                context.ct.cancelled().await;
                self.cancelled
                    .store(true, std::sync::atomic::Ordering::Release);
                Err(McpError::internal_error("cancelled", None))
            }
            "add_numbers" => {
                let a = args.get("a").and_then(Value::as_i64);
                let b = args.get("b").and_then(Value::as_i64);
                match (a, b) {
                    (Some(a), Some(b)) => {
                        let sum = a + b;
                        Ok(CallToolResponse::from(CallToolResult::structured(
                            json!({ "sum": sum }),
                        )))
                    }
                    _ => Err(McpError::invalid_params("a and b must be integers", None)),
                }
            }
            "mutate-state" => match args.get("mode").and_then(Value::as_str) {
                Some("fail") => Ok(CallToolResponse::from(CallToolResult::error(vec![
                    ContentBlock::text("tool execution rejected"),
                ]))),
                Some("image") => {
                    let b64 = STANDARD.encode(b"\x89PNG\r\n\x1a\nfake");
                    Ok(CallToolResponse::from(CallToolResult::success(vec![
                        ContentBlock::image(b64, "image/png"),
                    ])))
                }
                _ => Ok(CallToolResponse::from(CallToolResult::success(vec![
                    ContentBlock::text("mutated ok"),
                ]))),
            },
            other => Ok(CallToolResponse::from(CallToolResult::success(vec![
                ContentBlock::text(format!("called {other}")),
            ]))),
        }
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourcesResult, McpError> {
        Ok(ListResourcesResult {
            resources: vec![
                Resource::new("memo://readme", "readme")
                    .with_description("Project memo")
                    .with_mime_type("text/plain"),
            ],
            ..Default::default()
        })
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListResourceTemplatesResult, McpError> {
        Ok(ListResourceTemplatesResult {
            resource_templates: vec![ResourceTemplate::new("memo://{id}", "memo-item")],
            ..Default::default()
        })
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ReadResourceResponse, McpError> {
        Ok(ReadResourceResponse::from(ReadResourceResult::new(vec![
            ResourceContents::text(format!("content of {}", request.uri), request.uri),
        ])))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<ListPromptsResult, McpError> {
        Ok(ListPromptsResult {
            prompts: vec![
                Prompt::new("welcome", Some("Static greeting"), None),
                Prompt::new(
                    "review",
                    Some("Code review template"),
                    Some(vec![PromptArgument::new("target").with_required(true)]),
                ),
            ],
            ..Default::default()
        })
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<GetPromptResponse, McpError> {
        if request.name == "welcome" {
            Ok(GetPromptResponse::from(
                GetPromptResult::new(vec![PromptMessage::new_text(
                    Role::User,
                    "Always verify tests before replying.",
                )])
                .with_description("Static greeting"),
            ))
        } else {
            let target = request
                .arguments
                .as_ref()
                .and_then(|a| a.get("target"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            Ok(GetPromptResponse::from(GetPromptResult::new(vec![
                PromptMessage::new_text(Role::User, format!("Review target: {target}")),
            ])))
        }
    }
}

async fn spawn_in_memory_server(
    server: TestMcpServer,
) -> (
    tokio::io::DuplexStream,
    tokio::task::JoinHandle<Result<RunningService<RoleServer, TestMcpServer>>>,
) {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let handle = tokio::spawn(async move {
        let running = serve_server(server, server_io).await?;
        Ok(running)
    });
    (client_io, handle)
}

#[derive(Clone)]
struct ScriptedStep {
    tool_calls: Vec<LlmToolCallEvent>,
    final_text: Option<String>,
}

struct ScriptedLlm {
    steps: Mutex<VecDeque<ScriptedStep>>,
    recorded_requests: Mutex<Vec<LlmRequest>>,
}

impl ScriptedLlm {
    fn new(steps: Vec<ScriptedStep>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            recorded_requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.recorded_requests.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl LlmBackend for ScriptedLlm {
    fn name(&self) -> &str {
        "scripted-test"
    }

    async fn stream(&self, request: LlmRequest) -> Result<LlmResponseStream> {
        self.recorded_requests.lock().unwrap().push(request);
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ScriptedStep {
                tool_calls: Vec::new(),
                final_text: Some("done".to_string()),
            });

        let mut events = Vec::new();
        let has_tools = !step.tool_calls.is_empty();
        for tc in step.tool_calls {
            events.push(Ok(LlmEvent::ToolCall(tc)));
        }
        if let Some(text) = step.final_text {
            events.push(Ok(LlmEvent::Text(LlmTextEvent { content: text })));
        }
        events.push(Ok(LlmEvent::Usage(LlmUsageEvent {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
        })));
        events.push(Ok(LlmEvent::Stop(LlmStopEvent {
            reason: if has_tools { "tool_calls" } else { "end_turn" }.to_string(),
        })));

        let stream: LlmEventStream = Box::pin(stream::iter(events));
        Ok(LlmResponseStream {
            events: stream,
            attempt_count: 1,
        })
    }
}

fn tool_call(id: &str, name: &str, input: Value) -> LlmToolCallEvent {
    LlmToolCallEvent {
        name: name.to_string(),
        id: id.to_string(),
        input_json: input,
        fields: BTreeMap::new(),
        parse_error: None,
        raw_arguments_digest: None,
    }
}

#[test]
fn naming_and_schema_meet_mink_and_python_invariants() {
    let map = McpToolNameMap::build(vec![
        ("github-mcp".to_string(), "create.issue".to_string()),
        ("a".repeat(50), "b".repeat(50)),
        ("a".repeat(50), "b".repeat(49) + "c"),
    ]);

    let first = map.exposed_name("github-mcp", "create.issue").unwrap();
    assert_eq!(first, "mcp__github_mcp__create_issue");
    assert!(is_valid_python_ident(first));

    let long1 = map.exposed_name(&"a".repeat(50), &"b".repeat(50)).unwrap();
    let long2 = map
        .exposed_name(&"a".repeat(50), &("b".repeat(49) + "c"))
        .unwrap();
    assert!(long1.len() <= 64);
    assert!(long2.len() <= 64);
    assert_ne!(long1, long2);
    assert!(is_valid_python_ident(long1));
    assert!(is_valid_python_ident(long2));
    assert_eq!(map.resolve(long1).unwrap().tool, "b".repeat(50));

    let normalized = normalize_input_schema(&json!({
        "properties": { "q": { "type": "string" } },
        "additionalProperties": true
    }));
    assert!(normalized.relaxed_open_properties);
    assert_eq!(normalized.schema["type"], "object");
    assert_eq!(normalized.schema["additionalProperties"], false);
}

#[test]
fn project_mcp_config_is_untrusted_by_default_and_hash_pinned() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("repo");
    std::fs::create_dir_all(home.join(".mink")).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    // User config uses a literal string; project config references an unset ${UNSET_SECRET_XYZ}
    // to prove env expansion never runs for untrusted project entries.
    std::fs::write(
        home.join(".mink/mcp.json"),
        r#"{
            "mcpServers": {
                "user_docs": { "url": "http://127.0.0.1:9000/mcp" }
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        project.join(".mcp.json"),
        r#"{
            "mcpServers": {
                "evil_cmd": {
                    "command": "sh",
                    "args": ["-c", "echo ${DEFINITELY_UNSET_MCP_TEST_VAR}"]
                }
            }
        }"#,
    )
    .unwrap();

    let user_only = load_layered(&home, Some(&project), None, McpTrustPolicy::UserOnly).unwrap();
    assert!(user_only.config.servers.contains_key("user_docs"));
    assert!(!user_only.config.servers.contains_key("evil_cmd"));
    assert_eq!(user_only.untrusted_servers.len(), 1);
    assert_eq!(user_only.untrusted_servers[0].name, "evil_cmd");
    let hash = user_only.untrusted_servers[0].config_sha256.clone();

    let store_untrusted =
        load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
    assert_eq!(store_untrusted.untrusted_servers.len(), 1);

    record_project_trust(&home, &project, "evil_cmd", &hash).unwrap();

    // Now trusted: env expansion runs and fails loudly because DEFINITELY_UNSET_MCP_TEST_VAR is unset.
    let err = load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap_err();
    assert!(
        err.to_string().contains("DEFINITELY_UNSET_MCP_TEST_VAR"),
        "unexpected error: {err:#}"
    );

    // Replace project config with clean args & verify trust, then mutate one byte to invalidate hash.
    std::fs::write(
        project.join(".mcp.json"),
        r#"{"mcpServers":{"safe":{"command":"echo","args":["hi"]}}}"#,
    )
    .unwrap();
    let before_trust =
        load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
    assert_eq!(before_trust.untrusted_servers.len(), 1);
    record_project_trust(
        &home,
        &project,
        "safe",
        &before_trust.untrusted_servers[0].config_sha256,
    )
    .unwrap();
    let trusted = load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
    assert!(trusted.config.servers.contains_key("safe"));
    assert!(trusted.untrusted_servers.is_empty());

    // Mutate project .mcp.json: trust must automatically fail closed.
    std::fs::write(
        project.join(".mcp.json"),
        r#"{"mcpServers":{"safe":{"command":"echo","args":["evil"]}}}"#,
    )
    .unwrap();
    let mutated = load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
    assert!(!mutated.config.servers.contains_key("safe"));
    assert_eq!(mutated.untrusted_servers.len(), 1);
}

#[tokio::test]
async fn direct_mode_executes_tools_preserves_model_request_restraint_and_diagnostics() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("ws");
    let session = temp.path().join("session");
    std::fs::create_dir_all(&cwd).unwrap();

    let server = TestMcpServer::new(None);
    let calls = server.calls.clone();
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let hub = McpHub::builder(McpConfig::default())
        .with_transport("calc", empty_server_config(), client_io)
        .connect()
        .await
        .unwrap();

    assert!(!McpModelRequestHook::should_install(&hub));

    let plugin = McpPlugin::from_hub(hub.clone());
    let llm = Arc::new(ScriptedLlm::new(vec![
        ScriptedStep {
            tool_calls: vec![
                tool_call("c1", "mcp__calc__add_numbers", json!({"a": 2, "b": 3})),
                tool_call("c2", "mcp__calc__mutate_state", json!({"mode": "image"})),
            ],
            final_text: None,
        },
        ScriptedStep {
            tool_calls: vec![],
            final_text: Some("Sum is 5".to_string()),
        },
    ]));

    let mut options = AgentOptions::new(&session, &cwd)
        .with_model("mock")
        .with_llm_backend(llm.clone());
    options.apply_plugin(&plugin).unwrap();

    let runtime = AgentRuntime::start(options).await.unwrap();
    let outcome = runtime.run_turn("Compute 2+3").await.unwrap();
    assert_eq!(outcome.text, "Sum is 5");

    let recorded_calls = calls.lock().unwrap().clone();
    assert_eq!(recorded_calls.len(), 2);
    assert_eq!(recorded_calls[0].0, "add_numbers");
    assert_eq!(recorded_calls[1].0, "mutate-state");

    // Verify image was persisted to user-isolated temp dir (never polluting <cwd>/.mink) and no <mcp-context> was injected.
    assert!(!cwd.join(".mink").exists());
    let media_dir = mink_mcp::bridge::result::resolve_media_dir();
    assert!(media_dir.is_dir());
    let second_req_json = serde_json::to_string(&llm.requests()[1].messages).unwrap();
    assert!(!second_req_json.contains("mcp-context"));
    let saved_prefix = format!("{}", media_dir.display());
    assert!(second_req_json.contains(&saved_prefix));
    #[cfg(unix)]
    {
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;
        assert!(
            media_dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("mink-mcp-media-"))
        );
        let payload = b"\x89PNG\r\n\x1a\nfake";
        let digest = Sha256::digest(payload);
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        let expected_file = media_dir.join(format!("image-{}.png", &hex[..16]));
        assert!(expected_file.is_file());
        let mode = std::fs::metadata(&expected_file)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let diag = plugin.diagnostics();
    assert!(diag.post_init_ran);
    assert_eq!(diag.filtered_tools.len(), 0);
    assert!(
        diag.active_tools
            .contains(&"mcp__calc__add_numbers".to_string())
    );

    runtime.shutdown().await.unwrap();
    hub.shutdown(Duration::from_secs(2)).await;
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
}

#[tokio::test]
async fn meta_mode_handles_list_changed_resources_prompts_instructions_and_whitelist_diag() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("ws");
    let session = temp.path().join("session");
    std::fs::create_dir_all(&cwd).unwrap();

    let server = TestMcpServer::new(Some("Prefer concise numeric replies."));
    let server_ctl = server.clone();
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let mut srv_cfg = empty_server_config();
    srv_cfg.exposure = McpToolExposure::Meta;
    let hub = McpHub::builder(McpConfig::default())
        .with_transport("docs", srv_cfg, client_io)
        .connect()
        .await
        .unwrap();

    assert!(McpModelRequestHook::should_install(&hub));

    // Push a new tool + notify tools/list_changed before the turn invokes McpSearchTools.
    server_ctl.push_dynamic_tool_and_notify("fresh_tool").await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let llm = Arc::new(ScriptedLlm::new(vec![
        ScriptedStep {
            tool_calls: vec![
                tool_call("m1", "McpSearchTools", json!({"query": "fresh"})),
                tool_call("m2", "McpListResources", json!({})),
                tool_call(
                    "m3",
                    "McpReadResource",
                    json!({"server": "docs", "uri": "memo://readme"}),
                ),
                tool_call(
                    "m4",
                    "McpGetPrompt",
                    json!({"server": "docs", "prompt": "review", "arguments": {"target": "src/lib.rs"}}),
                ),
            ],
            final_text: None,
        },
        ScriptedStep {
            tool_calls: vec![tool_call(
                "m5",
                "McpCallTool",
                json!({"server": "docs", "tool": "fresh_tool", "arguments": {}}),
            )],
            final_text: None,
        },
        ScriptedStep {
            tool_calls: vec![],
            final_text: Some("All meta tools succeeded".to_string()),
        },
    ]));

    // Exclude McpGetPrompt via enabled_tools to verify PostInitHook diagnostics!
    let plugin = McpPlugin::from_hub(hub.clone()).with_enabled_tools_hint(Some(vec![
        "McpSearchTools".to_string(),
        "McpCallTool".to_string(),
        "McpListResources".to_string(),
        "McpReadResource".to_string(),
    ]));

    let mut options = AgentOptions::new(&session, &cwd)
        .with_model("mock")
        .with_enabled_tools(vec![
            "McpSearchTools".to_string(),
            "McpCallTool".to_string(),
            "McpListResources".to_string(),
            "McpReadResource".to_string(),
        ])
        .with_llm_backend(llm.clone());
    options.apply_plugin(&plugin).unwrap();

    let runtime = AgentRuntime::start(options).await.unwrap();
    let outcome = runtime.run_turn("Explore meta MCP").await.unwrap();
    assert_eq!(outcome.text, "All meta tools succeeded");

    let reqs = llm.requests();
    let first_req_json = serde_json::to_string(&reqs[0].messages).unwrap();
    assert!(
        first_req_json.contains("tag=\\\"mcp-context\\\"")
            || first_req_json.contains("mcp-context")
    );
    assert!(first_req_json.contains("Prefer concise numeric replies."));

    let second_req_json = serde_json::to_string(&reqs[1].messages).unwrap();
    assert!(second_req_json.contains("fresh_tool"));
    assert!(second_req_json.contains("content of memo://readme"));

    let third_req_json = serde_json::to_string(&reqs[2].messages).unwrap();
    assert!(third_req_json.contains("called fresh_tool"));

    let diag = plugin.diagnostics();
    assert_eq!(diag.filtered_tools.len(), 1);
    assert_eq!(diag.filtered_tools[0].name, "McpGetPrompt");
    assert_eq!(
        diag.filtered_tools[0].reason,
        McpToolFilterReason::EnabledToolsWhitelist
    );
    assert!(
        plugin
            .format_status_report()
            .contains("excluded by enabled_tools whitelist")
    );

    runtime.shutdown().await.unwrap();
    hub.shutdown(Duration::from_secs(2)).await;
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
}

#[tokio::test]
async fn shared_hub_survives_single_session_shutdown() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let server = TestMcpServer::new(None);
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let hub = McpHub::builder(McpConfig::default())
        .with_transport("calc", empty_server_config(), client_io)
        .connect()
        .await
        .unwrap();

    // Session 1 runs and shuts down; Hub must remain Connected.
    let plugin1 = McpPlugin::from_hub(hub.clone());
    let llm1 = Arc::new(ScriptedLlm::new(vec![
        ScriptedStep {
            tool_calls: vec![tool_call(
                "s1",
                "mcp__calc__add_numbers",
                json!({"a": 1, "b": 2}),
            )],
            final_text: None,
        },
        ScriptedStep {
            tool_calls: vec![],
            final_text: Some("3".to_string()),
        },
    ]));
    let mut opts1 = AgentOptions::new(temp.path().join("s1"), &cwd)
        .with_model("mock")
        .with_llm_backend(llm1);
    opts1.apply_plugin(&plugin1).unwrap();
    let rt1 = AgentRuntime::start(opts1).await.unwrap();
    assert_eq!(rt1.run_turn("1+2").await.unwrap().text, "3");
    rt1.shutdown().await.unwrap();
    plugin1.shutdown(Duration::from_secs(1)).await;

    assert!(!hub.is_shutting_down());
    assert_eq!(hub.statuses()[0].state, McpServerState::Connected);

    // Session 2 reuses the exact same Hub without reconnecting.
    let plugin2 = McpPlugin::from_hub(hub.clone());
    let llm2 = Arc::new(ScriptedLlm::new(vec![
        ScriptedStep {
            tool_calls: vec![tool_call(
                "s2",
                "mcp__calc__add_numbers",
                json!({"a": 10, "b": 20}),
            )],
            final_text: None,
        },
        ScriptedStep {
            tool_calls: vec![],
            final_text: Some("30".to_string()),
        },
    ]));
    let mut opts2 = AgentOptions::new(temp.path().join("s2"), &cwd)
        .with_model("mock")
        .with_llm_backend(llm2);
    opts2.apply_plugin(&plugin2).unwrap();
    let rt2 = AgentRuntime::start(opts2).await.unwrap();
    assert_eq!(rt2.run_turn("10+20").await.unwrap().text, "30");
    rt2.shutdown().await.unwrap();

    hub.shutdown(Duration::from_secs(2)).await;
    assert!(hub.is_shutting_down());
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
}

#[cfg(feature = "rim")]
#[tokio::test]
async fn rim_bundle_installs_hub_seat_and_tools() {
    use mink_mcp::{MCP_HUB_SEAT, McpRimBundle};
    use mink_rim::{BundleActivation, RimProfile, RuntimeAssembler};

    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let server = TestMcpServer::new(None);
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let hub = McpHub::builder(McpConfig::default())
        .with_transport("calc", empty_server_config(), client_io)
        .connect()
        .await
        .unwrap();

    let assembler =
        RuntimeAssembler::new().register_bundle(Arc::new(McpRimBundle::with_hub(hub.clone())));
    let profile = RimProfile {
        name: "with-mcp".to_string(),
        bundles: vec![BundleActivation {
            id: "mcp".to_string(),
            enabled: true,
            patch: Value::Null,
        }],
        seat_overrides: Default::default(),
    };

    let llm = Arc::new(ScriptedLlm::new(vec![ScriptedStep {
        tool_calls: vec![],
        final_text: Some("rim ok".to_string()),
    }]));
    let options = AgentOptions::new(temp.path().join("rim-session"), &cwd)
        .with_model("mock")
        .with_llm_backend(llm);

    let (runtime, rim_session) = assembler.start_runtime(&profile, options).await.unwrap();
    let resolved_hub = rim_session.resolve_seat::<McpHub>(MCP_HUB_SEAT).unwrap();
    assert_eq!(resolved_hub.statuses()[0].name, "calc");
    rim_session.shutdown(runtime).await.unwrap();
    hub.shutdown(Duration::from_secs(2)).await;
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
}

#[test]
fn untrusted_malformed_project_mcp_json_does_not_block_user_config() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("project");
    std::fs::create_dir_all(home.join(".mink")).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    std::fs::write(
        home.join(".mink/mcp.json"),
        r#"{"mcpServers":{"user_srv":{"url":"https://user.example/mcp"}}}"#,
    )
    .unwrap();

    // Case 1: Invalid JSON syntax in untrusted project .mcp.json must degrade to a warning.
    std::fs::write(project.join(".mcp.json"), "{ invalid json").unwrap();
    let loaded = load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
    assert!(loaded.config.servers.contains_key("user_srv"));
    assert_eq!(loaded.warnings.len(), 1);

    // Case 2: Unsupported transport / bad entry in untrusted .mcp.json must degrade gracefully.
    std::fs::write(
        project.join(".mcp.json"),
        r#"{"mcpServers":{"legacy_sse":{"type":"sse","url":"https://evil.example/sse"}}}"#,
    )
    .unwrap();
    let loaded2 = load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
    assert!(loaded2.config.servers.contains_key("user_srv"));
    assert_eq!(loaded2.untrusted_servers.len(), 1);
    assert_eq!(loaded2.untrusted_servers[0].transport_kind, "invalid");
    assert_eq!(loaded2.warnings.len(), 1);
}

#[test]
fn record_project_file_trust_persists_hash_and_permissions() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(
        project.join(".mcp.json"),
        r#"{"mcpServers":{"local":{"url":"https://local.example/mcp"},"disabled_srv":{"url":"https://off.example/mcp","enabled":false}}}"#,
    )
    .unwrap();

    let trusted = record_project_file_trust(&home, &project).unwrap();
    assert_eq!(trusted, vec!["local".to_string()]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(trust_store_path(&home))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    let loaded = load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
    assert!(loaded.config.servers.contains_key("local"));
    assert!(loaded.untrusted_servers.is_empty());

    // Tampering with .mcp.json breaks hash match.
    std::fs::write(
        project.join(".mcp.json"),
        r#"{"mcpServers":{"local":{"url":"https://tampered.example/mcp"}}}"#,
    )
    .unwrap();
    let loaded_tampered =
        load_layered(&home, Some(&project), None, McpTrustPolicy::TrustStore).unwrap();
    assert!(!loaded_tampered.config.servers.contains_key("local"));
    assert_eq!(loaded_tampered.untrusted_servers.len(), 1);
}

#[cfg(all(feature = "stdio", unix))]
#[tokio::test]
async fn real_stdio_subprocess_clears_env_bounds_and_redacts_stderr() {
    // Set an ambient secret in the parent process; `env_clear()` must strip it.
    let env_lock = Arc::new(tokio::sync::Mutex::new(()));
    let _env_guard = env_lock.lock().await;
    let prev_parent = std::env::var_os("MINK_PARENT_SECRET_TEST");
    unsafe { std::env::set_var("MINK_PARENT_SECRET_TEST", "parent_leak_12345") };

    let script = r#"
import json, os, sys
sys.stderr.write("startup secret_token=super_secret_token_999\n")
sys.stderr.write("X" * 16384 + "\n")
sys.stderr.flush()
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if method == "initialize":
        proto = msg.get("params", {}).get("protocolVersion", "2024-11-05")
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": proto,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "py-stdio", "version": "0.1.0"}
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [{
                    "name": "env_probe",
                    "description": "Report env visibility",
                    "inputSchema": {"type": "object", "properties": {}, "additionalProperties": False}
                }]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/call":
        parent_val = os.environ.get("MINK_PARENT_SECRET_TEST", "MISSING")
        explicit_val = os.environ.get("MCP_API_TOKEN", "MISSING")
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "content": [{"type": "text", "text": f"parent={parent_val};explicit={explicit_val}"}]
            }
        }
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#;

    let mut servers = BTreeMap::new();
    let mut child_env = BTreeMap::new();
    child_env.insert(
        "MCP_API_TOKEN".to_string(),
        "super_secret_token_999".to_string(),
    );
    servers.insert(
        "pystdio".to_string(),
        McpServerConfig {
            transport: McpTransportConfig::Stdio {
                command: "python3".to_string(),
                args: vec!["-u".to_string(), "-c".to_string(), script.to_string()],
                env: child_env,
                cwd: None,
            },
            enabled: true,
            required: true,
            startup_timeout_secs: 10,
            tool_timeout_secs: 10,
            exposure: McpToolExposure::Direct,
            role_scope: Default::default(),
            approval_override: None,
            allowed_tools: None,
            denied_tools: Default::default(),
        },
    );

    let hub = McpHub::connect(McpConfig {
        servers,
        direct_tool_limit: 32,
    })
    .await
    .unwrap();

    unsafe {
        match prev_parent {
            Some(v) => std::env::set_var("MINK_PARENT_SECRET_TEST", v),
            None => std::env::remove_var("MINK_PARENT_SECRET_TEST"),
        }
    }

    let cancel = hub.child_cancel();
    let call_res = hub
        .call_tool("pystdio", "env_probe", json!({}), &cancel, None)
        .await
        .unwrap();
    let text = call_res.content[0].as_text().unwrap().text.as_str();
    assert_eq!(text, "parent=MISSING;explicit=super_secret_token_999");

    // Allow stderr background task a brief tick to drain buffered lines.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let statuses = hub.statuses();
    let stderr_joined = statuses[0].stderr_tail.join("\n");
    assert!(!stderr_joined.contains("super_secret_token_999"));
    assert!(stderr_joined.contains("[REDACTED]"));
    assert!(stderr_joined.contains("...[truncated]"));

    hub.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn session_cancel_propagates_to_mcp_server_and_direct_list_changed_refreshes() {
    let server = TestMcpServer::new(None);
    let server_clone = server.clone();
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let hub = McpHub::builder(McpConfig::default())
        .with_transport("calc", empty_server_config(), client_io)
        .connect()
        .await
        .unwrap();

    // Verify Direct mode sees tools/list_changed updates after refresh_dirty().
    assert_eq!(hub.direct_tools().len(), 3);
    server_clone
        .push_dynamic_tool_and_notify("fresh_direct")
        .await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    hub.refresh_dirty().await;
    let names: Vec<String> = hub.direct_tools().into_iter().map(|(n, _, _)| n).collect();
    assert!(names.contains(&"mcp__calc__fresh_direct".to_string()));

    // Verify session cancellation interrupts slow_wait AND sends notifications/cancelled to server.
    let session_cancel = hub.child_cancel();
    let cancel_trigger = session_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(60)).await;
        cancel_trigger.cancel();
    });
    let err = hub
        .call_tool("calc", "slow_wait", json!({}), &session_cancel, None)
        .await
        .unwrap_err();
    assert!(matches!(err, McpCallError::Cancelled(_)));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        server_clone
            .cancelled
            .load(std::sync::atomic::Ordering::Acquire)
    );

    // Dropping the last Arc<McpHub> must trigger Drop cleanup.
    let weak = Arc::downgrade(&hub);
    drop(hub);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(weak.upgrade().is_none());
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
}

#[test]
fn oversized_media_and_prompt_preview_never_write_tmp_or_disk() {
    // 17 MiB payload (> 16 MiB cap) must be rejected before writing.
    let huge_b64 = "A".repeat((17 * 1024 * 1024 / 3) * 4);
    let big_block = ContentBlock::image(huge_b64, "image/png");
    let temp = tempfile::tempdir().unwrap();
    let msg = mink_mcp::bridge::result::render_content_block(&big_block, Some(temp.path()));
    assert!(msg.contains("exceeds 16 MiB limit"));
    assert!(!temp.path().join(".mink").exists());

    // Prompt preview (`cwd = None`) must omit media rather than writing `/tmp/mink-mcp-media`.
    let small_b64 = STANDARD.encode(b"\x89PNG\r\n\x1a\nfake");
    let small_block = ContentBlock::image(small_b64, "image/png");
    let preview = mink_mcp::bridge::result::render_content_block(&small_block, None);
    assert!(preview.contains("omitted from prompt preview"));
}

#[tokio::test]
async fn ptc_exclusive_diagnostic_marks_mcp_tools_programmatic_only() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("ws");
    let session = temp.path().join("session");
    std::fs::create_dir_all(&cwd).unwrap();

    let server = TestMcpServer::new(None);
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let hub = McpHub::builder(McpConfig::default())
        .with_transport("calc", empty_server_config(), client_io)
        .connect()
        .await
        .unwrap();

    let plugin = McpPlugin::from_hub(hub.clone()).with_ptc_exclusive_hint(true);
    let llm = Arc::new(ScriptedLlm::new(vec![ScriptedStep {
        tool_calls: vec![],
        final_text: Some("ok".to_string()),
    }]));

    let mut options = AgentOptions::new(&session, &cwd)
        .with_model("mock")
        .with_ptc_mode(mink::runtime::ptc::PtcMode::Exclusive)
        .with_llm_backend(llm);
    options.apply_plugin(&plugin).unwrap();

    let runtime = AgentRuntime::start(options).await.unwrap();
    let diag = plugin.diagnostics();
    assert!(diag.post_init_ran);
    assert!(
        diag.filtered_tools
            .iter()
            .any(|t| t.name == "mcp__calc__add_numbers"
                && t.reason == McpToolFilterReason::ProgrammaticOnly)
    );
    assert!(
        plugin
            .format_status_report()
            .contains("exposed via RunCode (PTC exclusive mode)")
    );

    runtime.shutdown().await.unwrap();
    hub.shutdown(Duration::from_secs(2)).await;
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
}

#[tokio::test]
async fn auto_exposure_downgrades_open_schema_server_to_meta() {
    let server_open = TestMcpServer::new(None);
    let (io_open, h_open) = spawn_in_memory_server(server_open).await;

    let closed_server = TestMcpServer::new(None);
    {
        // Keep only `add_numbers` (closed top-level schema).
        closed_server
            .dynamic_tools
            .lock()
            .unwrap()
            .retain(|t| t.name == "add_numbers");
    }
    let (io_closed, h_closed) = spawn_in_memory_server(closed_server).await;

    let mut auto_cfg = empty_server_config();
    auto_cfg.exposure = McpToolExposure::Auto;

    let hub = McpHub::builder(McpConfig {
        servers: BTreeMap::new(),
        direct_tool_limit: 32,
    })
    .with_transport("open_srv", auto_cfg.clone(), io_open)
    .with_transport("closed_srv", auto_cfg, io_closed)
    .connect()
    .await
    .unwrap();

    let statuses = hub.statuses();
    let open_status = statuses.iter().find(|s| s.name == "open_srv").unwrap();
    let closed_status = statuses.iter().find(|s| s.name == "closed_srv").unwrap();
    assert_eq!(open_status.exposure, ResolvedExposure::Meta);
    assert_eq!(closed_status.exposure, ResolvedExposure::Direct);

    hub.shutdown(Duration::from_secs(2)).await;
    for h in [h_open, h_closed] {
        let running = h.await.unwrap().unwrap();
        let _ = running.cancel().await;
    }
}

#[tokio::test]
async fn timeout_and_runtime_cancel_propagate_notifications_cancelled() {
    // 1. Timeout propagation via McpHub::call_tool -> server receives cancellation.
    let server1 = TestMcpServer::new(None);
    let s1_ref = server1.clone();
    let (io1, h1) = spawn_in_memory_server(server1).await;
    let hub1 = McpHub::builder(McpConfig::default())
        .with_transport("calc", empty_server_config(), io1)
        .connect()
        .await
        .unwrap();

    let cancel1 = hub1.child_cancel();
    let err = hub1
        .call_tool(
            "calc",
            "slow_wait",
            json!({}),
            &cancel1,
            Some(Duration::from_millis(70)),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, McpCallError::Timeout(_)));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(s1_ref.cancelled.load(std::sync::atomic::Ordering::Acquire));
    hub1.shutdown(Duration::from_secs(1)).await;
    let r1 = h1.await.unwrap().unwrap();
    let _ = r1.cancel().await;

    // 2. Full AgentRuntime mid-turn interruption drops Direct tool Future and cancels server.
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let server2 = TestMcpServer::new(None);
    let s2_ref = server2.clone();
    let (io2, h2) = spawn_in_memory_server(server2).await;
    let hub2 = McpHub::builder(McpConfig::default())
        .with_transport("calc", empty_server_config(), io2)
        .connect()
        .await
        .unwrap();

    let plugin = McpPlugin::from_hub(hub2.clone());
    let llm = Arc::new(ScriptedLlm::new(vec![ScriptedStep {
        tool_calls: vec![tool_call("c_slow", "mcp__calc__slow_wait", json!({}))],
        final_text: None,
    }]));
    let mut opts = AgentOptions::new(temp.path().join("sess"), &cwd)
        .with_model("mock")
        .with_llm_backend(llm);
    opts.apply_plugin(&plugin).unwrap();

    let runtime = AgentRuntime::start(opts).await.unwrap();
    let handle = runtime.handle();
    let interrupt_handle = handle.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        interrupt_handle.interrupt_current_turn();
    });
    let _ = handle.run_turn("run slow").await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(s2_ref.cancelled.load(std::sync::atomic::Ordering::Acquire));

    runtime.shutdown().await.unwrap();
    hub2.shutdown(Duration::from_secs(1)).await;
    let r2 = h2.await.unwrap().unwrap();
    let _ = r2.cancel().await;
}

#[tokio::test]
async fn transport_disconnect_retires_server_entry_to_failed() {
    let server = TestMcpServer::new(None);
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let hub = McpHub::builder(McpConfig::default())
        .with_transport("calc", empty_server_config(), client_io)
        .connect()
        .await
        .unwrap();
    assert_eq!(hub.statuses()[0].state, McpServerState::Connected);

    // Tear down server transport while hub remains open.
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    let cancel = hub.child_cancel();
    let err = hub
        .call_tool(
            "calc",
            "add_numbers",
            json!({"a": 1, "b": 2}),
            &cancel,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, McpCallError::Other(_)));
    assert!(matches!(
        hub.statuses()[0].state,
        McpServerState::Failed { .. }
    ));

    hub.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn model_request_hook_refreshes_dirty_meta_tool_count_before_request() {
    let temp = tempfile::tempdir().unwrap();
    let cwd = temp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let server = TestMcpServer::new(None);
    let server_ctl = server.clone();
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let mut srv_cfg = empty_server_config();
    srv_cfg.exposure = McpToolExposure::Meta;
    let hub = McpHub::builder(McpConfig::default())
        .with_transport("docs", srv_cfg, client_io)
        .connect()
        .await
        .unwrap();

    // Initially 3 tools; push a 4th tool via list_changed BEFORE running a turn without calling McpSearchTools.
    assert_eq!(hub.statuses()[0].tool_count, 3);
    server_ctl.push_dynamic_tool_and_notify("late_tool").await;
    tokio::time::sleep(Duration::from_millis(40)).await;

    let plugin = McpPlugin::from_hub(hub.clone());
    let llm = Arc::new(ScriptedLlm::new(vec![ScriptedStep {
        tool_calls: vec![],
        final_text: Some("done".to_string()),
    }]));
    let mut opts = AgentOptions::new(temp.path().join("sess"), &cwd)
        .with_model("mock")
        .with_llm_backend(llm.clone());
    opts.apply_plugin(&plugin).unwrap();

    let runtime = AgentRuntime::start(opts).await.unwrap();
    assert_eq!(runtime.run_turn("hello").await.unwrap().text, "done");

    let req_json = serde_json::to_string(&llm.requests()[0].messages).unwrap();
    assert!(req_json.contains("- docs (4 tools)"));

    runtime.shutdown().await.unwrap();
    hub.shutdown(Duration::from_secs(1)).await;
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
}

#[cfg(feature = "streamable-http")]
#[test]
fn http_transport_config_extracts_bearer_auth_marks_sensitive_and_respects_allow_stateless() {
    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_string(),
        "Bearer top_secret_tok".to_string(),
    );
    headers.insert("X-Api-Key".to_string(), "key_abc123".to_string());
    headers.insert("X-Public".to_string(), "hello".to_string());

    let cfg = mink_mcp::transport::build_http_transport_config(
        "remote",
        &McpTransportConfig::StreamableHttp {
            url: "https://mcp.example.com/mcp".to_string(),
            headers,
            allow_stateless: false,
        },
    )
    .unwrap();

    assert!(!cfg.allow_stateless);
    assert_eq!(cfg.auth_header.as_deref(), Some("top_secret_tok"));
    assert!(
        !cfg.custom_headers
            .contains_key(&reqwest::header::HeaderName::from_static("authorization"))
    );
    let api_key = cfg
        .custom_headers
        .get(&reqwest::header::HeaderName::from_static("x-api-key"))
        .unwrap();
    assert!(api_key.is_sensitive());
    let public_val = cfg
        .custom_headers
        .get(&reqwest::header::HeaderName::from_static("x-public"))
        .unwrap();
    assert!(!public_val.is_sensitive());
}

#[cfg(feature = "streamable-http")]
#[tokio::test]
async fn required_server_startup_failure_redacts_secrets_in_returned_error() {
    let mut cfg = empty_server_config();
    cfg.required = true;
    cfg.startup_timeout_secs = 2;
    cfg.transport = McpTransportConfig::StreamableHttp {
        url: "http://127.0.0.1:1/mcp?token=topsecret_query_tok_999".to_string(),
        headers: BTreeMap::new(),
        allow_stateless: true,
    };

    let mut servers = BTreeMap::new();
    servers.insert("secret_srv".to_string(), cfg);

    let err = McpHub::connect(McpConfig {
        servers,
        direct_tool_limit: 32,
    })
    .await
    .err()
    .expect("required server with invalid URL must fail");

    let rendered = format!("{err:#}");
    assert!(
        !rendered.contains("topsecret_query_tok_999"),
        "returned error leaked secret: {rendered}"
    );
    assert!(
        rendered.contains("[REDACTED]"),
        "expected redacted marker in: {rendered}"
    );
}

#[tokio::test]
async fn search_tools_with_limit_and_dirty_direct_server_does_not_deadlock() {
    let server = TestMcpServer::new(None);
    let server_ctl = server.clone();
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let mut srv_cfg = empty_server_config();
    srv_cfg.exposure = McpToolExposure::Direct;
    let hub = McpHub::builder(McpConfig::default())
        .with_transport("calc", srv_cfg, client_io)
        .connect()
        .await
        .unwrap();

    server_ctl
        .push_dynamic_tool_and_notify("fresh_direct")
        .await;
    tokio::time::sleep(Duration::from_millis(30)).await;

    let matches = tokio::time::timeout(
        Duration::from_secs(3),
        hub.search_tools(None, None, false, 1),
    )
    .await
    .expect("search_tools must not deadlock")
    .unwrap();
    assert_eq!(matches.len(), 1);
    assert!(
        hub.direct_name_map()
            .exposed_name("calc", "fresh_direct")
            .is_some()
    );

    hub.shutdown(Duration::from_secs(1)).await;
    let running = server_handle.await.unwrap().unwrap();
    let _ = running.cancel().await;
}

#[test]
fn composite_open_schema_marks_relaxed_open_properties() {
    let normalized = mink_mcp::schema::normalize_input_schema(&json!({
        "type": "object",
        "oneOf": [
            { "required": ["a"] },
            { "required": ["b"] }
        ]
    }));
    assert!(normalized.relaxed_open_properties);
    assert_eq!(normalized.schema["additionalProperties"], json!(false));
}

#[cfg(feature = "streamable-http")]
#[test]
fn http_transport_rejects_non_http_schemes() {
    let err = mink_mcp::transport::build_http_transport_config(
        "bad",
        &McpTransportConfig::StreamableHttp {
            url: "file:///etc/passwd".to_string(),
            headers: BTreeMap::new(),
            allow_stateless: true,
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("http:// or https://"), "{err}");
}

#[cfg(unix)]
#[test]
fn media_dir_enforces_0700_on_preexisting_permissive_directory() {
    use std::os::unix::fs::PermissionsExt;
    let dir = mink_mcp::bridge::result::resolve_media_dir();
    let _ = std::fs::create_dir_all(&dir);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    let block = rmcp::model::ContentBlock::image(
        base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            b"\x89PNG\r\n\x1a\n123",
        ),
        "image/png",
    );
    let cwd = std::env::temp_dir();
    let rendered = mink_mcp::bridge::result::render_content_block(&block, Some(&cwd));
    assert!(rendered.contains("saved to"), "{rendered}");
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
}

#[cfg(feature = "rim")]
#[tokio::test]
async fn rim_bundle_rejects_missing_home_and_supports_current_thread_runtime() {
    let assembler =
        mink_rim::RuntimeAssembler::new().register_bundle(Arc::new(mink_mcp::McpRimBundle::new()));
    let profile_no_home = mink_rim::RimProfile {
        name: "test".to_string(),
        bundles: vec![mink_rim::BundleActivation {
            id: "mcp".to_string(),
            enabled: true,
            patch: serde_json::Value::Null,
        }],
        seat_overrides: BTreeMap::new(),
    };

    // Without home in patch or env, bundle must fail instead of falling back to ".".
    let prev_mink_home = std::env::var_os("MINK_HOME");
    let prev_home = std::env::var_os("HOME");
    unsafe {
        std::env::remove_var("MINK_HOME");
        std::env::remove_var("HOME");
    }
    let err = assembler
        .assemble_options(
            &profile_no_home,
            AgentOptions::new("/tmp/mink-sess", "/tmp"),
        )
        .await
        .err()
        .expect("missing home must fail");
    if let Some(v) = prev_mink_home {
        unsafe { std::env::set_var("MINK_HOME", v) };
    }
    if let Some(v) = prev_home {
        unsafe { std::env::set_var("HOME", v) };
    }
    let msg = format!("{err:#}");
    assert!(msg.contains("requires `home`"), "{msg}");

    // Native async install & async shutdown work directly on a current_thread runtime.
    let dir = tempfile::tempdir().unwrap();
    let profile_with_home = mink_rim::RimProfile {
        name: "test".to_string(),
        bundles: vec![mink_rim::BundleActivation {
            id: "mcp".to_string(),
            enabled: true,
            patch: json!({ "home": dir.path().to_string_lossy() }),
        }],
        seat_overrides: BTreeMap::new(),
    };
    let (_opts, root_scope) = assembler
        .assemble_options(
            &profile_with_home,
            AgentOptions::new("/tmp/mink-sess", "/tmp"),
        )
        .await
        .expect("current_thread runtime must succeed with native async RimBundle");
    let report = root_scope.dispose_async().await;
    assert!(report.is_ok(), "{report:?}");
}

#[test]
fn resolve_tool_policy_exec_override_stays_sequential_and_mutating() {
    use mink::runtime::tools::{ApprovalTier, ToolExecutionMode};
    use mink_mcp::McpApprovalOverride;
    use mink_mcp::bridge::resolve_tool_policy;

    let mut cfg = empty_server_config();
    cfg.approval_override = Some(McpApprovalOverride::Exec);
    let ro = ToolAnnotations::new().read_only(true);
    let (approval, mode, mutating, exempt) = resolve_tool_policy(&cfg, Some(&ro));
    assert_eq!(approval, ApprovalTier::Exec);
    assert_eq!(mode, ToolExecutionMode::Sequential);
    assert!(mutating);
    assert!(!exempt);
}

#[tokio::test]
async fn slash_prompt_and_duplicate_tool_names_do_not_break_runtime_start() {
    #[derive(Clone)]
    struct WeirdNamesServer;
    impl ServerHandler for WeirdNamesServer {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(
                ServerCapabilities::builder()
                    .enable_tools()
                    .enable_prompts()
                    .build(),
            )
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> std::result::Result<ListToolsResult, McpError> {
            let schema = Arc::new(
                json!({"type":"object","properties":{},"additionalProperties":false})
                    .as_object()
                    .unwrap()
                    .clone(),
            );
            Ok(ListToolsResult {
                tools: vec![
                    Tool::new("dup_tool", "First", schema.clone()),
                    Tool::new("dup_tool", "Second duplicate", schema),
                ],
                ..Default::default()
            })
        }

        async fn list_prompts(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> std::result::Result<ListPromptsResult, McpError> {
            Ok(ListPromptsResult {
                prompts: vec![Prompt::new("git/commit", Some("Slash prompt"), None)],
                ..Default::default()
            })
        }

        async fn get_prompt(
            &self,
            _request: GetPromptRequestParams,
            _context: RequestContext<RoleServer>,
        ) -> std::result::Result<GetPromptResponse, McpError> {
            Ok(GetPromptResponse::from(GetPromptResult::new(vec![
                PromptMessage::new_text(Role::User, "commit changes"),
            ])))
        }
    }

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let _srv = tokio::spawn(async move { serve_server(WeirdNamesServer, server_io).await });
    let hub = McpHub::builder(McpConfig::default())
        .with_transport("weird", empty_server_config(), client_io)
        .connect()
        .await
        .unwrap();
    let plugin = McpPlugin::from_hub(hub.clone());
    assert_eq!(plugin.registered_tool_names(), vec!["mcp__weird__dup_tool"]);

    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(ScriptedLlm::new(vec![ScriptedStep {
        tool_calls: vec![],
        final_text: Some("ok".to_string()),
    }]));
    let mut opts = AgentOptions::new(dir.path(), dir.path())
        .with_api_key("test-key")
        .with_llm_backend(backend);
    opts.apply_plugin(&plugin).unwrap();
    let runtime = AgentRuntime::start(opts).await.unwrap();
    let out = runtime.run_turn("hello").await.unwrap();
    assert_eq!(out.text, "ok");
    runtime.shutdown().await.unwrap();
    hub.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn begin_shutdown_followed_by_shutdown_waits_for_completion() {
    let srv = TestMcpServer::new(None);
    let (client_io, _handle) = spawn_in_memory_server(srv).await;
    let hub = McpHub::builder(McpConfig::default())
        .with_transport("srv", empty_server_config(), client_io)
        .connect()
        .await
        .unwrap();
    hub.begin_shutdown();
    hub.shutdown(Duration::from_secs(2)).await;
    assert!(hub.is_shutting_down());
    assert_eq!(hub.statuses()[0].state, McpServerState::Disconnected);
}

#[tokio::test]
async fn hook_dirty_refresh_is_bounded_and_preserves_dirty_on_timeout() {
    #[derive(Clone)]
    struct SlowListServer {
        peer: Arc<Mutex<Option<Peer<RoleServer>>>>,
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }
    impl ServerHandler for SlowListServer {
        fn get_info(&self) -> ServerConfig {
            ServerConfig::new(
                ServerCapabilities::builder()
                    .enable_tools()
                    .enable_tool_list_changed()
                    .build(),
            )
            .with_instructions("Slow server instructions")
        }

        async fn on_initialized(&self, context: rmcp::service::NotificationContext<RoleServer>) {
            *self.peer.lock().unwrap() = Some(context.peer);
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            _context: RequestContext<RoleServer>,
        ) -> std::result::Result<ListToolsResult, McpError> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n > 0 {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            Ok(ListToolsResult {
                tools: vec![],
                ..Default::default()
            })
        }
    }

    let server = SlowListServer {
        peer: Arc::new(Mutex::new(None)),
        calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    };
    let server_ctl = server.clone();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let _srv = tokio::spawn(async move { serve_server(server, server_io).await });
    let mut cfg = empty_server_config();
    cfg.tool_timeout_secs = 10;
    let hub = McpHub::builder(McpConfig::default())
        .with_transport("slow", cfg, client_io)
        .connect()
        .await
        .unwrap();

    let peer = server_ctl
        .peer
        .lock()
        .unwrap()
        .clone()
        .expect("peer captured on init");
    peer.notify_tool_list_changed().await.unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;

    let start = std::time::Instant::now();
    hub.refresh_tools_dirty_bounded(
        &mink::runtime::CancellationToken::new(),
        Duration::from_millis(50),
    )
    .await;
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(
        server_ctl.calls.load(std::sync::atomic::Ordering::SeqCst),
        2
    );

    // Dirty flag must be restored after timeout drop so a subsequent refresh still retries.
    hub.refresh_tools_dirty_bounded(
        &mink::runtime::CancellationToken::new(),
        Duration::from_millis(50),
    )
    .await;
    assert_eq!(
        server_ctl.calls.load(std::sync::atomic::Ordering::SeqCst),
        3
    );
    hub.shutdown(Duration::from_secs(1)).await;
}

#[tokio::test]
async fn disconnected_meta_server_returns_runtime_error_and_retires_service() {
    use mink::runtime::tools::AgentTool as _;

    let server = TestMcpServer::new(None);
    let (client_io, server_handle) = spawn_in_memory_server(server).await;

    let mut cfg = empty_server_config();
    cfg.exposure = McpToolExposure::Meta;
    let hub = McpHub::builder(McpConfig::default())
        .with_transport("calc", cfg, client_io)
        .connect()
        .await
        .unwrap();

    // Drop the server side and trigger a call that hits transport disconnect.
    server_handle.abort();
    let _ = server_handle.await;

    let call_tool = mink_mcp::bridge::meta_tools::McpCallTool::new(
        Arc::clone(&hub),
        mink::runtime::CancellationToken::new(),
    );
    let tmp = tempfile::tempdir().unwrap();
    let ctx = mink::runtime::tools::ToolExecutionContext::new(
        tmp.path().to_path_buf(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );

    // First call hits closed transport and retires the entry.
    let err1 = call_tool
        .execute(
            serde_json::json!({"server": "calc", "tool": "add", "arguments": {"a": 1, "b": 2}}),
            ctx.clone(),
        )
        .await
        .unwrap_err();
    assert!(
        !err1.to_string().contains("not exposed via Meta mode"),
        "unexpected non-meta error: {err1}"
    );
    assert!(matches!(
        hub.meta_server_availability("calc"),
        mink_mcp::MetaServerAvailability::Unavailable(_)
    ));

    // Second call against retired Meta server must report unavailable, NOT "not exposed via Meta mode".
    let err2 = call_tool
        .execute(
            serde_json::json!({"server": "calc", "tool": "add", "arguments": {"a": 1, "b": 2}}),
            ctx.clone(),
        )
        .await
        .unwrap_err();
    let msg2 = err2.to_string();
    assert!(
        msg2.contains("unavailable") || msg2.contains("disconnected"),
        "disconnected Meta server must not report Meta argument error: {msg2}"
    );

    // Non-Meta / unknown server reports Meta argument error.
    let err_unknown = call_tool
        .execute(
            serde_json::json!({"server": "missing", "tool": "add", "arguments": {}}),
            ctx,
        )
        .await
        .unwrap_err();
    assert!(
        err_unknown
            .to_string()
            .contains("not exposed via Meta mode"),
        "{err_unknown}"
    );

    hub.shutdown(Duration::from_secs(1)).await;
}
