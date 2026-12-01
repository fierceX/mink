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
    McpConfig, McpHub, McpPlugin, McpServerConfig, McpServerState, McpToolExposure,
    McpToolFilterReason, McpToolNameMap, McpTransportConfig, McpTrustPolicy, load_layered,
    record_project_trust,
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

        Self {
            instructions: instructions.map(ToString::to_string),
            dynamic_tools: Arc::new(Mutex::new(vec![add_tool, write_tool])),
            peer: Arc::new(Mutex::new(None)),
            calls: Arc::new(Mutex::new(Vec::new())),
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
        _context: RequestContext<RoleServer>,
    ) -> std::result::Result<CallToolResponse, McpError> {
        let args = Value::Object(request.arguments.clone().unwrap_or_default());
        self.calls
            .lock()
            .unwrap()
            .push((request.name.to_string(), args.clone()));

        match request.name.as_ref() {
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

    // Verify image was persisted to .mink/mcp-media and no <mcp-context> was injected.
    let media_dir = cwd.join(".mink/mcp-media");
    assert!(media_dir.is_dir());
    assert!(std::fs::read_dir(&media_dir).unwrap().count() == 1);

    let reqs = llm.requests();
    let second_req_json = serde_json::to_string(&reqs[1].messages).unwrap();
    assert!(!second_req_json.contains("mcp-context"));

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
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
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
    runtime.shutdown().await.unwrap();
    hub.shutdown(Duration::from_secs(2)).await;
    let running_server = server_handle.await.unwrap().unwrap();
    let _ = running_server.cancel().await;
}
