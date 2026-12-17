use super::*;
use crate::llm::mock::MockLlmBackend;
use crate::protocol::{StopEvent, UsageEvent};
use serde_json::json;
use std::sync::Mutex;

fn arc_str(value: &str) -> Arc<str> {
    Arc::from(value)
}

fn arc_values(values: Vec<Value>) -> Arc<Vec<Value>> {
    Arc::new(values)
}

#[derive(Debug)]
struct CapturedSummaryRequest {
    model: String,
    model_alias: Option<String>,
    system_prompt: String,
    messages: Vec<Value>,
    tools: Vec<Value>,
    max_tokens: i32,
}

#[derive(Default)]
struct CapturingSummaryBackend {
    requests: Mutex<Vec<CapturedSummaryRequest>>,
}

struct PendingEstablishSummaryBackend;

#[async_trait::async_trait]
impl LlmBackend for PendingEstablishSummaryBackend {
    fn name(&self) -> &str {
        "pending-establish-summary"
    }

    async fn stream(&self, _request: LlmRequest) -> Result<crate::llm::client::LlmResponseStream> {
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

struct PendingSummaryBackend;

#[async_trait::async_trait]
impl LlmBackend for PendingSummaryBackend {
    fn name(&self) -> &str {
        "pending-summary"
    }

    async fn stream(&self, _request: LlmRequest) -> Result<crate::llm::client::LlmResponseStream> {
        Ok(crate::llm::client::LlmResponseStream {
            events: Box::pin(futures::stream::pending()),
            attempt_count: 1,
        })
    }
}

#[async_trait::async_trait]
impl LlmBackend for CapturingSummaryBackend {
    fn name(&self) -> &str {
        "capturing-summary"
    }

    fn supports_cache_projection(&self) -> bool {
        true
    }

    fn cache_projection(
        &self,
        request: &LlmRequest,
        source_prefix_len: usize,
    ) -> Option<LlmCacheProjection> {
        (source_prefix_len <= request.messages.len()).then(|| LlmCacheProjection {
            model: request.model.clone(),
            system_prompt: request.system_prompt.clone(),
            tools: request.tools.clone(),
            messages: Arc::new(request.messages[..source_prefix_len].to_vec()),
        })
    }

    async fn stream(&self, request: LlmRequest) -> Result<crate::llm::client::LlmResponseStream> {
        self.requests.lock().unwrap().push(CapturedSummaryRequest {
            model: request.model,
            model_alias: request.model_alias,
            system_prompt: request.system_prompt.to_string(),
            messages: (*request.messages).clone(),
            tools: (*request.tools).clone(),
            max_tokens: request.max_tokens,
        });
        Ok(crate::llm::client::LlmResponseStream {
                events: Box::pin(futures::stream::iter(vec![
                    Ok(Event::Text(TextEvent {
                        content: "Task focus: test\nLatest request: compact\nProgress: retained\nErrors: (none)\nDecisions: use cargo test\nTool evidence: cargo test\nReflections: none".into(),
                    })),
                    Ok(Event::Stop(StopEvent {
                        reason: "end_turn".into(),
                    })),
                ])),
                attempt_count: 1,
            })
    }
}

struct HugeSummaryBackend;

#[async_trait::async_trait]
impl LlmBackend for HugeSummaryBackend {
    fn name(&self) -> &str {
        "huge-summary"
    }

    async fn stream(&self, _request: LlmRequest) -> Result<crate::llm::client::LlmResponseStream> {
        Ok(crate::llm::client::LlmResponseStream {
            events: Box::pin(futures::stream::iter(vec![
                Ok(Event::Text(TextEvent {
                    content: "S".repeat(400_000),
                })),
                Ok(Event::Stop(StopEvent {
                    reason: "end_turn".into(),
                })),
            ])),
            attempt_count: 1,
        })
    }
}

fn summary_backend() -> Arc<dyn LlmBackend> {
    Arc::new(MockLlmBackend::new(
            "summary-model",
            vec![vec![
                Ok(Event::Text(TextEvent {
                    content: "Task focus: test\nLatest request: compact\nProgress: retained\nErrors: (none)\nDecisions: (none)\nTool evidence: none\nReflections: none".into(),
                })),
                Ok(Event::Stop(StopEvent {
                    reason: "end_turn".into(),
                })),
            ]],
        ))
}

async fn add_tool_history(ctx: &crate::context::AgentSharedContext) -> anyhow::Result<()> {
    ctx.stores.store.add_user("fix the test suite").await?;
    ctx.stores
        .store
        .add_assistant(
            "I will run the tests.",
            "private reasoning",
            &[crate::protocol::ToolCallEvent {
                name: "Bash".into(),
                id: "bash-1".into(),
                input_json: json!({"command":"cargo test"}),
                fields: Default::default(),
                parse_error: None,
                raw_arguments_digest: None,
            }],
        )
        .await?;
    ctx.stores
        .store
        .add_tool_results(&[crate::tools::runner::ToolExecution::test_result(
            "bash-1",
            "Bash",
            "Process completed with exit code 1.",
        )])
        .await?;
    ctx.stores.store.add_user("keep the API stable").await?;
    Ok(())
}

/// Extend a short history so the tail-user guard can be satisfied: a third
/// real user turn gives the cut a boundary while keeping two users in tail.
async fn add_follow_up_turn(ctx: &crate::context::AgentSharedContext) -> anyhow::Result<()> {
    ctx.stores
        .store
        .add_assistant(
            "Re-running after the fix.",
            "second private reasoning",
            &[crate::protocol::ToolCallEvent {
                name: "Bash".into(),
                id: "bash-2".into(),
                input_json: json!({"command":"cargo test --lib"}),
                fields: Default::default(),
                parse_error: None,
                raw_arguments_digest: None,
            }],
        )
        .await?;
    ctx.stores
        .store
        .add_tool_results(&[crate::tools::runner::ToolExecution::test_result(
            "bash-2",
            "Bash",
            "Process completed with exit code 0.",
        )])
        .await?;
    ctx.stores
        .store
        .add_user("and update the changelog")
        .await?;
    Ok(())
}

async fn compact(
    ctx: &crate::context::AgentSharedContext,
    trigger: &str,
    context_tokens: usize,
) -> anyhow::Result<(bool, String)> {
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    ctx.stores
        .compaction
        .evaluate_and_compact(
            trigger,
            context_tokens,
            LlmModelTarget::new(&resolved.actual, resolved.alias.as_deref()),
        )
        .await
}

#[test]
fn output_tokens_use_explicit_reserve() {
    let config = Config {
        max_context_tokens: 64_000,
        max_tokens: 81_920,
        context_reserve_tokens: 12_000,
        context_compact_max_output_tokens: 2_048,
        ..Config::default()
    };
    assert_eq!(effective_max_tokens(&config), 12_000);
    assert_eq!(request_input_limit(&config), 52_000);
    assert_eq!(compaction_max_output_tokens(&config), 2_048);
}

#[test]
fn trigger_uses_explicit_percentage_and_reserve() {
    let config = Config {
        max_context_tokens: 64_000,
        context_compact_pct: 90,
        context_reserve_tokens: 12_000,
        ..Config::default()
    };
    assert_eq!(compaction_trigger_tokens(&config), 52_000);
}

#[tokio::test]
async fn provider_usage_calibrates_auto_but_not_preflight() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "provider-pressure-calibration",
        |config| {
            config.max_context_tokens = 1_000_000;
            config.context_compact_pct = 80;
            config.context_reserve_tokens = 100_000;
        },
        summary_backend(),
    )
    .await?;
    ctx.stores.compaction.record_agent_request(
        "flash",
        "prefix-a",
        798_000,
        "mock".into(),
        "system".into(),
        arc_values(vec![]),
        None,
    );
    ctx.stores.compaction.record_agent_usage(&UsageEvent {
        input_tokens: 400_000,
        output_tokens: 999_999,
        cache_read_input_tokens: 200_000,
        cache_creation_input_tokens: 80_000,
    });

    let auto =
        ctx.stores
            .compaction
            .pressure_decision("auto", 800_000, "flash", Some("prefix-a"), None);
    assert_eq!(auto.source, "provider_calibrated");
    assert_eq!(auto.provider_baseline_tokens, Some(680_000));
    assert_eq!(auto.effective_tokens, 682_000);

    let preflight = ctx.stores.compaction.pressure_decision(
        "preflight",
        800_000,
        "flash",
        Some("prefix-a"),
        None,
    );
    assert_eq!(preflight.source, "local_preflight");
    assert_eq!(preflight.effective_tokens, 800_000);

    let smaller =
        ctx.stores
            .compaction
            .pressure_decision("auto", 700_000, "flash", Some("prefix-a"), None);
    assert_eq!(smaller.effective_tokens, 582_000);
    let clamped =
        ctx.stores
            .compaction
            .pressure_decision("auto", 0, "flash", Some("prefix-a"), None);
    assert_eq!(clamped.effective_tokens, 0);
    ctx.stores.compaction.record_agent_usage(&UsageEvent {
        input_tokens: -1,
        output_tokens: 0,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
    });
    let after_invalid_usage =
        ctx.stores
            .compaction
            .pressure_decision("auto", 800_000, "flash", Some("prefix-a"), None);
    assert_eq!(after_invalid_usage.effective_tokens, 682_000);
    let changed =
        ctx.stores
            .compaction
            .pressure_decision("auto", 800_000, "other", Some("prefix-a"), None);
    assert_eq!(changed.source, "local_fallback");
    ctx.stores
        .compaction
        .projection_generation
        .fetch_add(1, Ordering::SeqCst);
    let after_compaction =
        ctx.stores
            .compaction
            .pressure_decision("auto", 800_000, "flash", Some("prefix-a"), None);
    assert_eq!(after_compaction.source, "local_fallback");
    Ok(())
}

#[test]
fn provider_projection_extends_uses_provider_visible_hashes() {
    let previous = LlmCacheProjection {
        model: "flash".into(),
        system_prompt: arc_str("system"),
        tools: arc_values(vec![]),
        messages: arc_values(vec![json!({"role":"user","content":"trimmed"})]),
    };
    let snapshot = CacheProjectionSnapshot::from_projection(
        previous.clone(),
        Arc::new(message_hashes(&previous.messages)),
    );
    let current = LlmCacheProjection {
        messages: arc_values(vec![
            json!({"role":"user","content":"trimmed"}),
            json!({"role":"assistant","content":"extended"}),
        ]),
        ..previous
    };
    assert!(
        provider_projection_extends(&snapshot, &current),
        "hashes from the provider-visible projection must extend into the next one"
    );
}

#[tokio::test]
async fn provider_calibration_requires_actual_projection_compatibility() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "provider-projection-calibration",
        |config| config.max_context_tokens = 1_000_000,
        summary_backend(),
    )
    .await?;
    let narrowed = vec![json!({"name":"Read"})];
    let full = vec![json!({"name":"Read"}), json!({"name":"Edit"})];
    let previous = LlmCacheProjection {
        model: "flash".into(),
        system_prompt: arc_str("routed system"),
        tools: arc_values(narrowed.clone()),
        messages: arc_values(vec![
            json!({"role":"user","content":"inspect"}),
            json!({"role":"user","content":"original router guidance"}),
        ]),
    };
    ctx.stores.compaction.record_agent_request(
        "flash",
        "source-prefix",
        700_000,
        "router-llm-backend".into(),
        "source system".into(),
        arc_values(full.clone()),
        Some(previous.clone()),
    );
    ctx.stores.compaction.record_agent_usage(&UsageEvent {
        input_tokens: 500_000,
        output_tokens: 1,
        cache_read_input_tokens: 100_000,
        cache_creation_input_tokens: 0,
    });

    let compatible = LlmCacheProjection {
        messages: arc_values(vec![
            json!({"role":"user","content":"inspect"}),
            json!({"role":"user","content":"original router guidance"}),
            json!({"role":"assistant","content":"done"}),
        ]),
        ..previous.clone()
    };
    let calibrated = ctx.stores.compaction.pressure_decision(
        "auto",
        710_000,
        "flash",
        Some("source-prefix"),
        Some(&compatible),
    );
    assert_eq!(calibrated.source, "provider_calibrated");
    assert_eq!(calibrated.effective_tokens, 610_000);

    let restored_tools = LlmCacheProjection {
        tools: arc_values(full),
        ..compatible.clone()
    };
    let changed_tools = ctx.stores.compaction.pressure_decision(
        "auto",
        710_000,
        "flash",
        Some("source-prefix"),
        Some(&restored_tools),
    );
    assert_eq!(changed_tools.source, "local_fallback");

    let changed_guidance = LlmCacheProjection {
        messages: arc_values(vec![
            json!({"role":"user","content":"inspect"}),
            json!({"role":"user","content":"different router guidance"}),
        ]),
        ..previous
    };
    let changed_messages = ctx.stores.compaction.pressure_decision(
        "auto",
        710_000,
        "flash",
        Some("source-prefix"),
        Some(&changed_guidance),
    );
    assert_eq!(changed_messages.source, "local_fallback");
    Ok(())
}

#[tokio::test]
async fn stored_projection_hashes_messages_and_shares_usage_baseline() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "hashed-provider-projection",
        |_| {},
        summary_backend(),
    )
    .await?;
    let unique_pixels = "data:image/png;base64,UNIQUE_REQUEST_ONLY_PIXEL_PAYLOAD";
    ctx.stores.compaction.record_agent_request(
        "flash",
        "prefix",
        100,
        "openai-compatible".into(),
        "system".into(),
        arc_values(vec![]),
        Some(LlmCacheProjection {
            model: "flash".into(),
            system_prompt: arc_str("system"),
            tools: arc_values(vec![]),
            messages: arc_values(vec![json!({
                "role":"user",
                "content":[{"type":"image_url","image_url":{"url":unique_pixels}}]
            })]),
        }),
    );
    ctx.stores.compaction.record_agent_usage(&UsageEvent {
        input_tokens: 100,
        output_tokens: 1,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
    });

    let state = ctx
        .stores
        .compaction
        .prompt_usage
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let latest = state.latest_request.as_ref().expect("latest request");
    let baseline = state.baseline.as_ref().expect("usage baseline");
    assert!(Arc::ptr_eq(latest, &baseline.request));
    assert_eq!(
        latest
            .projection
            .as_ref()
            .expect("projection snapshot")
            .message_hashes
            .len(),
        1
    );
    let retained = format!("{state:?}");
    assert!(!retained.contains(unique_pixels), "{retained}");
    assert!(!retained.contains("data:image"), "{retained}");
    Ok(())
}

/// 配置的输出 cap 大于窗口时，对齐路径必须用动态 cap 判定，
/// 而不是用固定配置值提前淘汰可缓存请求。
#[tokio::test]
async fn cache_aligned_summary_uses_dynamic_cap_when_configured_cap_exceeds_window()
-> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "cache-aligned-dynamic-cap",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
            config.context_compact_max_output_tokens = 150_000;
            config.context_compact_input_reduction = true;
        },
        backend.clone(),
    )
    .await?;
    for index in 0..3 {
        ctx.stores
            .store
            .add_user(&format!("request {index}"))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}"), "", &[])
            .await?;
    }
    let stored_lines = ctx.stores.store.lines().await?;
    let messages = crate::llm::image_projection::project_consumed_attachments(&stored_lines);
    let system = "stable agent system".to_string();
    let tools = vec![json!({"name":"Read","description":"read"})];
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let projection = LlmCacheProjection {
        model: resolved.actual.clone(),
        system_prompt: arc_str(&system),
        tools: arc_values(tools.clone()),
        messages: arc_values(messages.to_vec()),
    };
    ctx.stores.compaction.record_agent_request(
        &resolved.actual,
        &prefix_fingerprint(&system, &tools),
        1_000,
        backend.name().into(),
        arc_str(&system),
        arc_values(tools.clone()),
        Some(projection),
    );

    let (did_compact, reason) = compact(&ctx, "manual", 0).await?;
    assert!(did_compact, "{reason}");
    assert!(
        reason.contains("input_mode=cache_aligned"),
        "dynamic cap must keep the aligned path: {reason}"
    );
    Ok(())
}

/// 热尾部软目标按可用空间收紧，不再直接判定无切点。
#[tokio::test]
async fn tail_target_is_tightened_to_available_space() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "soft-tail-tightening",
        |config| {
            config.max_context_tokens = 40_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 256_000;
        },
        backend.clone(),
    )
    .await?;
    for index in 0..40 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(2_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}"), "", &[])
            .await?;
    }
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let (did_compact, reason) = ctx
        .stores
        .compaction
        .evaluate_and_compact_with_prefix(
            "manual",
            0,
            LlmModelTarget::new("flash", None),
            None,
            None,
            None,
            Some(shape),
            None,
        )
        .await?;
    assert!(did_compact, "{reason}");
    assert!(!reason.contains("_cut=degraded"), "{reason}");
    assert_eq!(backend.requests.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn cache_aligned_summary_reuses_agent_system_tools_and_prefix() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "cache-aligned-summary",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
            config.context_compact_input_reduction = true;
        },
        backend.clone(),
    )
    .await?;
    for index in 0..4 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(2_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}"), "", &[])
            .await?;
    }
    let stored_lines = ctx.stores.store.lines().await?;
    let messages = crate::llm::image_projection::project_consumed_attachments(&stored_lines);
    let system = "stable agent system".to_string();
    let tools = vec![json!({"name":"Read","description":"read"})];
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let projection = LlmCacheProjection {
        model: resolved.actual.clone(),
        system_prompt: arc_str(&system),
        tools: arc_values(tools.clone()),
        messages: arc_values(messages.to_vec()),
    };
    ctx.stores.compaction.record_agent_request(
        &resolved.actual,
        &prefix_fingerprint(&system, &tools),
        10_000,
        backend.name().into(),
        arc_str(&system),
        arc_values(tools.clone()),
        Some(projection),
    );

    let (did_compact, reason) = compact(&ctx, "manual", 0).await?;
    assert!(did_compact);
    assert!(reason.contains("input_mode=cache_aligned"), "{reason}");
    let requests = backend.requests.lock().unwrap();
    let request = requests.last().expect("summary request captured");
    assert_eq!(request.system_prompt, system);
    assert_eq!(request.tools, tools);
    assert_eq!(request.messages.last().unwrap()["role"], "user");
    assert_eq!(
        request.messages.last().unwrap()["content"],
        COMPACTION_INSTRUCTION
    );
    assert_eq!(
        request.messages[..request.messages.len() - 1],
        messages[..request.messages.len() - 1]
    );
    Ok(())
}

#[tokio::test]
async fn raw_partial_aligned_summary_degrades_unconsumed_attachment() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "raw-aligned-unconsumed-image",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_input_reduction = false;
        },
        backend.clone(),
    )
    .await?;
    let image_url = format!("image://{}", "a".repeat(64));
    let active = vec![
        json!({"role":"user","content":"initial request"}),
        json!({"role":"assistant","content":"interrupted before inspecting the next image"}),
        json!({
            "role":"user",
            "content":[{
                "type":"tool_attachment",
                "tool_use_id":"image-1",
                "url":image_url,
                "format":"png",
                "width":64,
                "height":32,
                "bytes":128
            }]
        }),
        json!({"role":"user","content":"latest request after another interruption"}),
    ];
    let system = "stable agent system".to_string();
    let tools = vec![json!({"name":"Read","description":"read"})];
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let mut recent_messages = active.clone();
    recent_messages[2]["content"][0] = json!({
        "type":"image_url",
        "image_url":{"url":"data:image/png;base64,AA=="}
    });
    ctx.stores.compaction.record_agent_request(
        &resolved.actual,
        &prefix_fingerprint(&system, &tools),
        1_000,
        backend.name().into(),
        Arc::from(system),
        arc_values(tools),
        Some(LlmCacheProjection {
            model: resolved.actual.clone(),
            system_prompt: arc_str("stable agent system"),
            tools: arc_values(vec![json!({"name":"Read","description":"read"})]),
            messages: arc_values(recent_messages),
        }),
    );

    let input = ctx
        .stores
        .compaction
        .build_summary_input(
            &active,
            active.len(),
            None,
            false,
            LlmModelTarget::new(&resolved.actual, resolved.alias.as_deref()),
        )
        .await?;

    assert_eq!(input.meta.input_mode, "partial_aligned");
    assert_eq!(input.meta.aligned_messages, 2);
    let serialized = serde_json::to_string(&input.messages)?;
    assert!(!serialized.contains("\"type\":\"tool_attachment\""));
    assert!(!serialized.contains("\"type\":\"image_url\""));
    assert!(serialized.contains("[image png 64x32: image://"));
    assert_eq!(
        input.messages.last().unwrap()["content"],
        COMPACTION_INSTRUCTION
    );
    Ok(())
}

#[tokio::test]
async fn partial_alignment_rolls_back_before_incomplete_tool_exchange() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "aligned-tool-exchange-boundary",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_input_reduction = true;
        },
        backend.clone(),
    )
    .await?;
    let active = vec![
        json!({"role":"user","content":"inspect the image"}),
        json!({"role":"assistant","content":[{
            "type":"tool_use",
            "id":"image-read-1",
            "name":"Read",
            "input":{"path":"diagram.png"}
        }]}),
        json!({"role":"user","content":[
            {"type":"tool_result","tool_use_id":"image-read-1","content":"Image captured."},
            {
                "type":"tool_attachment",
                "tool_use_id":"image-read-1",
                "url":format!("image://{}", "b".repeat(64)),
                "format":"png",
                "width":80,
                "height":40,
                "bytes":128
            }
        ]}),
        json!({"role":"user","content":"continue after interruption"}),
    ];
    let system = "stable agent system".to_string();
    let tools = vec![json!({"name":"Read","description":"read"})];
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let mut recent_messages = active.clone();
    recent_messages[2]["content"][1] = json!({
        "type":"image_url",
        "image_url":{"url":"data:image/png;base64,AA=="}
    });
    ctx.stores.compaction.record_agent_request(
        &resolved.actual,
        &prefix_fingerprint(&system, &tools),
        1_000,
        backend.name().into(),
        arc_str(&system),
        arc_values(tools.clone()),
        Some(LlmCacheProjection {
            model: resolved.actual.clone(),
            system_prompt: Arc::from(system),
            tools: arc_values(tools),
            messages: arc_values(recent_messages),
        }),
    );

    let input = ctx
        .stores
        .compaction
        .build_summary_input(
            &active,
            active.len(),
            None,
            false,
            LlmModelTarget::new(&resolved.actual, resolved.alias.as_deref()),
        )
        .await?;

    assert_eq!(input.meta.input_mode, "partial_aligned");
    assert_eq!(input.meta.aligned_messages, 1);
    let wire = crate::llm::transport::convert_messages_to_openai(&input.messages, &input.tools)?;
    let serialized = serde_json::to_string(&wire)?;
    assert!(serialized.contains("[tool Read id=image-read-1] path=diagram.png"));
    assert!(serialized.contains("[tool_result id=image-read-1] Image captured."));
    assert!(!serialized.contains("\"tool_calls\""));
    Ok(())
}

#[derive(Default)]
struct TransientSummaryBackend {
    calls: Mutex<u32>,
}

#[async_trait::async_trait]
impl LlmBackend for TransientSummaryBackend {
    fn name(&self) -> &str {
        "transient-summary"
    }

    async fn stream(&self, _request: LlmRequest) -> Result<crate::llm::client::LlmResponseStream> {
        let mut calls = self.calls.lock().unwrap();
        *calls += 1;
        if *calls == 1 {
            return Err(anyhow::Error::new(
                crate::llm::recovery::LlmUpstreamError::recoverable("HTTP 502: transient")
                    .with_status(502),
            ));
        }
        Ok(crate::llm::client::LlmResponseStream {
            events: Box::pin(futures::stream::iter(vec![
                Ok(Event::Usage(crate::protocol::UsageEvent {
                    input_tokens: 21,
                    output_tokens: 8,
                    cache_read_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                })),
                Ok(Event::Text(TextEvent {
                    content: "Task focus: retried\nLatest request: compact\nProgress: recovered\nErrors: (none)\nDecisions: (none)\nTool evidence: none\nReflections: none".into(),
                })),
                Ok(Event::Stop(StopEvent {
                    reason: "end_turn".into(),
                })),
            ])),
            attempt_count: 1,
        })
    }
}

/// A transient summary failure is retried inside the same compaction
/// operation and commits exactly once；usage 每个物理 attempt 各结算一笔。
#[tokio::test]
async fn transient_summary_failure_retries_and_commits_once() -> anyhow::Result<()> {
    let backend = Arc::new(TransientSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "summary-retry-502",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        backend.clone(),
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;
    let before = ctx.stores.compaction.active_messages().await?;

    let (compacted, _reason) = compact(&ctx, "manual", 0).await?;
    assert!(compacted);
    assert_eq!(*backend.calls.lock().unwrap(), 2, "one retry after the 502");
    let after = ctx.stores.compaction.active_messages().await?;
    assert!(
        after.len() < before.len(),
        "the accepted summary advances the projection"
    );
    assert!(ctx.stores.compaction.read_summary().await.is_some());
    let records = ctx.stores.usage.all_records()?;
    assert_eq!(records.len(), 2, "{records:?}");
    assert!(
        records
            .iter()
            .any(|record| record.status == crate::session::usage::UsageStatus::Unreported)
    );
    assert!(
        records
            .iter()
            .any(|record| record.status == crate::session::usage::UsageStatus::Reported)
    );
    Ok(())
}

/// The optional total request deadline also bounds a summary
/// request that is already in flight, not only the gaps between attempts.
struct SlowSummaryBackend {
    delay: std::time::Duration,
}

#[async_trait::async_trait]
impl LlmBackend for SlowSummaryBackend {
    fn name(&self) -> &str {
        "slow-summary"
    }

    async fn stream(&self, _request: LlmRequest) -> Result<crate::llm::client::LlmResponseStream> {
        tokio::time::sleep(self.delay).await;
        Ok(crate::llm::client::LlmResponseStream {
            events: Box::pin(futures::stream::iter(vec![
                Ok(Event::Text(TextEvent {
                    content: "Task focus: too late\nLatest request: compact\nProgress: late\nErrors: (none)\nDecisions: (none)\nTool evidence: none\nReflections: none".into(),
                })),
                Ok(Event::Stop(StopEvent {
                    reason: "end_turn".into(),
                })),
            ])),
            attempt_count: 1,
        })
    }
}

#[tokio::test]
async fn summary_deadline_bounds_an_in_flight_request() -> anyhow::Result<()> {
    let backend = Arc::new(SlowSummaryBackend {
        delay: std::time::Duration::from_millis(1500),
    });
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "summary-deadline-in-flight",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
            config.llm_recovery.request_timeout_secs = Some(1);
        },
        backend.clone(),
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;
    let before = ctx.stores.compaction.active_messages().await?;

    let started = std::time::Instant::now();
    let error = compact(&ctx, "manual", 0)
        .await
        .expect_err("the deadline must fail the summary request")
        .to_string();
    let elapsed = started.elapsed();

    assert!(error.contains("request_timeout"), "{error}");
    assert!(
        elapsed < std::time::Duration::from_millis(1400),
        "the 1s deadline must cut the in-flight summary short: {elapsed:?}"
    );
    let after = ctx.stores.compaction.active_messages().await?;
    assert_eq!(
        after.len(),
        before.len(),
        "nothing is committed on a deadline"
    );
    assert!(ctx.stores.compaction.read_summary().await.is_none());
    Ok(())
}

/// One summary Text, then a stream that never yields again (audit F6 idle).
struct StallingSummaryBackend;

#[async_trait::async_trait]
impl LlmBackend for StallingSummaryBackend {
    fn name(&self) -> &str {
        "stalling-summary"
    }

    async fn stream(&self, _request: LlmRequest) -> Result<crate::llm::client::LlmResponseStream> {
        let head = futures::stream::once(async {
            Ok(Event::Text(TextEvent {
                content: "Task focus: partial".into(),
            }))
        });
        let tail = futures::stream::pending();
        Ok(crate::llm::client::LlmResponseStream {
            events: Box::pin(futures::StreamExt::chain(head, tail)),
            attempt_count: 1,
        })
    }
}

/// Regression: the first attempt records its cancel token and fails recoverably;
/// the retry records whether that token was already cancelled.
#[derive(Default)]
struct CancelTrackingSummaryBackend {
    calls: std::sync::atomic::AtomicUsize,
    first_token: Mutex<Option<crate::cancel::CancellationToken>>,
    first_cancelled_at_retry: Mutex<Option<bool>>,
}

#[async_trait::async_trait]
impl LlmBackend for CancelTrackingSummaryBackend {
    fn name(&self) -> &str {
        "cancel-tracking-summary"
    }

    async fn stream(&self, request: LlmRequest) -> Result<crate::llm::client::LlmResponseStream> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if call == 0 {
            *self.first_token.lock().unwrap() = Some(request.cancel.clone());
            return Err(anyhow::Error::new(
                crate::llm::recovery::LlmUpstreamError::recoverable("HTTP 502: transient"),
            ));
        }
        let cancelled = self
            .first_token
            .lock()
            .unwrap()
            .as_ref()
            .map(|token| token.is_cancelled())
            .unwrap_or(false);
        *self.first_cancelled_at_retry.lock().unwrap() = Some(cancelled);
        Ok(crate::llm::client::LlmResponseStream {
            events: Box::pin(futures::stream::iter(vec![
                Ok(Event::Text(TextEvent {
                    content: "Task focus: retried\nLatest request: compact\nProgress: recovered\nErrors: (none)\nDecisions: (none)\nTool evidence: none\nReflections: none".into(),
                })),
                Ok(Event::Stop(StopEvent {
                    reason: "end_turn".into(),
                })),
            ])),
            attempt_count: 1,
        })
    }
}

fn summary_test_config(config: &mut Config) {
    config.max_context_tokens = 64_000;
    config.context_reserve_tokens = 8_000;
    config.context_compact_tail_tokens = 1;
    config.llm_recovery.request_max_retries = 0;
    config.llm_recovery.request_timeout_secs = None;
}

/// Regression: the compaction attempt honours the first-event timeout while the
/// request is still being established.
#[tokio::test]
async fn summary_first_event_timeout_is_enforced() -> anyhow::Result<()> {
    let backend: Arc<dyn LlmBackend> = Arc::new(SlowSummaryBackend {
        delay: std::time::Duration::from_millis(1500),
    });
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "summary-first-event-timeout",
        |config| {
            summary_test_config(config);
            config.llm_first_event_timeout_secs = 1;
        },
        backend,
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;
    let before = ctx.stores.compaction.active_messages().await?;

    let started = std::time::Instant::now();
    let error = compact(&ctx, "manual", 0)
        .await
        .expect_err("the first-event timeout must fail the summary")
        .to_string();
    let elapsed = started.elapsed();

    assert!(error.contains("first event"), "{error}");
    assert!(
        elapsed < std::time::Duration::from_millis(1400),
        "the 1s first-event budget must cut the establish wait short: {elapsed:?}"
    );
    assert_eq!(
        ctx.stores.compaction.active_messages().await?.len(),
        before.len()
    );
    assert!(ctx.stores.compaction.read_summary().await.is_none());
    Ok(())
}

/// Regression: an established request that never yields a first event also hits
/// the same budget.
#[tokio::test]
async fn summary_pending_stream_first_event_timeout_is_enforced() -> anyhow::Result<()> {
    let backend: Arc<dyn LlmBackend> = Arc::new(PendingSummaryBackend);
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "summary-pending-first-event",
        |config| {
            summary_test_config(config);
            config.llm_first_event_timeout_secs = 1;
        },
        backend,
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;

    let error = compact(&ctx, "manual", 0)
        .await
        .expect_err("a pending stream must hit the first-event timeout")
        .to_string();
    assert!(error.contains("first event"), "{error}");
    assert!(ctx.stores.compaction.read_summary().await.is_none());
    Ok(())
}

/// Regression: a summary that stalls after its first event hits the idle budget.
#[tokio::test]
async fn summary_idle_timeout_is_enforced() -> anyhow::Result<()> {
    let backend: Arc<dyn LlmBackend> = Arc::new(StallingSummaryBackend);
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "summary-idle-timeout",
        |config| {
            summary_test_config(config);
            config.llm_first_event_timeout_secs = 60;
            config.llm_idle_timeout_secs = 1;
        },
        backend,
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;

    let started = std::time::Instant::now();
    let error = compact(&ctx, "manual", 0)
        .await
        .expect_err("the idle timeout must fail the summary")
        .to_string();
    let elapsed = started.elapsed();

    assert!(error.contains("idle timeout"), "{error}");
    assert!(
        elapsed < std::time::Duration::from_millis(1800),
        "the 1s idle budget must end the stalled summary: {elapsed:?}"
    );
    assert!(ctx.stores.compaction.read_summary().await.is_none());
    Ok(())
}

/// Regression: a failed establish closes its attempt token before the backoff and
/// before the next request starts; the parent token stays alive.
#[tokio::test]
async fn failed_compaction_attempt_is_cancelled_before_retry() -> anyhow::Result<()> {
    let backend = Arc::new(CancelTrackingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "summary-cancel-before-retry",
        |config| {
            summary_test_config(config);
            config.llm_recovery.request_max_retries = 1;
            config.llm_first_event_timeout_secs = 60;
            config.llm_idle_timeout_secs = 60;
        },
        backend.clone(),
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;

    let (compacted, _reason) = compact(&ctx, "manual", 0).await?;

    assert!(compacted, "the retry must still succeed");
    assert_eq!(backend.calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        *backend.first_cancelled_at_retry.lock().unwrap(),
        Some(true),
        "the failed attempt token must be cancelled before the retry starts"
    );
    assert!(ctx.stores.compaction.read_summary().await.is_some());
    Ok(())
}

#[tokio::test]
async fn summary_tool_call_fails_explicitly_without_advancing_context() -> anyhow::Result<()> {
    let backend = Arc::new(MockLlmBackend::new(
        "summary-tool-call",
        vec![vec![
            Ok(Event::ToolCall(crate::protocol::ToolCallEvent {
                name: "Read".into(),
                id: "summary-read-1".into(),
                input_json: json!({"path":"src/lib.rs"}),
                fields: Default::default(),
                parse_error: None,
                raw_arguments_digest: None,
            })),
            Ok(Event::Stop(StopEvent {
                reason: "tool_use".into(),
            })),
        ]],
    ));
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "summary-tool-call-invalid",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
            // One attempt: the retry budget for unusable summaries is
            // exercised by the dedicated recovery tests.
            config.llm_recovery.request_max_retries = 0;
        },
        backend,
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;
    let before = ctx.stores.compaction.active_messages().await?;

    let error = compact(&ctx, "manual", 0).await.unwrap_err();

    assert!(
        error
            .to_string()
            .contains("compaction attempted invalid tool call Read (summary-read-1)"),
        "{error:#}"
    );
    assert_eq!(ctx.stores.compaction.active_messages().await?, before);
    assert!(ctx.stores.compaction.read_summary().await.is_none());
    Ok(())
}

#[test]
fn zero_context_window_keeps_request_budget_unbounded() {
    let config = Config {
        max_context_tokens: 0,
        max_tokens: 16_000,
        ..Config::default()
    };
    assert_eq!(effective_max_tokens(&config), 16_000);
    assert_eq!(request_input_limit(&config), usize::MAX);
}

#[tokio::test]
async fn forced_triggers_compact_below_the_savings_ratio() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "forced-low-savings",
        |cfg| {
            cfg.max_context_tokens = 1_000_000;
            cfg.context_compact_pct = 1;
            cfg.context_compact_tail_tokens = 10_000;
        },
        summary_backend(),
    )
    .await?;
    // 可折叠段很小、热尾部很大：saved / total 远低于 10%。
    ctx.stores
        .store
        .add_user(&format!("turn0 {}", "p".repeat(2_000)))
        .await?;
    ctx.stores.store.add_assistant("ack", "", &[]).await?;
    ctx.stores
        .store
        .add_user(&format!("turn1 {}", "q".repeat(90_000)))
        .await?;
    ctx.stores.store.add_assistant("ack", "", &[]).await?;
    ctx.stores.store.add_user("turn2").await?;
    ctx.stores.store.add_assistant("ack", "", &[]).await?;

    let (auto, reason) = compact(&ctx, "auto", 900_000).await?;
    assert!(!auto, "auto 必须保留 10% 收益门控：{reason}");
    assert!(reason.contains("savings too small"), "{reason}");

    let (forced, reason) = compact(&ctx, "preflight", 900_000).await?;
    assert!(
        forced,
        "强制触发只要真能省就必须压缩（否则必然失败）：{reason}"
    );
    Ok(())
}

/// 边界（显式契约）：窗口里只剩最近两个真实 user 消息时，切点只能是 0，
/// 压缩不发生——这是已知边界（B 方案暂不做），调用方应该用下一条输入续跑。
#[tokio::test]
async fn window_with_only_two_user_turns_cannot_compact() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "two-user-window-boundary",
        |cfg| {
            cfg.max_context_tokens = 1_000_000;
            // 热尾部大于全部历史：切点只能落在窗口起点。
            cfg.context_compact_tail_tokens = 1_000_000;
        },
        summary_backend(),
    )
    .await?;
    ctx.stores.store.add_user("first request").await?;
    ctx.stores.store.add_assistant("ack", "", &[]).await?;
    ctx.stores.store.add_user("second request").await?;
    ctx.stores.store.add_assistant("ack", "", &[]).await?;

    let (compacted, reason) = compact(&ctx, "preflight", 900_000).await?;
    assert!(!compacted);
    assert!(reason.contains("no safe boundary"), "{reason}");
    Ok(())
}

#[test]
fn cut_point_can_compact_completed_tool_exchanges_in_one_user_turn() {
    let messages = vec![
        json!({"role":"user","content":"fix it"}),
        json!({"role":"assistant","content":[{"type":"tool_use","id":"a","name":"Read","input":{"path":"a"}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"x".repeat(2000)}]}),
        json!({"role":"assistant","content":[{"type":"tool_use","id":"b","name":"Read","input":{"path":"b"}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"b","content":"new"}]}),
    ];
    let cut = find_compaction_cut_point(&messages, 10);
    assert!(cut > 0);
    assert_eq!(messages[cut]["role"], "assistant");
}

#[test]
fn cut_point_keeps_recent_user_messages_over_token_budget() {
    let mut messages = Vec::new();
    for turn in 0..3 {
        messages.push(json!({"role":"user","content":format!("user {turn}")}));
        messages.push(json!({"role":"assistant","content":[{"type":"tool_use","id":format!("t{turn}"),"name":"Read","input":{"path":"a"}}]}));
        messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":format!("t{turn}"),"content":"x".repeat(2000)}]}));
    }
    let cut = find_compaction_cut_point(&messages, 100);
    assert!(cut > 0, "expected a compaction boundary");
    let users_in_tail = messages[cut..]
        .iter()
        .filter(|m| is_real_user_message(m))
        .count();
    assert!(
        users_in_tail >= COMPACTION_MIN_TAIL_USER_MESSAGES,
        "cut={cut} retained {users_in_tail} user messages"
    );
    assert!(is_safe_context_start(&messages[cut]));
}

#[test]
fn cut_point_ignores_runtime_injected_user_messages() {
    // 引擎注入的 user-role 消息（todo progress/final reminder、todo
    // sync、signal recovery，以及带 internal 标记的消息）不得计入
    // "真实 user 消息"：否则同轮多个内部消息会让守卫保留它们却裁掉
    // 上一条真实用户约束。
    let mut messages = Vec::new();
    messages.push(json!({"role":"user","content":"head constraint"}));
    messages.push(json!({"role":"assistant","content":[{"type":"tool_use","id":"t1","name":"Read","input":{"path":"a"}}]}));
    messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"x".repeat(3000)}]}));
    // Injected messages in the middle of the history: string-prefix
    // markers, the final-reminder marker, and the metadata flag path.
    messages.push(json!({"role":"user","content":"<todo-progress-reminder>reassess the active batch</todo-progress-reminder>"}));
    messages
        .push(json!({"role":"user","content":"<todo-sync revision=\"3\">projection</todo-sync>"}));
    messages.push(json!({"role":"user","content":"[System note: belief 0.5 is below the recovery threshold. Enter SIGNAL_RECOVERY mode.]"}));
    messages.push(json!({"role":"user","content":"<todo-final-reminder>finish verified work or pause</todo-final-reminder>"}));
    messages.push(json!({"role":"user","content":"plain injected text","internal":true}));
    // Two real constraints near the tail, after the injected messages.
    messages.push(json!({"role":"user","content":"latest constraint A"}));
    messages.push(json!({"role":"assistant","content":[{"type":"tool_use","id":"t2","name":"Read","input":{"path":"b"}}]}));
    messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t2","content":"y".repeat(200)}]}));
    messages.push(json!({"role":"user","content":"latest constraint B"}));
    messages.push(json!({"role":"assistant","content":[{"type":"tool_use","id":"t3","name":"Read","input":{"path":"c"}}]}));
    messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"t3","content":"z".repeat(3000)}]}));

    let real_users_total = messages.iter().filter(|m| is_real_user_message(m)).count();
    assert_eq!(
        real_users_total, 3,
        "injected messages must not count as real users"
    );
    let cut = find_compaction_cut_point(&messages, 800);
    assert!(cut > 0, "expected a compaction boundary");
    let users_in_tail = messages[cut..]
        .iter()
        .filter(|m| is_real_user_message(m))
        .count();
    assert!(
        users_in_tail >= COMPACTION_MIN_TAIL_USER_MESSAGES,
        "cut={cut} retained {users_in_tail} real user messages"
    );
    assert!(is_safe_context_start(&messages[cut]));
}

#[test]
fn cut_point_with_few_users_keeps_token_based_boundary() {
    let messages = vec![
        json!({"role":"user","content":"fix it"}),
        json!({"role":"assistant","content":[{"type":"tool_use","id":"a","name":"Read","input":{"path":"a"}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"x".repeat(2000)}]}),
    ];
    let cut = find_compaction_cut_point(&messages, 100);
    assert_eq!(messages[cut]["role"], "assistant");
}

/// 候选验收必须与真实请求走同一投影。已消费的图片降为文本引用后
/// 不得再按图片计费；未消费的图片仍按像素预算计入。
#[test]
fn candidate_estimate_matches_real_projection() {
    let candidate = vec![
        json!({"role":"user","content":[{"type":"tool_attachment",
            "url":"image://audit","width":4096,"height":4096,"format":"png"}]}),
        json!({"role":"assistant","content":"Image already inspected"}),
    ];
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let projected = shape
        .estimate(&crate::session::plan::project_full_request(&candidate).unwrap())
        .unwrap();
    let accepted = estimate_candidate_tokens(shape, &candidate, None).unwrap();
    assert_eq!(
        accepted, projected,
        "candidate acceptance must use the real projection"
    );
    let raw = shape.estimate(&candidate).unwrap();
    assert!(
        accepted < raw,
        "a consumed image must not be billed twice: {accepted} vs {raw}"
    );
}

/// 派生展示额度按 UTF-8 字节上界约束，4 字节字符不得超额。
#[test]
fn derived_display_respects_four_byte_text_budget() {
    let rendered = super::bounded_derived_text(&"😀".repeat(2_000), 256);
    assert!(rendered.len() <= 256 * 3, "{} > 768 bytes", rendered.len());
}

/// ASCII/CJK/emoji/控制字符在 0/1/255/256/MAX 额度下都不越界，
/// 额度充足时与原文一致。
#[test]
fn derived_display_respects_byte_allowance_across_text_shapes() {
    for allowance in [0usize, 1, 255, 256, usize::MAX] {
        for text in [
            "a".repeat(4_000),
            "中".repeat(4_000),
            "😀".repeat(2_000),
            "esc\u{7}\t\n".repeat(1_000),
        ] {
            let rendered = super::bounded_derived_text(&text, allowance);
            if allowance == usize::MAX {
                assert_eq!(rendered, text);
                continue;
            }
            assert!(
                rendered.len() <= allowance * 3,
                "allowance {allowance}: {} bytes > {}",
                rendered.len(),
                allowance * 3
            );
        }
    }
}

/// plan 派生 checkpoint 的额度也覆盖包装，正文按剩余空间截短。
#[tokio::test]
async fn plan_checkpoint_respects_whole_block_budget() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!(
        "mink-plan-bound-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir)?;
    let summary_path = dir.join("summary.txt");
    std::fs::write(dir.join("plan.md"), "中😀".repeat(10_000))?;

    let message = crate::session::compaction_cut::read_active_plan_checkpoint(&summary_path, 256)?
        .expect("plan checkpoint present");
    let content = message["content"].as_str().unwrap();
    assert!(
        content.len() <= 256 * 3,
        "plan checkpoint must respect the whole-block budget: {} bytes",
        content.len()
    );
    assert!(content.contains("<active-plan-checkpoint>"));

    let full =
        crate::session::compaction_cut::read_active_plan_checkpoint(&summary_path, usize::MAX)?
            .expect("plan checkpoint present");
    assert!(
        !full["content"]
            .as_str()
            .unwrap()
            .contains("derived display truncated")
    );
    let _ = std::fs::remove_dir_all(dir);
    Ok(())
}

#[test]
fn candidate_estimate_keeps_unconsumed_attachment_billed() {
    let fresh = vec![json!({"role":"user","content":[{"type":"tool_attachment",
            "url":"image://fresh","width":512,"height":512,"format":"png"}]})];
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let accepted = estimate_candidate_tokens(shape, &fresh, None).unwrap();
    assert_eq!(accepted, shape.estimate(&fresh).unwrap());
}

#[test]
fn candidate_estimate_includes_predicted_todo_sync() {
    let candidate = vec![json!({"role":"user","content":"hello"})];
    let snapshot = crate::session::todo::TodoSnapshot {
        revision: 1,
        items: vec![crate::session::todo::TodoItem {
            id: "T0001".into(),
            content: "inspect".into(),
            status: crate::session::todo::TodoStatus::InProgress,
        }],
        ..Default::default()
    };
    let todo = TodoCandidateState {
        snapshot: &snapshot,
        read_provider: "TodoRead",
        allowance_tokens: usize::MAX,
    };
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let mut expected = candidate.clone();
    expected.push(crate::session::todo::sync_message_bounded(
        &snapshot,
        "TodoRead",
        usize::MAX,
    ));
    let expected_tokens = shape
        .estimate(&crate::session::plan::project_full_request(&expected).unwrap())
        .unwrap();
    assert_eq!(
        estimate_candidate_tokens(shape, &candidate, Some(&todo)).unwrap(),
        expected_tokens
    );
    assert!(
        expected_tokens > shape.estimate(&candidate).unwrap(),
        "the predicted TodoSync must be billed"
    );
}

/// 历史 revision 领先权威文件或元数据损坏时必须 fail closed，
/// 不得静默按旧快照同步或把损坏值当成 revision 0。
#[test]
fn candidate_todo_sync_fails_closed_on_ahead_or_broken_revisions() {
    let snapshot = crate::session::todo::TodoSnapshot {
        revision: 1,
        ..Default::default()
    };
    let todo = TodoCandidateState {
        snapshot: &snapshot,
        read_provider: "TodoRead",
        allowance_tokens: 0,
    };
    let ahead = vec![json!({"role":"user","content":"x",
        "_mink":{"todo_revision":5,"todo_state_kind":"sync"}})];
    let error = candidate_todo_sync(&ahead, Some(&todo))
        .unwrap_err()
        .to_string();
    assert!(error.contains("newer than persisted revision"), "{error}");
    let broken = vec![json!({"role":"user","content":"x",
        "_mink":{"todo_revision":"not-a-number"}})];
    assert!(
        candidate_todo_sync(&broken, Some(&todo)).is_err(),
        "corrupt metadata must fail closed instead of defaulting to revision 0"
    );
}

/// 净收益门控的边界（auto ≥10%，强制路径严格下降）。
#[test]
fn net_benefit_gate_boundaries() {
    assert!(net_benefit_sufficient("auto", 100, 90));
    assert!(net_benefit_sufficient("auto", 100, 89));
    assert!(!net_benefit_sufficient("auto", 100, 91));
    assert!(!net_benefit_sufficient("auto", 100, 100));
    assert!(!net_benefit_sufficient("auto", 100, 101));
    assert!(!net_benefit_sufficient("auto", 100, 99));
    assert!(net_benefit_sufficient("preflight", 100, 99));
    assert!(net_benefit_sufficient("manual", 100, 99));
    assert!(net_benefit_sufficient("overflow", 100, 99));
    assert!(!net_benefit_sufficient("preflight", 100, 100));
    assert!(!net_benefit_sufficient("manual", 100, 100));
    // 没有真实估算的旧入口不做门控。
    assert!(net_benefit_sufficient("auto", 0, usize::MAX));
}

/// 摘要 + checkpoint 比原请求更大时不得发布，状态不变。
#[tokio::test]
async fn oversized_net_summary_is_not_published() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "net-benefit-rejection",
        |config| {
            config.max_context_tokens = 200_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        Arc::new(HugeSummaryBackend),
    )
    .await?;
    for index in 0..4 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(200)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}"), "", &[])
            .await?;
    }
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let before =
        estimate_candidate_tokens(shape, &ctx.stores.compaction.active_messages().await?, None)?;
    let (compacted, reason) = ctx
        .stores
        .compaction
        .evaluate_and_compact_with_prefix(
            "preflight",
            before,
            LlmModelTarget::new("flash", None),
            None,
            None,
            None,
            Some(shape),
            None,
        )
        .await?;
    assert!(!compacted, "{reason}");
    assert!(reason.contains("no net benefit"), "{reason}");
    let after =
        estimate_candidate_tokens(shape, &ctx.stores.compaction.active_messages().await?, None)?;
    assert_eq!(
        after, before,
        "a rejected summary must not change the projection"
    );
    assert!(ctx.stores.compaction.read_summary().await.is_none());
    Ok(())
}

/// 严格切点非零、但「保留两条 user」的候选放不下时，超预算请求按预算可行性
/// 退化到最新安全边界（`_cut=degraded`），而不是直接转应急。
#[tokio::test]
async fn over_budget_strict_candidate_falls_back_to_budget_feasible_cut() -> anyhow::Result<()> {
    use crate::session::compaction::request_input_limit;
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "over-budget-strict-kept",
        |cfg| {
            cfg.max_context_tokens = 20_000;
            cfg.context_reserve_tokens = 4_000;
            cfg.context_compact_tail_tokens = 1;
        },
        backend.clone(),
    )
    .await?;
    // 一个小旧轮次 + 两个各 27,000 字符的 user 轮次：严格 cut 非零，但保留两条 user
    // 的候选超过输入预算；最新安全边界的短摘要可以装下。
    ctx.stores.store.add_user("old request").await?;
    ctx.stores
        .store
        .add_assistant("old progress", "", &[])
        .await?;
    ctx.stores
        .store
        .add_user(&format!("first {}", "x".repeat(27_000)))
        .await?;
    ctx.stores.store.add_assistant("progress", "", &[]).await?;
    ctx.stores
        .store
        .add_user(&format!("second {}", "y".repeat(27_000)))
        .await?;
    ctx.stores
        .store
        .add_assistant("progress two", "", &[])
        .await?;
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let active = ctx.stores.compaction.active_messages().await?;
    let context_tokens = estimate_candidate_tokens(shape, &active, None)?;
    assert!(
        context_tokens > request_input_limit(&ctx.config),
        "the fixture must be over budget: {context_tokens}"
    );
    let (compacted, detail) = ctx
        .stores
        .compaction
        .evaluate_and_compact_with_prefix_bounded(
            "preflight",
            context_tokens,
            LlmModelTarget::new("flash", None),
            None,
            None,
            None,
            Some(shape),
            None,
            None,
        )
        .await?;
    assert!(compacted, "{detail}");
    assert!(detail.contains("_cut=degraded"), "{detail}");
    assert_eq!(backend.requests.lock().unwrap().len(), 1);
    Ok(())
}

/// 严格可行性预判必须复用真实候选前缀（含 active-plan checkpoint）
/// 与摘要消息包装；长 Plan 存在时不能因「裸尾部可行」而放弃 degraded 摘要。
#[tokio::test]
async fn strict_feasibility_accounts_for_active_plan() -> anyhow::Result<()> {
    use crate::session::compaction::request_input_limit;
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "strict-feasibility-plan",
        |cfg| {
            cfg.max_context_tokens = 20_000;
            cfg.context_reserve_tokens = 4_000;
            cfg.context_compact_tail_tokens = 1;
        },
        backend.clone(),
    )
    .await?;
    // 长 Plan（6000 ASCII 字符）通过 PlanStore 建立，不直接写运行时文件。
    ctx.stores
        .plan_store
        .set_draft(&format!("# Plan\n{}", "p".repeat(6_000)), 64_000)?;
    ctx.stores.plan_store.confirm()?;
    let plan_before = std::fs::read_to_string(ctx.stores.store.path().with_file_name("plan.md"))?;
    assert!(plan_before.contains(&"p".repeat(1_000)));

    // 旧轮次 + 两个 22,000 字符 user 轮次：裸尾部看似可行，加上 Plan 后超额。
    ctx.stores
        .store
        .add_user(&format!("old {}", "o".repeat(6_000)))
        .await?;
    ctx.stores
        .store
        .add_assistant("old progress", "", &[])
        .await?;
    ctx.stores
        .store
        .add_user(&format!("first {}", "x".repeat(22_000)))
        .await?;
    ctx.stores.store.add_assistant("progress", "", &[]).await?;
    ctx.stores
        .store
        .add_user(&format!("second {}", "y".repeat(22_000)))
        .await?;
    ctx.stores
        .store
        .add_assistant("progress two", "", &[])
        .await?;
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let active = ctx.stores.compaction.active_messages().await?;
    let context_tokens = estimate_candidate_tokens(shape, &active, None)?;
    assert!(
        context_tokens > request_input_limit(&ctx.config),
        "the fixture must be over budget: {context_tokens}"
    );
    let (compacted, detail) = ctx
        .stores
        .compaction
        .evaluate_and_compact_with_prefix_bounded(
            "preflight",
            context_tokens,
            LlmModelTarget::new("flash", None),
            None,
            None,
            None,
            Some(shape),
            None,
            None,
        )
        .await?;
    assert!(compacted, "{detail}");
    assert!(detail.contains("_mode=summary"), "{detail}");
    assert!(detail.contains("_cut=degraded"), "{detail}");
    assert_eq!(backend.requests.lock().unwrap().len(), 1);

    // 权威 Plan 与原始历史不得被改写。
    assert_eq!(
        std::fs::read_to_string(ctx.stores.store.path().with_file_name("plan.md"))?,
        plan_before
    );
    let history = serde_json::to_string(&ctx.stores.store.lines().await?)?;
    assert!(history.contains(&"y".repeat(1_000)));
    Ok(())
}

/// 共享 round 期限耗尽后，摘要评估与应急都必须拒绝发布；取消优先于期限。
#[tokio::test]
async fn expired_round_deadline_blocks_emergency_publish() -> anyhow::Result<()> {
    use crate::session::compaction::{is_compaction_deadline_expired, is_compaction_interrupted};
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "expired-round-emergency",
        |cfg| {
            cfg.max_context_tokens = 64_000;
            cfg.context_reserve_tokens = 8_000;
            cfg.context_compact_tail_tokens = 1;
        },
        summary_backend(),
    )
    .await?;
    ctx.stores
        .store
        .add_user(&format!("seed {}", "x".repeat(2_000)))
        .await?;
    ctx.stores.store.add_assistant("progress", "", &[]).await?;
    ctx.stores
        .store
        .add_user(&format!("seed two {}", "y".repeat(2_000)))
        .await?;
    ctx.stores
        .store
        .add_assistant("progress two", "", &[])
        .await?;
    ctx.stores
        .store
        .add_user(&format!("seed three {}", "z".repeat(2_000)))
        .await?;
    ctx.stores
        .store
        .add_assistant("progress three", "", &[])
        .await?;
    let messages = ctx.stores.compaction.active_messages().await?;
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let expired = std::time::Instant::now() - std::time::Duration::from_secs(1);

    // 1) 摘要评估在共享期限已过时定型为 deadline，而不是可转应急的摘要失败。
    let error = ctx
        .stores
        .compaction
        .evaluate_and_compact_with_prefix_bounded(
            "preflight",
            1,
            LlmModelTarget::new("flash", None),
            None,
            None,
            None,
            Some(shape),
            None,
            Some(expired),
        )
        .await
        .expect_err("an expired round deadline must fail the summary evaluation");
    assert!(is_compaction_deadline_expired(&error), "{error:#}");

    // 2) 应急入口同样拒绝，且不产生任何状态变更。
    let error = crate::agent::compactor::commit_emergency_checkpoint(
        &ctx,
        "audit_expired",
        shape,
        None,
        None,
        Some(expired),
        &messages,
    )
    .await
    .expect_err("an expired round deadline must refuse the emergency checkpoint");
    assert!(is_compaction_deadline_expired(&error), "{error:#}");
    assert!(ctx.stores.compaction.read_summary().await.is_none());
    let projection = serde_json::to_string(&ctx.stores.compaction.active_messages().await?)?;
    assert!(
        !projection.contains("emergency-context-excerpt"),
        "{projection}"
    );

    // 3) cancel 与期限同时到达：取消优先（不得因超时改变中断分类）。
    ctx.interrupt.trigger();
    let error = crate::agent::compactor::commit_emergency_checkpoint(
        &ctx,
        "audit_cancel",
        shape,
        None,
        None,
        Some(expired),
        &messages,
    )
    .await
    .expect_err("cancel must win over the deadline");
    assert!(is_compaction_interrupted(&error), "{error:#}");
    ctx.interrupt.reset();
    Ok(())
}

#[tokio::test]
async fn startup_rebuilds_missing_or_stale_summary_projection() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-rebuild-projection-source",
        |config| config.context_compact_tail_tokens = 1,
        summary_backend(),
    )
    .await?;
    let state_path = ctx.stores.store.path().with_file_name("context-state.json");
    let state = CompactionState {
        active_start: 0,
        summary: "authoritative summary".into(),
        ..CompactionState::default()
    };
    crate::session::atomic_file::atomic_replace(&state_path, &serde_json::to_vec_pretty(&state)?)?;
    std::fs::write(
        ctx.stores.store.path().with_file_name("summary.txt"),
        "stale projection\n",
    )?;

    let engine = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::default()),
    )?;

    assert_eq!(
        engine.current_summary()?.as_deref(),
        Some("authoritative summary")
    );
    assert_eq!(
        std::fs::read_to_string(ctx.stores.store.path().with_file_name("summary.txt"))?,
        "authoritative summary\n"
    );
    Ok(())
}

#[derive(Default)]
struct RecordingSessionEventSink {
    events: Mutex<Vec<crate::events::EventLog>>,
}

impl crate::runtime::SessionEventSink for RecordingSessionEventSink {
    fn on_session_event(&self, _session_id: &str, event: &crate::events::EventLog) {
        self.events.lock().unwrap().push(event.clone());
    }
}

#[tokio::test]
async fn compaction_events_reach_the_sink_without_disk_logging() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compaction-sink",
        |config| {
            config.log_events = false;
        },
        summary_backend(),
    )
    .await?;
    let sink = Arc::new(RecordingSessionEventSink::default());
    let engine = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::new(
            vec![sink.clone()],
        )),
    )?;

    engine.write_event(crate::events::EventLog::Compact {
        version: Some(2),
        trigger: "manual".into(),
        result: "summary".into(),
    });
    engine.log_compact_event(&UsageEvent {
        input_tokens: 10,
        output_tokens: 2,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
    });
    engine.log_compaction_check(
        "auto",
        &PressureDecision {
            source: "provider_calibrated",
            effective_tokens: 90,
            provider_baseline_tokens: Some(80),
        },
        120,
        64,
    );

    let events = sink.events.lock().unwrap();
    assert_eq!(events.len(), 3);
    assert!(matches!(
        &events[0],
        crate::events::EventLog::Compact { trigger, .. } if trigger == "manual"
    ));
    assert!(matches!(
        &events[1],
        crate::events::EventLog::Usage { kind, .. } if kind == "compact"
    ));
    assert!(matches!(
        &events[2],
        crate::events::EventLog::CompactionCheck {
            trigger,
            pressure_source,
            local_tokens,
            provider_baseline_tokens,
            calibrated_tokens,
            threshold_tokens,
            ..
        } if trigger == "auto"
            && pressure_source == "provider_calibrated"
            && *local_tokens == 120
            && *provider_baseline_tokens == Some(80)
            && *calibrated_tokens == Some(90)
            && *threshold_tokens == 64
    ));
    Ok(())
}

#[tokio::test]
async fn real_compaction_check_emits_through_the_sink_without_disk_logging() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compaction-check-sink",
        |config| {
            config.log_events = false;
            config.max_context_tokens = 1_000_000;
        },
        summary_backend(),
    )
    .await?;
    let sink = Arc::new(RecordingSessionEventSink::default());
    let engine = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::new(
            vec![sink.clone()],
        )),
    )?;

    let (compacted, reason) = engine
        .evaluate_and_compact(
            "auto",
            0,
            crate::llm::client::LlmModelTarget::new("flash", None),
        )
        .await?;
    assert!(!compacted);
    assert_eq!(reason, "below threshold");
    let events = sink.events.lock().unwrap();
    assert!(
        events.iter().any(|event| matches!(
            event,
            crate::events::EventLog::CompactionCheck { trigger, .. } if trigger == "auto"
        )),
        "expected an auto CompactionCheck through the sink: {events:?}"
    );
    Ok(())
}

/// 摘要失败诊断的稳定原因码（不把 provider 长正文带进提示）。
#[test]
fn summary_unavailable_reason_codes_are_bounded() {
    let make = |message: &str| SummaryUnavailable::error(message.to_string());
    assert_eq!(
        summary_unavailable_reason(&make("request_retry_exhausted: empty response")),
        Some("retry_exhausted")
    );
    assert_eq!(
        summary_unavailable_reason(&make(
            "request_timeout: compaction summary deadline exceeded"
        )),
        Some("timeout")
    );
    assert_eq!(
        summary_unavailable_reason(&make(
            "compaction candidate remains over the request input budget: 10 > 5 tokens"
        )),
        Some("budget")
    );
    assert_eq!(
        summary_unavailable_reason(&make(
            "compaction summary leaves no practical output budget: input 7 tokens of window 6"
        )),
        Some("budget")
    );
    assert_eq!(
        summary_unavailable_reason(&make("invalid stop reason \"length\"")),
        Some("invalid_output")
    );
    assert_eq!(
        summary_unavailable_reason(&make(
            "failed to generate context summary: HTTP 500: huge body"
        )),
        Some("upstream")
    );
    assert_eq!(
        summary_unavailable_reason(&make("something else entirely")),
        Some("unavailable")
    );
    assert_eq!(
        summary_unavailable_reason(&anyhow::anyhow!("plain error")),
        None
    );
}

#[tokio::test]
async fn startup_repairs_legacy_cut_on_internal_user_message() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-repair-internal-boundary",
        |_| {},
        summary_backend(),
    )
    .await?;
    ctx.stores.store.add_user("head constraint").await?;
    ctx.stores
        .store
        .add_assistant("head response", "", &[])
        .await?;
    ctx.stores
        .store
        .add_runtime_user("plain injected text")
        .await?;
    ctx.stores
        .store
        .add_assistant("next safe boundary", "", &[])
        .await?;

    let state_path = ctx.stores.store.path().with_file_name("context-state.json");
    let state = CompactionState {
        active_start: 2,
        summary: "authoritative summary".into(),
        ..CompactionState::default()
    };
    crate::session::atomic_file::atomic_replace(&state_path, &serde_json::to_vec_pretty(&state)?)?;

    let writer = crate::session::event_log::EventLogWriter::start(ctx.paths.events_path.clone());
    let engine = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        Some(writer.clone()),
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::default()),
    )?;
    engine.validate_startup().await?;
    assert_eq!(engine.current_state()?.active_start, 3);

    // The skipped message is carried into the next summary input…
    let active = ctx.stores.store.lines_from(3).await?;
    let input = engine
        .build_summary_input(&active, 1, None, false, LlmModelTarget::new("flash", None))
        .await?;
    let serialized = serde_json::to_string(&input.messages)?;
    assert!(
        serialized.contains("plain injected text"),
        "skipped startup-repair history missing from summary input: {serialized}"
    );
    // A second attempt (e.g. after a failed/interrupted request) must still
    // carry the loss: building the input must not consume it.
    let retry = engine
        .build_summary_input(&active, 1, None, false, LlmModelTarget::new("flash", None))
        .await?;
    let retry_serialized = serde_json::to_string(&retry.messages)?;
    assert!(
        retry_serialized.contains("plain injected text"),
        "repair loss must survive a failed summary attempt: {retry_serialized}"
    );

    // …and the repair itself is visible as an event.
    writer.flush().await?;
    let events = tokio::fs::read_to_string(&ctx.paths.events_path).await?;
    assert!(events.contains("startup_repair"), "{events}");
    assert!(events.contains("skipped 1 message(s)"), "{events}");
    Ok(())
}

#[tokio::test]
async fn compaction_keeps_full_history_and_persists_state() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-keeps-history",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_compact_pct = 65;
            config.context_reserve_tokens = 12_000;
            config.context_compact_tail_tokens = 16_000;
            config.context_compact_max_output_tokens = 2_048;
        },
        summary_backend(),
    )
    .await?;
    for index in 0..4 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(8_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}: {}", "y".repeat(8_000)), "", &[])
            .await?;
    }

    let full_history = ctx.stores.store.lines().await?;
    let (compacted, _) = compact(&ctx, "manual", 50_000).await?;
    assert!(compacted);
    assert_eq!(ctx.stores.store.lines().await?, full_history);

    let projected = ctx.stores.compaction.active_messages().await?;
    assert!(projected.len() < full_history.len());
    let persisted = load_state(&ctx.stores.store.path().with_file_name("context-state.json"))?;
    assert!(persisted.active_start > 0);
    assert!(!persisted.summary.is_empty());
    assert!(
        !ctx.stores
            .store
            .path()
            .with_file_name("summary.txt")
            .with_file_name("context-state.json")
            .with_extension("json.tmp")
            .exists()
    );
    Ok(())
}

#[tokio::test]
async fn compaction_interrupts_pending_summary_without_committing() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-interrupt",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        Arc::new(PendingSummaryBackend),
    )
    .await?;
    for index in 0..3 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(2_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}: {}", "y".repeat(2_000)), "", &[])
            .await?;
    }
    let compaction = ctx.stores.compaction.clone();
    let task = tokio::spawn(async move {
        compaction
            .evaluate_and_compact("manual", 0, LlmModelTarget::new("flash", None))
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    ctx.interrupt.trigger();
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await??
        .unwrap_err()
        .to_string();
    assert!(error.contains("compaction interrupted"), "{error}");
    assert_eq!(
        load_state(&ctx.stores.store.path().with_file_name("context-state.json"))?.active_start,
        0
    );
    Ok(())
}

#[tokio::test]
async fn enabled_input_reduction_changes_only_the_summary_request() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-input-reduction",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
            config.context_compact_max_output_tokens = 1_234;
            config.context_compact_input_reduction = true;
        },
        backend.clone(),
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;

    let full_history = ctx.stores.store.lines().await?;
    let (compacted, _) = ctx
        .stores
        .compaction
        .evaluate_and_compact(
            "manual",
            0,
            LlmModelTarget::new("active-summary-model", Some("active-summary")),
        )
        .await?;
    assert!(compacted);
    assert_eq!(ctx.stores.store.lines().await?, full_history);

    let guard = backend.requests.lock().unwrap();
    let request = guard.first().expect("summary request captured");
    assert_eq!(request.model, "active-summary-model");
    assert_eq!(request.model_alias.as_deref(), Some("active-summary"));
    assert_eq!(request.max_tokens, 1_234);
    assert!(
        request
            .system_prompt
            .starts_with("Summarize coding-agent history")
    );
    let serialized = serde_json::to_string(&request.messages)?;
    assert!(serialized.contains("command=cargo test"));
    assert!(serialized.contains("Process completed with exit code 1."));
    assert!(!serialized.contains("private reasoning"));
    assert!(serialized.contains("seven non-empty fields"));
    for field in ["Task focus:", "Errors:", "Decisions:", "Reflections:"] {
        assert!(serialized.contains(field), "instruction missing {field}");
    }
    assert!(serialized.contains("Write (none) for any field without content."));
    Ok(())
}

#[tokio::test]
async fn disabled_input_reduction_sends_original_structured_history() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-without-input-reduction",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
            config.context_compact_max_output_tokens = 1_234;
            config.context_compact_input_reduction = false;
        },
        backend.clone(),
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;

    assert!(compact(&ctx, "manual", 0).await?.0);

    let guard = backend.requests.lock().unwrap();
    let request = guard.first().expect("summary request captured");
    let serialized = serde_json::to_string(&request.messages)?;
    assert!(serialized.contains("private reasoning"));
    assert!(serialized.contains("\"type\":\"tool_use\""));
    assert!(serialized.contains("cargo test"));
    assert!(!serialized.contains("<conversation>"));
    Ok(())
}

#[tokio::test]
async fn repeated_compaction_advances_boundary_and_merges_previous_summary() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-repeatedly",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
            config.context_compact_max_output_tokens = 1_234;
            config.context_compact_input_reduction = true;
        },
        backend.clone(),
    )
    .await?;
    for index in 0..3 {
        ctx.stores
            .store
            .add_user(&format!(
                "first batch request {index}: {}",
                "x".repeat(2_000)
            ))
            .await?;
        ctx.stores
            .store
            .add_assistant(
                &format!("first batch progress {index}: {}", "y".repeat(2_000)),
                "",
                &[],
            )
            .await?;
    }

    assert!(compact(&ctx, "manual", 0).await?.0);
    let state_path = ctx.stores.store.path().with_file_name("context-state.json");
    let first_state = load_state(&state_path)?;
    assert!(first_state.active_start > 0);

    for index in 0..3 {
        ctx.stores
            .store
            .add_user(&format!(
                "second batch request {index}: {}",
                "a".repeat(2_000)
            ))
            .await?;
        ctx.stores
            .store
            .add_assistant(
                &format!("second batch progress {index}: {}", "b".repeat(2_000)),
                "",
                &[],
            )
            .await?;
    }
    let full_history = ctx.stores.store.lines().await?;

    assert!(compact(&ctx, "manual", 0).await?.0);

    let second_state = load_state(&state_path)?;
    assert!(second_state.active_start > first_state.active_start);
    assert_eq!(ctx.stores.store.lines().await?, full_history);
    let projected = ctx.stores.compaction.active_messages().await?;
    assert!(projected.len() < full_history.len());
    assert_eq!(projected[0]["role"], "user");
    assert_eq!(projected[0]["internal"], true);
    assert!(
        projected[0]["content"]
            .as_str()
            .is_some_and(|c| c.contains("<compacted-summary>"))
    );
    let last_user = projected
        .iter()
        .rposition(|m| {
            m.get("role").and_then(Value::as_str) == Some("user")
                && m.get("content").is_some_and(Value::is_string)
        })
        .expect("compacted projection keeps a real user message");
    for (index, message) in projected.iter().enumerate() {
        if index > last_user {
            assert_ne!(
                message.get("role").and_then(Value::as_str),
                Some("system"),
                "system fragment appears after the last user message"
            );
        }
    }
    let snapshots = projected
        .iter()
        .filter(|m| {
            m.get("content")
                .and_then(Value::as_str)
                .is_some_and(|c| c.contains("<compacted-summary>"))
        })
        .count();
    assert_eq!(snapshots, 1, "context snapshot must appear exactly once");

    let guard = backend.requests.lock().unwrap();
    assert_eq!(guard.len(), 2);
    let second_request = serde_json::to_string(&guard[1].messages)?;
    assert!(second_request.contains("<compacted-summary>"));
    assert!(guard[1].messages.iter().any(|message| {
        message
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.contains(&first_state.summary))
    }));
    assert!(second_request.contains("second batch request"));
    Ok(())
}

#[tokio::test]
async fn compacted_history_projects_active_plan_after_summary_and_removes_it_on_clear()
-> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "active-plan-checkpoint",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        summary_backend(),
    )
    .await?;
    for index in 0..3 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(2_000)))
            .await?;
        ctx.stores.store.add_assistant("progress", "", &[]).await?;
    }
    tokio::fs::write(
        &ctx.stores.store.path().with_file_name("plan.md"),
        "# Active plan\n1. implement\n2. verify\n",
    )
    .await?;
    assert!(compact(&ctx, "manual", 0).await?.0);

    let projected = ctx.stores.compaction.active_messages().await?;
    assert!(
        projected[0]["content"]
            .as_str()
            .is_some_and(|content| content.contains("<compacted-summary>"))
    );
    assert!(
        projected[1]["content"]
            .as_str()
            .is_some_and(|content| content.contains("<active-plan-checkpoint>\n# Active plan"))
    );
    assert_eq!(projected[0]["role"], "user");
    assert_eq!(projected[1]["role"], "user");
    assert_eq!(projected[0]["internal"], true);
    assert_eq!(projected[1]["internal"], true);

    tokio::fs::remove_file(&ctx.stores.store.path().with_file_name("plan.md")).await?;
    let cleared = ctx.stores.compaction.active_messages().await?;
    assert!(cleared.iter().all(|message| {
        !message["content"]
            .as_str()
            .is_some_and(|content| content.contains("<active-plan-checkpoint>"))
    }));
    Ok(())
}

#[tokio::test]
async fn summary_preserves_tool_commands_and_paths() -> anyhow::Result<()> {
    let backend = Arc::new(MockLlmBackend::new(
            "summary-model",
            vec![vec![
                Ok(Event::Text(TextEvent {
                    content: "Task focus: fix build\nLatest request: continue\nProgress: Read(src/lib.rs)\nErrors: Bash(cargo test) failed\nDecisions: (none)\nTool evidence: Bash(cargo test) failed\nReflections: none".into(),
                })),
                Ok(Event::Stop(StopEvent {
                    reason: "end_turn".into(),
                })),
            ]],
        ));
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-preserves-tool-evidence",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_compact_tail_tokens = 1;
        },
        backend,
    )
    .await?;
    ctx.stores.store.add_user("fix the build").await?;
    ctx.stores.store.add_assistant("checking", "", &[]).await?;

    let (compacted, _) = compact(&ctx, "manual", 0).await?;

    assert!(compacted);
    let summary = ctx.stores.compaction.current_summary()?.unwrap();
    assert!(summary.contains("Read(src/lib.rs)"));
    assert!(summary.contains("Bash(cargo test)"));
    Ok(())
}

#[tokio::test]
async fn zero_context_window_disables_auto_but_allows_manual_compaction() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-zero-window",
        |config| {
            config.max_context_tokens = 0;
            config.context_compact_tail_tokens = 4_000;
        },
        summary_backend(),
    )
    .await?;
    for index in 0..3 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(4_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}: {}", "y".repeat(4_000)), "", &[])
            .await?;
    }

    let (automatic, reason) = compact(&ctx, "auto", usize::MAX).await?;
    assert!(!automatic);
    assert_eq!(reason, "automatic compaction disabled");

    let (manual, _) = compact(&ctx, "manual", usize::MAX).await?;
    assert!(manual);
    Ok(())
}

#[tokio::test]
async fn manual_compact_refuses_latched_session() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-latched-session",
        |config| config.context_compact_tail_tokens = 1,
        summary_backend(),
    )
    .await?;
    for index in 0..3 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(6_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}: {}", "y".repeat(6_000)), "", &[])
            .await?;
    }
    let state_path = ctx.stores.store.path().with_file_name("context-state.json");
    let _ = ctx
        .stores
        .persistence_fault
        .raise(&state_path, "injected publish fault");

    let error = compact(&ctx, "manual", 10_000).await.unwrap_err();

    assert!(error.to_string().contains("persistence fault"), "{error}");
    assert!(
        !state_path.exists(),
        "a latched session must not write compaction state"
    );
    Ok(())
}

#[tokio::test]
async fn summary_projection_failure_fails_compaction() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-projection-failure",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 12_000;
            config.context_compact_tail_tokens = 16_000;
            config.context_compact_max_output_tokens = 2_048;
        },
        summary_backend(),
    )
    .await?;
    for index in 0..4 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(8_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}: {}", "y".repeat(8_000)), "", &[])
            .await?;
    }
    // Replace the derived summary file with a directory: the authoritative
    // context-state write succeeds, but the projection write cannot, and the
    // compaction must report an error instead of returning success with only
    // a dirty marker.
    let _ = std::fs::remove_file(ctx.stores.store.path().with_file_name("summary.txt"));
    std::fs::create_dir(ctx.stores.store.path().with_file_name("summary.txt"))?;

    let error = compact(&ctx, "manual", 50_000).await.unwrap_err();

    let message = format!("{error:#}").to_lowercase();
    assert!(
        message.contains("directory") || message.contains("projection"),
        "{message}"
    );
    let state = load_state(&ctx.stores.store.path().with_file_name("context-state.json"))?;
    assert!(
        state.active_start > 0,
        "authoritative state is committed before the derived projection fails"
    );
    Ok(())
}

#[tokio::test]
async fn cancelled_compaction_records_unknown_usage() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-cancelled-usage",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 12_000;
            config.context_compact_tail_tokens = 16_000;
            config.context_compact_max_output_tokens = 2_048;
        },
        Arc::new(PendingEstablishSummaryBackend),
    )
    .await?;
    for index in 0..4 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(8_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}: {}", "y".repeat(8_000)), "", &[])
            .await?;
    }
    let interrupt = ctx.interrupt.clone();
    let engine = ctx.stores.compaction.clone();
    let usage = ctx.stores.usage.clone();
    let model = ctx.config.model.clone();
    let resolver = crate::config::model_resolver(&ctx.config);
    let task = tokio::spawn(async move {
        let resolved = resolver.resolve(&model);
        engine
            .evaluate_and_compact(
                "manual",
                50_000,
                LlmModelTarget::new(&resolved.actual, resolved.alias.as_deref()),
            )
            .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    interrupt.trigger();

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("cancelled compaction must finish")
        .expect("join");
    assert!(result.is_err(), "compaction must report the interruption");

    let records = usage.all_records()?;
    let unknown = records
        .iter()
        .filter(|record| {
            record.status == crate::session::usage::UsageStatus::Unreported
                && record.kind == crate::session::usage::UsageKind::Compaction
        })
        .collect::<Vec<_>>();
    assert_eq!(
        unknown.len(),
        1,
        "cancelled compaction must leave one unknown-usage record: {records:?}"
    );
    Ok(())
}

#[tokio::test]
async fn memo_epoch_is_shared_and_bumped_by_compaction() -> anyhow::Result<()> {
    use std::sync::atomic::Ordering;

    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-memo-epoch",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 12_000;
            config.context_compact_tail_tokens = 16_000;
            config.context_compact_max_output_tokens = 2_048;
        },
        summary_backend(),
    )
    .await?;
    assert!(
        Arc::ptr_eq(&ctx.tools.memo_epoch, &ctx.stores.compaction.memo_epoch()),
        "context and compaction engine must share one memo epoch"
    );
    for index in 0..4 {
        ctx.stores
            .store
            .add_user(&format!("request {index}: {}", "x".repeat(8_000)))
            .await?;
        ctx.stores
            .store
            .add_assistant(&format!("progress {index}: {}", "y".repeat(8_000)), "", &[])
            .await?;
    }
    let before = ctx.tools.memo_epoch.load(Ordering::SeqCst);

    let (compacted, _) = compact(&ctx, "manual", 50_000).await?;

    assert!(compacted);
    assert!(
        ctx.tools.memo_epoch.load(Ordering::SeqCst) > before,
        "compaction commit must bump the shared memo epoch"
    );
    Ok(())
}

#[test]
fn cut_refuses_when_tail_user_guard_cannot_be_satisfied_without_dropping_all() {
    // Scenario A: candidate/safe boundary after the last real user
    // would leave zero real users in the tail; the cut must refuse.
    let messages = vec![
        json!({"role":"user","content":"first constraint"}),
        json!({"role":"assistant","content":[{"type":"tool_use","id":"a","name":"Read","input":{"path":"x"}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"short"}]}),
        json!({"role":"user","content":"second constraint"}),
        json!({"role":"assistant","content":[{"type":"text","text":"x".repeat(5000)},{"type":"tool_use","id":"b","name":"Read","input":{"path":"y"}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"b","content":"short"}]}),
    ];
    let cut = find_compaction_cut_point(&messages, 1000);
    assert_eq!(cut, 0, "guard cannot be met: compaction must be refused");
}

#[test]
fn cut_refuses_when_only_one_real_user_precedes_candidate() {
    // Scenario B: safe boundary (assistant) has one real user after
    // it and only one before; satisfying two tail users would reach index 0.
    let messages = vec![
        json!({"role":"user","content":"head constraint"}),
        json!({"role":"assistant","content":[{"type":"tool_use","id":"a","name":"Read","input":{"path":"x"}}]}),
        json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"short"}]}),
        json!({"role":"assistant","content":[{"type":"text","text":"y".repeat(5000)},{"type":"tool_use","id":"b","name":"Read","input":{"path":"y"}}]}),
        json!({"role":"user","content":"tail constraint"}),
    ];
    let cut = find_compaction_cut_point(&messages, 1000);
    assert_eq!(cut, 0, "guard cannot be met: compaction must be refused");
}

#[tokio::test]
async fn summary_retry_discards_partial_output() -> anyhow::Result<()> {
    let backend = Arc::new(MockLlmBackend::new(
        "summary-retry",
        vec![vec![
            Ok(Event::Text(TextEvent {
                content: "stale partial summary".into(),
            })),
            Ok(Event::Retry(crate::protocol::RetryEvent {})),
            Ok(Event::Text(TextEvent {
                content: "fresh summary answer".into(),
            })),
            Ok(Event::Stop(StopEvent {
                reason: "end_turn".into(),
            })),
        ]],
    ));
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-summary-retry",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        backend,
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;

    assert!(compact(&ctx, "manual", 0).await?.0);
    let summary = ctx.stores.compaction.read_summary().await.expect("summary");
    assert!(summary.contains("fresh summary answer"), "{summary}");
    assert!(
        !summary.contains("stale partial summary"),
        "retry must discard the aborted attempt's output: {summary}"
    );
    Ok(())
}

#[tokio::test]
async fn startup_repair_loss_cleared_only_after_successful_commit() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-repair-clear",
        |config| {
            config.context_compact_tail_tokens = 1;
        },
        summary_backend(),
    )
    .await?;
    ctx.stores.store.add_user("head constraint").await?;
    ctx.stores.store.add_assistant("ack", "", &[]).await?;
    ctx.stores
        .store
        .add_runtime_user("plain injected text")
        .await?;
    ctx.stores.store.add_user("second constraint").await?;
    ctx.stores.store.add_assistant("mid", "", &[]).await?;
    ctx.stores.store.add_user("third constraint").await?;
    ctx.stores.store.add_assistant("mid2", "", &[]).await?;
    ctx.stores.store.add_user("fourth constraint").await?;

    let state_path = ctx.stores.store.path().with_file_name("context-state.json");
    let state = CompactionState {
        active_start: 2,
        summary: "authoritative summary".into(),
        ..CompactionState::default()
    };
    crate::session::atomic_file::atomic_replace(&state_path, &serde_json::to_vec_pretty(&state)?)?;

    let engine = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::default()),
    )?;
    engine.validate_startup().await?;

    let active = ctx.stores.store.lines_from(3).await?;
    let before = engine
        .build_summary_input(&active, 5, None, true, LlmModelTarget::new("flash", None))
        .await?;
    assert!(
        serde_json::to_string(&before.messages)?.contains("plain injected text"),
        "repair loss must be present before the commit"
    );

    let (compacted, _) = engine
        .evaluate_and_compact("manual", 0, LlmModelTarget::new("flash", None))
        .await?;
    assert!(compacted, "history must be compactable after the repair");

    let new_active = ctx.stores.store.lines_from(8).await?;
    let after = engine
        .build_summary_input(
            &new_active,
            0,
            None,
            true,
            LlmModelTarget::new("flash", None),
        )
        .await?;
    assert!(
        !serde_json::to_string(&after.messages)?.contains("plain injected text"),
        "a committed summary consumed the repair loss; it must not be fed again"
    );
    Ok(())
}

/// 回归：应急摘录的收缩必须**严格变小**并在到达地板后收敛，
/// 且始终从请求原文重建（不在已省略的结果上二次裁剪）。
#[test]
fn emergency_excerpt_carries_startup_repair_loss() {
    // Boundary repair removes messages from the active window; the emergency
    // checkpoint must still carry a bounded excerpt of them.
    let loss = vec![serde_json::json!({
        "role": "user",
        "content": "message that fell behind the repaired boundary"
    })];
    let blocks = super::emergency_blocks("audit", &[], "", Some("current request"), &[], &loss);
    let rendered = blocks.render();
    assert!(rendered.contains("startup boundary repair"), "{rendered}");
    assert!(
        rendered.contains("message that fell behind the repaired boundary"),
        "{rendered}"
    );
}

#[test]
fn inbox_backed_user_messages_count_for_the_compaction_guard() {
    use crate::session::compaction_cut::{find_compaction_cut_point, is_real_user_message};

    let active = vec![
        serde_json::json!({"role":"user","content":"first request"}),
        serde_json::json!({"role":"assistant","content":"first answer"}),
        serde_json::json!({"role":"user","content":"second request"}),
        serde_json::json!({"role":"assistant","content":"second answer"}),
        serde_json::json!({
            "role":"user",
            "content":"inbox request",
            "_mink":{"input_id":"input-1","turn_id":"turn-1"}
        }),
    ];
    assert!(is_real_user_message(&active[4]));
    assert_eq!(
        super::last_real_user_text(&active),
        Some("inbox request".into())
    );
    // The guard keeps the two newest real users instead of folding everything.
    assert_eq!(find_compaction_cut_point(&active, 1), 2);
}

#[test]
fn emergency_excerpt_shrinks_strictly_and_terminates() {
    let request = format!("HEAD{}", "x".repeat(1_200));
    let request = format!("{request}TAIL-DO-NOT-DELETE");
    let mut blocks = super::emergency_blocks("audit", &[], "", Some(&request), &[], &[]);
    let mut last_len = blocks.render().len();
    let mut steps = 0usize;
    while blocks.shrink() {
        let len = blocks.render().len();
        assert!(len < last_len, "每一步都必须严格变小：{last_len} -> {len}");
        last_len = len;
        steps += 1;
        assert!(steps < 64, "收缩必须在有限步内收敛");
        // 收缩始终基于原文：尾部约束不能因为中间插入了省略标记而丢失。
        assert!(
            blocks.render().contains("TAIL-DO-NOT-DELETE"),
            "floor 之前尾部必须保留：{}",
            blocks.render()
        );
    }
    assert!(steps > 0, "长文本至少要收缩一次");
    // 已经到地板：不能再收缩（返回 false 而不是原样自旋）。
    assert!(!blocks.shrink());
}

/// 长请求的尾部约束必须在应急摘录中可见。
#[test]
fn emergency_keeps_request_tail() {
    let request = format!("HEAD{}TAIL-DO-NOT-DELETE", "x".repeat(5000));
    let blocks = super::emergency_blocks("audit", &[], "", Some(&request), &[], &[]);
    assert!(blocks.render().contains("TAIL-DO-NOT-DELETE"));
}

/// 长度与多字节边界：0/1/64/1200/5000，中文与 emoji 都保持合法 UTF-8，
/// 首尾真实目标都在；超预算时只有一个省略标记。
#[test]
fn emergency_request_excerpt_keeps_both_ends_across_lengths() {
    for length in [0usize, 1, 64, 1_200, 5_000] {
        let request = format!("HEAD-{}-TAIL-DO-NOT-DELETE", "中😀".repeat(length));
        let blocks = super::emergency_blocks("audit", &[], "", Some(&request), &[], &[]);
        let rendered = blocks.render();
        assert!(rendered.contains("HEAD-"), "length {length}: {rendered}");
        assert!(
            rendered.contains("TAIL-DO-NOT-DELETE"),
            "length {length}: {rendered}"
        );
        assert!(
            rendered.contains("[latest user request]"),
            "length {length}"
        );
        if request.len() > super::EMERGENCY_REQUEST_BUDGET_BYTES {
            assert_eq!(
                rendered.matches("bytes omitted").count(),
                1,
                "超预算时只能有一个省略标记：{rendered}"
            );
            assert!(
                rendered.contains("bytes omitted…]"),
                "初始截断标记必须闭合：{rendered}"
            );
        }
    }
}

/// 应急提交后的投影保留长请求首尾，完整原文仍只追加地留在历史里。
#[tokio::test]
async fn emergency_checkpoint_keeps_long_request_ends_in_projection() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "emergency-request-ends",
        |cfg| {
            cfg.max_context_tokens = 200_000;
            cfg.context_reserve_tokens = 8_000;
            cfg.llm_recovery.request_max_retries = 0;
        },
        summary_backend(),
    )
    .await?;
    let request = format!("HEAD-MARKER{}TAIL-DO-NOT-DELETE", "x".repeat(20_000));
    ctx.stores.store.add_user(&request).await?;
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let committed = ctx
        .stores
        .compaction
        .commit_emergency_checkpoint(
            "audit_request_ends",
            &EmergencyCheckpointContext {
                main_request: shape,
                target_limit: None,
                current_user_input: Some(&request),
                todo: None,
                artifact_refs: Vec::new(),
                deadline: None,
            },
        )
        .await?;
    assert!(committed, "应急 checkpoint 必须提交");

    let projection = serde_json::to_string(&ctx.stores.compaction.active_messages().await?)?;
    assert!(projection.contains("HEAD-MARKER"), "{projection}");
    assert!(projection.contains("TAIL-DO-NOT-DELETE"), "{projection}");
    assert!(projection.contains("lossy excerpt"), "{projection}");
    assert!(
        !projection.contains(&"x".repeat(3_000)),
        "投影里的摘录不能是全文"
    );
    let history = serde_json::to_string(&ctx.stores.store.lines().await?)?;
    assert!(
        history.contains("TAIL-DO-NOT-DELETE") && history.contains(&"x".repeat(1_000)),
        "完整原文必须留在历史里"
    );
    Ok(())
}

struct MutableTestCheckpointProvider {
    marker: String,
    round: std::sync::atomic::AtomicU64,
}

impl MutableTestCheckpointProvider {
    fn new(marker: &str) -> Self {
        Self {
            marker: marker.to_string(),
            round: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl CompactionCheckpointProvider for MutableTestCheckpointProvider {
    fn render_checkpoint(&self, _max_chars: usize) -> Result<Option<CompactionCheckpoint>> {
        let _round = self.round.load(std::sync::atomic::Ordering::SeqCst);
        Ok(Some(CompactionCheckpoint {
            content: format!("Contract: {}", self.marker),
            metadata: json!({
                "internal": true,
                "checkpoint_state_kind": "contract",
            }),
        }))
    }
}

/// 未压缩时请求就是耐久历史本身：provider checkpoint 一旦插到头部，每轮都会改写 provider
/// 已经见过的前缀，命中率随之归零。
#[tokio::test]
async fn checkpoint_state_is_not_mounted_before_a_compaction() -> anyhow::Result<()> {
    let provider = Arc::new(MutableTestCheckpointProvider::new("CONTRACT-MARKER"));
    let ctx = crate::regression::test_context_for_agent_with_extensions(
        "checkpoint-no-head",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        summary_backend(),
        vec![provider],
        Vec::new(),
    )
    .await?;
    add_tool_history(&ctx).await?;

    let rows = ctx.stores.store.lines().await?;
    assert_eq!(
        ctx.stores.compaction.active_messages().await?,
        rows,
        "an uncompacted request is the durable history, with nothing mounted in front"
    );
    Ok(())
}

/// 压缩后的契约 checkpoint 挂在请求前缀里，必须逐字节稳定：只有每轮事实走尾部追加。
#[tokio::test]
async fn checkpoint_provider_is_byte_stable_across_rounds() -> anyhow::Result<()> {
    let provider = Arc::new(MutableTestCheckpointProvider::new("CONTRACT-MARKER"));
    let ctx = crate::regression::test_context_for_agent_with_extensions(
        "checkpoint-contract-stable",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        summary_backend(),
        vec![provider.clone()],
        Vec::new(),
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;

    let (compacted, detail) = compact(&ctx, "manual", 40_000).await?;
    assert!(compacted, "{detail}");
    let checkpoint = |messages: &[Value]| -> Value {
        messages
            .iter()
            .find(|message| message["_mink"]["checkpoint_state_kind"] == "contract")
            .cloned()
            .expect("the compacted window carries the contract checkpoint")
    };
    let before = checkpoint(&ctx.stores.compaction.active_messages().await?);
    let text = before["content"].as_str().unwrap_or_default();
    assert!(text.contains("CONTRACT-MARKER"), "{text}");

    // Only per-round state moves between rounds.
    provider.round.store(2, std::sync::atomic::Ordering::SeqCst);

    let after = checkpoint(&ctx.stores.compaction.active_messages().await?);
    // `_mink` is engine metadata that never reaches the provider, so the wire
    // bytes are the content (see `llm::transport::convert_messages_to_openai`).
    assert_eq!(
        after["content"], before["content"],
        "the contract checkpoint changed with per-round state"
    );
    Ok(())
}

#[tokio::test]
async fn second_compaction_summary_input_includes_checkpoint_provider() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let provider = Arc::new(MutableTestCheckpointProvider::new("CACHE-ALIGN-MARKER"));
    let ctx = crate::regression::test_context_for_agent_with_extensions(
        "checkpoint-summary-prefix-align",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        backend.clone(),
        vec![provider],
        Vec::new(),
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;
    let (first_ok, first_detail) = compact(&ctx, "manual", 40_000).await?;
    assert!(first_ok, "{first_detail}");

    // Add more turns, record the agent request that would have been sent with
    // `active_messages()` (which carries summary + contract checkpoint),
    // and compact a second time: the cache-aligned summary input must match the
    // prefix including the contract checkpoint instead of diverging at index 1.
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;
    let active = ctx.stores.compaction.active_messages().await?;
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    ctx.stores.compaction.record_agent_request(
        &resolved.actual,
        "prefix",
        10_000,
        backend.name().into(),
        "system".into(),
        arc_values(vec![]),
        Some(LlmCacheProjection {
            model: resolved.actual.clone(),
            system_prompt: arc_str("system"),
            tools: arc_values(vec![]),
            messages: arc_values(active),
        }),
    );
    let (second_ok, second_detail) = compact(&ctx, "manual", 40_000).await?;
    assert!(second_ok, "{second_detail}");

    let requests = backend.requests.lock().unwrap();
    let second_req = requests.last().expect("second summary request");
    let has_checkpoint = second_req.messages.iter().any(|msg| {
        msg["content"]
            .as_str()
            .is_some_and(|text| text.contains("CACHE-ALIGN-MARKER"))
    });
    assert!(
        has_checkpoint,
        "second compaction summary input must include the checkpoint for prefix alignment: {:?}",
        second_req.messages
    );
    assert!(
        second_req.messages.len() >= 4,
        "aligned summary request must reuse the multi-message prefix beyond just the summary: len={}",
        second_req.messages.len()
    );
    Ok(())
}

#[test]
fn legacy_compaction_state_deserializes_with_view_defaults() -> anyhow::Result<()> {
    let legacy = r#"{"active_start": 4, "summary": "legacy summary"}"#;
    let parsed: CompactionState = serde_json::from_str(legacy)?;
    assert_eq!(parsed.active_start, 4);
    assert_eq!(parsed.summary, "legacy summary");
    assert!(parsed.omitted_ranges.is_empty());
    assert_eq!(parsed.view_generation, 0);
    assert!(parsed.frozen_header.is_none());
    Ok(())
}

#[test]
fn legacy_compaction_state_with_pinned_ranges_deserializes_cleanly() -> anyhow::Result<()> {
    let legacy = r#"{
        "active_start": 3,
        "summary": "legacy summary",
        "omitted_ranges": [{"start": 4, "end": 6}],
        "pinned_ranges": [{"start": 0, "end": 2}],
        "view_generation": 5
    }"#;
    let parsed: CompactionState = serde_json::from_str(legacy)?;
    assert_eq!(parsed.active_start, 3);
    assert_eq!(parsed.summary, "legacy summary");
    assert_eq!(parsed.omitted_ranges, vec![MsgRange::new(4, 6)]);
    assert_eq!(parsed.view_generation, 5);
    assert!(parsed.frozen_header.is_none());
    Ok(())
}

#[tokio::test]
async fn single_projection_generation_persists_and_reloads() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("single-projection-gen").await?;
    let state_path = ctx.stores.store.path().with_file_name("context-state.json");
    let state = CompactionState {
        active_start: 0,
        summary: String::new(),
        omitted_ranges: Vec::new(),
        omitted_labels: Vec::new(),
        view_generation: 7,
        frozen_header: None,
    };
    crate::session::atomic_file::atomic_replace(&state_path, &serde_json::to_vec_pretty(&state)?)?;

    let engine = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::default()),
    )?;
    assert_eq!(engine.view_generation(), 7);

    let next = CompactionState {
        active_start: 0,
        summary: String::new(),
        omitted_ranges: Vec::new(),
        omitted_labels: Vec::new(),
        view_generation: 0, // commit_state must advance monotonically beyond 7
        frozen_header: None,
    };
    engine.commit_state(next, false).await?;
    assert_eq!(engine.view_generation(), 8);
    assert_eq!(load_state(&state_path)?.view_generation, 8);
    Ok(())
}

#[tokio::test]
async fn validate_startup_clips_omitted_ranges_for_zero_and_repaired_active_start()
-> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("startup-clips-omitted").await?;
    ctx.stores.store.add_user("first").await?;
    ctx.stores.store.add_assistant("reply 1", "", &[]).await?;
    ctx.stores.store.add_runtime_user("injected").await?;
    ctx.stores.store.add_assistant("reply 2", "", &[]).await?;

    let state_path = ctx.stores.store.path().with_file_name("context-state.json");

    // Case 1: active_start == 0 with overlapping and out-of-bounds ranges.
    let state_zero = CompactionState {
        active_start: 0,
        summary: String::new(),
        omitted_ranges: vec![MsgRange::new(1, 3), MsgRange::new(2, 99)],
        omitted_labels: Vec::new(),
        view_generation: 2,
        frozen_header: None,
    };
    crate::session::atomic_file::atomic_replace(
        &state_path,
        &serde_json::to_vec_pretty(&state_zero)?,
    )?;

    let engine_zero = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::default()),
    )?;
    engine_zero.validate_startup().await?;
    let repaired_zero = engine_zero.current_state()?;
    assert_eq!(repaired_zero.active_start, 0);
    assert_eq!(repaired_zero.omitted_ranges, vec![MsgRange::new(1, 4)]);

    // Case 2: legacy unsafe active_start=2 advances to 3 and clips omitted_ranges below 3.
    let state_repaired = CompactionState {
        active_start: 2,
        summary: "sum".into(),
        omitted_ranges: vec![MsgRange::new(1, 4)],
        omitted_labels: Vec::new(),
        view_generation: 5,
        frozen_header: Some(crate::session::projection::build_frozen_header(
            5,
            2,
            1,
            100,
            1000,
            &[MsgRange::new(1, 4)],
        )),
    };
    crate::session::atomic_file::atomic_replace(
        &state_path,
        &serde_json::to_vec_pretty(&state_repaired)?,
    )?;
    let engine_repaired = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::default()),
    )?;
    engine_repaired.validate_startup().await?;
    let state_after = engine_repaired.current_state()?;
    assert_eq!(state_after.active_start, 3);
    assert_eq!(state_after.omitted_ranges, vec![MsgRange::new(3, 4)]);
    assert!(
        state_after
            .frozen_header
            .as_ref()
            .is_some_and(|h| h.rendered.contains("from=msg-3")),
        "{:?}",
        state_after.frozen_header
    );
    Ok(())
}

#[tokio::test]
async fn active_messages_mounts_plan_and_provider_checkpoints_when_omitted_at_zero()
-> anyhow::Result<()> {
    let provider = Arc::new(MutableTestCheckpointProvider::new("GOAL-AT-ZERO"));
    let ctx = crate::regression::test_context_for_agent_with_extensions(
        "active-messages-omitted-checkpoints",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
        },
        summary_backend(),
        vec![provider],
        Vec::new(),
    )
    .await?;

    let plan_path = ctx.stores.store.path().with_file_name("plan.md");
    std::fs::write(&plan_path, "Step 1: verify projection\n")?;

    ctx.stores.store.add_user("start task").await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "p0",
                "name": "PlanDraft",
                "input": {"content": "Step 1: verify projection\n"}
            }]
        }))
        .await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "p0",
                "content": "Plan draft saved.",
                "_mink": {
                    "tool_name": "PlanDraft",
                    "status": {"state": "succeeded"},
                    "presentation": {
                        "kind": "plan",
                        "data": {"transition": "draft_saved", "content": "Step 1: verify projection\n"}
                    }
                }
            }]
        }))
        .await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "p1", "name": "PlanConfirm", "input": {}}]
        }))
        .await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "p1",
                "content": "Plan confirmed",
                "_mink": {
                    "tool_name": "PlanConfirm",
                    "status": {"state": "succeeded"},
                    "presentation": {
                        "kind": "plan",
                        "data": {"transition": "confirmed", "content": "Step 1: verify projection\n"}
                    }
                }
            }]
        }))
        .await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "user",
            "internal": true,
            "content": "<plan-transition state=\"confirmed\">\nThe latest successful PlanDraft is now authoritative.\n</plan-transition>",
            "_mink": {"plan_transaction_id": "tx-1"}
        }))
        .await?;
    ctx.stores
        .store
        .add_assistant("working on step 1", "", &[])
        .await?;

    // Baseline: active_start=0 and no omitted ranges -> no dynamic checkpoints mounted.
    let visible_body_copies = |messages: &[Value]| -> usize {
        messages
            .iter()
            .map(|message| match &message["content"] {
                Value::String(text) => text.matches("Step 1: verify projection").count(),
                Value::Array(blocks) => blocks
                    .iter()
                    .map(|block| {
                        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                            block["input"]["content"]
                                .as_str()
                                .map_or(0, |text| text.matches("Step 1: verify projection").count())
                        } else {
                            0
                        }
                    })
                    .sum(),
                _ => 0,
            })
            .sum()
    };
    let baseline = ctx.stores.compaction.active_messages().await?;
    assert!(!baseline.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|t| t.contains("<active-plan-checkpoint>") || t.contains("GOAL-AT-ZERO"))
    }));

    // Omitting a non-plan message (msg #6) mounts provider checkpoints but does NOT duplicate plan.
    ctx.stores
        .compaction
        .commit_state(
            CompactionState {
                active_start: 0,
                summary: String::new(),
                omitted_ranges: vec![MsgRange::new(6, 7)],
                omitted_labels: Vec::new(),
                view_generation: 1,
                frozen_header: None,
            },
            false,
        )
        .await?;
    let non_plan_omitted = ctx.stores.compaction.active_messages().await?;
    assert!(non_plan_omitted.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|t| t.contains("GOAL-AT-ZERO"))
    }));
    assert!(!non_plan_omitted.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|t| t.contains("<active-plan-checkpoint>"))
    }));
    assert_eq!(
        visible_body_copies(&non_plan_omitted),
        1,
        "visible PlanDraft body is the only copy while no checkpoint is mounted"
    );

    // Omitting the plan body span (msgs #1..#5) mounts <active-plan-checkpoint> too.
    ctx.stores
        .compaction
        .commit_state(
            CompactionState {
                active_start: 0,
                summary: String::new(),
                omitted_ranges: vec![MsgRange::new(1, 5)],
                omitted_labels: Vec::new(),
                view_generation: 2,
                frozen_header: None,
            },
            false,
        )
        .await?;
    let plan_omitted = ctx.stores.compaction.active_messages().await?;
    assert_eq!(
        plan_omitted
            .iter()
            .filter(|m| {
                m["content"]
                    .as_str()
                    .is_some_and(|t| t.contains("<active-plan-checkpoint>"))
            })
            .count(),
        1,
        "exactly one authoritative plan checkpoint is mounted"
    );
    assert!(plan_omitted.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|t| t.contains("<active-plan-checkpoint>"))
    }));
    assert!(plan_omitted.iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|t| t.contains("GOAL-AT-ZERO"))
    }));
    assert_eq!(
        visible_body_copies(&plan_omitted),
        1,
        "the folded PlanDraft body must be replaced, not duplicated, by the checkpoint"
    );
    Ok(())
}

#[tokio::test]
async fn compaction_clips_omitted_ranges_and_emergency_clears_view_state() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compact-clips-and-emergency-clears",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_tail_tokens = 1;
        },
        summary_backend(),
    )
    .await?;
    add_tool_history(&ctx).await?;
    add_follow_up_turn(&ctx).await?;
    add_follow_up_turn(&ctx).await?;

    let total = ctx.stores.store.lines().await?.len();
    assert!(total >= 7);

    // Seed an omitted range covering early messages [1..3) and a tail-adjacent range [total-1..total).
    ctx.stores
        .compaction
        .commit_state(
            CompactionState {
                active_start: 0,
                summary: String::new(),
                omitted_ranges: vec![MsgRange::new(1, 3), MsgRange::new(total - 1, total)],
                omitted_labels: Vec::new(),
                view_generation: 1,
                frozen_header: None,
            },
            false,
        )
        .await?;

    let (compacted, detail) = compact(&ctx, "manual", 40_000).await?;
    assert!(compacted, "{detail}");
    let after_compact = ctx.stores.compaction.current_state()?;
    assert!(after_compact.active_start >= 3);
    assert_eq!(
        after_compact.omitted_ranges,
        vec![MsgRange::new(total - 1, total)]
    );

    // Emergency checkpoint clears omitted_ranges and frozen_header.
    let active = ctx.stores.compaction.active_messages().await?;
    let committed = ctx
        .stores
        .compaction
        .commit_emergency_checkpoint(
            "test_emergency",
            &EmergencyCheckpointContext {
                main_request: MainRequestShape {
                    system_prompt: "sys",
                    tools: &[],
                    openai_tools: None,
                },
                target_limit: None,
                current_user_input: Some("continue"),
                todo: None,
                artifact_refs: Vec::new(),
                deadline: None,
            },
        )
        .await?;
    assert!(committed, "emergency checkpoint should commit: {active:?}");
    let after_emergency = ctx.stores.compaction.current_state()?;
    assert!(after_emergency.omitted_ranges.is_empty());
    assert!(after_emergency.frozen_header.is_none());
    Ok(())
}

#[tokio::test]
async fn candidate_acceptance_uses_projected_view_with_omitted_ranges_and_frozen_header()
-> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "candidate-acceptance-projected-view",
        |config| {
            config.max_context_tokens = 2_500;
            config.context_reserve_tokens = 500; // input_limit = 2000
            config.context_compact_tail_tokens = 1;
        },
        summary_backend(),
    )
    .await?;

    // Early turn (will be compacted away before index 2)
    ctx.stores.store.add_user(&"early ".repeat(80)).await?;
    ctx.stores
        .store
        .add_assistant(&"early reply ".repeat(80), "", &[])
        .await?;
    // Two recent user turns so COMPACTION_MIN_TAIL_USER_MESSAGES=2 forces cut=2,
    // keeping messages [2..8) in `kept`, including a huge tool exchange at [3..5).
    ctx.stores.store.add_user("recent user 1").await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "big_1", "name": "Bash", "input": {"command": "cat big"}}]
        }))
        .await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "big_1",
                "content": "BIG_PAYLOAD ".repeat(600),
                "_mink": {"tool_name": "Bash"}
            }]
        }))
        .await?;
    ctx.stores
        .store
        .add_assistant("summarized finding", "", &[])
        .await?;
    ctx.stores.store.add_user("recent user 2").await?;
    ctx.stores.store.add_assistant("ack", "", &[]).await?;

    let omitted = vec![MsgRange::new(3, 5)];
    let header = crate::session::projection::build_frozen_header(1, 0, 7, 600, 2_000, &omitted);
    ctx.stores
        .compaction
        .commit_state(
            CompactionState {
                active_start: 0,
                summary: String::new(),
                omitted_ranges: omitted.clone(),
                omitted_labels: Vec::new(),
                view_generation: 1,
                frozen_header: Some(header),
            },
            false,
        )
        .await?;

    let shape = MainRequestShape {
        system_prompt: "sys",
        tools: &[],
        openai_tools: None,
    };
    let raw_all = ctx.stores.store.lines().await?;
    let raw_kept_tokens = estimate_candidate_tokens(shape, &raw_all[2..], None)?;
    assert!(
        raw_kept_tokens > 2_000,
        "raw unfolded kept must exceed input_limit=2000 so unprojected acceptance would fail (got {raw_kept_tokens})"
    );

    let before_projected = ctx.stores.compaction.active_messages().await?;
    let before_tokens = estimate_candidate_tokens(shape, &before_projected, None)?;
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let (compacted, detail) = ctx
        .stores
        .compaction
        .evaluate_and_compact_with_prefix_bounded(
            "manual",
            before_tokens,
            LlmModelTarget::new(&resolved.actual, resolved.alias.as_deref()),
            None,
            None,
            None,
            Some(shape),
            None,
            None,
        )
        .await?;
    assert!(compacted, "{detail}");

    let after_state = ctx.stores.compaction.current_state()?;
    assert_eq!(after_state.active_start, 2);
    assert_eq!(after_state.omitted_ranges, omitted);
    assert!(after_state.frozen_header.is_some());

    let after_projected = ctx.stores.compaction.active_messages().await?;
    let after_tokens = estimate_candidate_tokens(shape, &after_projected, None)?;
    assert!(
        after_tokens <= 2_000,
        "post-commit active_messages must match candidate budget <= 2000, got {after_tokens}"
    );
    Ok(())
}

#[tokio::test]
async fn validate_startup_repairs_broken_tool_pair_in_omitted_ranges() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("startup-repairs-broken-closure").await?;
    ctx.stores.store.add_user("start").await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "call_split", "name": "Read", "input": {"path": "a.rs"}}]
        }))
        .await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_split",
                "content": "file body",
                "_mink": {"tool_name": "Read"}
            }]
        }))
        .await?;
    ctx.stores.store.add_assistant("done", "", &[]).await?;

    // Persist an invalid omitted_range [1..2) that drops the tool_use while keeping its tool_result.
    let state_path = ctx.stores.store.path().with_file_name("context-state.json");
    let broken = CompactionState {
        active_start: 0,
        summary: String::new(),
        omitted_ranges: vec![MsgRange::new(1, 2)],
        omitted_labels: Vec::new(),
        view_generation: 3,
        frozen_header: None,
    };
    crate::session::atomic_file::atomic_replace(&state_path, &serde_json::to_vec_pretty(&broken)?)?;

    let engine = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::default()),
    )?;
    engine.validate_startup().await?;

    let repaired = engine.current_state()?;
    let raw = ctx.stores.store.lines().await?;
    crate::session::projection::validate_protocol_closure(&raw, 0, &repaired.omitted_ranges)?;
    assert!(repaired.omitted_ranges.is_empty());

    let active = engine.active_messages().await?;
    assert_eq!(active.len(), 4);
    Ok(())
}

#[tokio::test]
async fn summary_input_preserves_cache_alignment_and_folded_markers_with_omitted_ranges()
-> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "summary-projection-cache-aligned",
        |config| {
            config.max_context_tokens = 64_000;
            config.context_reserve_tokens = 8_000;
            config.context_compact_input_reduction = true;
        },
        backend.clone(),
    )
    .await?;

    let huge_omitted_output = "secret-intermediate-read-body ".repeat(40);
    ctx.stores.store.add_user("start task").await?;
    ctx.stores
        .store
        .add_assistant("planning step", "", &[])
        .await?;
    ctx.stores
        .store
        .add_assistant(
            "",
            "",
            &[crate::sse::toolcall::build_tool_call_event(
                "Read",
                "call_omit_1",
                &json!({"path": "a.txt"}).to_string(),
            )?],
        )
        .await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_omit_1",
                "content": huge_omitted_output,
                "_mink": {"tool_name": "Read"}
            }]
        }))
        .await?;
    ctx.stores.store.add_user("latest request").await?;

    let system = "stable agent system".to_string();
    let tools = vec![json!({"name": "Read", "description": "read"})];
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let shape = MainRequestShape {
        system_prompt: &system,
        tools: &tools,
        openai_tools: None,
    };
    let active_before = ctx.stores.compaction.active_messages().await?;
    let before_tokens = estimate_candidate_tokens(shape, &active_before, None)?;

    let commit = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(2, 4)],
            &[],
            &[],
            4,
            5,
            before_tokens,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(commit.committed, "{}", commit.detail);

    let raw_active = ctx.stores.store.lines().await?;
    // 1. Without a recent agent request, fallback uses projected slice (omission marker, not huge body).
    let fallback_input = ctx
        .stores
        .compaction
        .build_summary_input(
            &raw_active,
            4,
            None,
            false,
            LlmModelTarget::new(&resolved.actual, resolved.alias.as_deref()),
        )
        .await?;
    assert_eq!(fallback_input.meta.input_mode, "reduced");
    assert_eq!(fallback_input.meta.reduced_suffix_messages, 3); // u0, a1, marker([2..4))
    let fallback_json = serde_json::to_string(&fallback_input.messages)?;
    assert!(
        fallback_json.contains("omitted T1.2 | msgs [#2,#4)"),
        "{fallback_json}"
    );
    assert!(
        !fallback_json.contains("secret-intermediate-read-body"),
        "{fallback_json}"
    );

    // 2. With a recorded recent agent request at the matching view_generation, summary aligns verbatim.
    let active_view = ctx.stores.compaction.active_messages().await?;
    assert_eq!(active_view.len(), 5); // frozen_header, u0, a1, marker([2..4)), latest user
    ctx.stores.compaction.record_agent_request(
        &resolved.actual,
        &prefix_fingerprint(&system, &tools),
        1_000,
        backend.name().into(),
        Arc::from(system.clone()),
        arc_values(tools.clone()),
        Some(LlmCacheProjection {
            model: resolved.actual.clone(),
            system_prompt: arc_str(&system),
            tools: arc_values(tools.clone()),
            messages: Arc::new(active_view.clone()),
        }),
    );

    let aligned_input = ctx
        .stores
        .compaction
        .build_summary_input(
            &raw_active,
            4,
            None,
            false,
            LlmModelTarget::new(&resolved.actual, resolved.alias.as_deref()),
        )
        .await?;
    assert_eq!(aligned_input.meta.input_mode, "cache_aligned");
    assert_eq!(aligned_input.meta.aligned_messages, 4); // frozen_header + u0 + a1 + marker([2..4))
    assert_eq!(aligned_input.meta.reduced_suffix_messages, 0);
    assert_eq!(&aligned_input.messages[..4], &active_view[..4]);
    assert_eq!(
        aligned_input.messages.last().unwrap()["content"],
        COMPACTION_INSTRUCTION
    );
    Ok(())
}

#[tokio::test]
async fn summary_input_numbers_tombstones_like_active_messages_on_a_resumed_tail()
-> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent("summary-index-resumed").await?;
    // Legacy rows carry no `_mink` addressing metadata: this is what a session
    // written before turn stamping looks like when it is resumed mid-way.
    let mut body = String::new();
    for (role, text) in [
        ("user", "u0"),
        ("assistant", "a0"),
        ("user", "u1"),
        ("assistant", "a1"),
        ("user", "u2"),
        ("assistant", "a2"),
        ("user", "u3"),
    ] {
        body.push_str(&serde_json::to_string(
            &json!({"role": role, "content": text}),
        )?);
        body.push('\n');
    }
    std::fs::write(ctx.stores.store.path(), body)?;

    // Resume with the cut at #4 and one folded step at #5.
    let state_path = ctx.stores.store.path().with_file_name("context-state.json");
    let state = CompactionState {
        active_start: 4,
        summary: String::new(),
        omitted_ranges: vec![MsgRange::new(5, 6)],
        omitted_labels: Vec::new(),
        view_generation: 2,
        frozen_header: None,
    };
    crate::session::atomic_file::atomic_replace(&state_path, &serde_json::to_vec_pretty(&state)?)?;

    let engine = CompactionEngine::new(
        ctx.stores.store.clone(),
        ctx.stores.store.path().with_file_name("summary.txt"),
        ctx.config.base_url.clone(),
        &ctx.config,
        ctx.stores.stats.clone(),
        ctx.stores.usage.clone(),
        ctx.config.session_id.clone(),
        ctx.io.display.clone(),
        ctx.cancel.clone(),
        ctx.interrupt.clone(),
        summary_backend(),
        None,
        Arc::new(crate::tools::rim_hooks::SessionEventSinkRegistry::default()),
    )?;
    engine.validate_startup().await?;

    // `#5` is `T3.1` in the global addressing the tombstone must use.
    let view = engine.active_messages().await?;
    let view_json = serde_json::to_string(&view)?;
    assert!(
        view_json.contains("omitted T3.1 | msgs [#5,#6)"),
        "{view_json}"
    );

    let active = ctx.stores.store.lines_from(4).await?;
    let input = engine
        .build_summary_input(
            &active,
            active.len(),
            None,
            false,
            LlmModelTarget::new("flash", None),
        )
        .await?;
    let input_json = serde_json::to_string(&input.messages)?;
    // Renumbering the tombstone from `T0`/`T1` would mismatch the active view at
    // the very first marker and break KV-cache prefix reuse for every summary.
    assert!(
        input_json.contains("omitted T3.1 | msgs [#5,#6)"),
        "{input_json}"
    );
    assert!(!input_json.contains("omitted T1.1"), "{input_json}");
    Ok(())
}

#[tokio::test]
async fn commit_projection_proposal_never_resurrects_previously_committed_omissions()
-> anyhow::Result<()> {
    let ctx =
        crate::regression::test_context_for_agent_with_config("projection-monotonicity", |cfg| {
            cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            cfg.max_context_tokens = 200_000;
            cfg.context_reserve_tokens = 8_000;
        })
        .await?;
    ctx.stores.store.add_user("initial goal").await?;
    ctx.stores
        .store
        .add_assistant(&format!("step 0 {}", "z".repeat(2_000)), "", &[])
        .await?;
    ctx.stores
        .store
        .add_assistant(
            "",
            "",
            &[crate::sse::toolcall::build_tool_call_event(
                "Read",
                "call_1",
                &json!({"path": "a.txt"}).to_string(),
            )?],
        )
        .await?;
    ctx.stores
        .store
        .append_runtime_message(json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_1",
                "content": "a".repeat(2_000),
                "_mink": {"tool_name": "Read"}
            }]
        }))
        .await?;
    ctx.stores.store.add_user("latest").await?;

    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let initial_state = ctx.stores.compaction.current_state()?;
    let before =
        estimate_candidate_tokens(shape, &ctx.stores.compaction.active_messages().await?, None)?;
    let first = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Auto,
            &[MsgRange::new(2, 4)],
            &[],
            &[],
            4,
            5,
            before,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(first.committed, "{}", first.detail);
    assert_eq!(first.omitted_ranges, vec![MsgRange::new(2, 4)]);
    let first_state = ctx.stores.compaction.current_state()?;
    assert_eq!(
        first_state.view_generation,
        initial_state.view_generation + 1
    );
    assert_eq!(
        first_state
            .frozen_header
            .as_ref()
            .expect("committed projection must freeze a header")
            .generation,
        first_state.view_generation
    );

    // Simulate a later proposal whose protected_tail_start overlaps the already
    // committed [2, 4) interval (e.g., protected_tail_start = 3).
    // Empty/overlapping-only proposals must stay no-op without truncating [2, 4).
    let noop = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(2, 4)],
            &[],
            &[],
            3,
            5,
            first.after_tokens,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(!noop.committed, "{}", noop.detail);
    assert_eq!(
        ctx.stores.compaction.current_state()?.omitted_ranges,
        vec![MsgRange::new(2, 4)]
    );

    // Even if a later caller passes `protected_tail_start = 3` (overlapping
    // the already-committed `[2, 4)` span) while proposing an earlier `[1, 2)`
    // span, `[2, 4)` must remain omitted without resurrecting message #3.
    let active_mid = ctx.stores.compaction.active_messages().await?;
    let before_mid = estimate_candidate_tokens(shape, &active_mid, None)?;
    let second = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(1, 2)],
            &[],
            &[],
            3,
            5,
            before_mid,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(second.committed, "{}", second.detail);
    assert_eq!(second.omitted_ranges, vec![MsgRange::new(1, 4)]);
    let second_state = ctx.stores.compaction.current_state()?;
    assert_eq!(
        second_state.view_generation,
        first_state.view_generation + 1
    );
    assert_eq!(
        second_state
            .frozen_header
            .as_ref()
            .expect("second committed projection must freeze a header")
            .generation,
        second_state.view_generation
    );
    Ok(())
}

#[tokio::test]
async fn compaction_clears_frozen_header_when_all_omissions_are_folded() -> anyhow::Result<()> {
    let backend = Arc::new(CapturingSummaryBackend::default());
    let ctx = crate::regression::test_context_for_agent_with_config_and_backend(
        "compaction-clears-empty-header",
        |cfg| {
            cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            cfg.max_context_tokens = 200_000;
            cfg.context_reserve_tokens = 8_000;
            cfg.context_compact_tail_tokens = 1;
        },
        backend,
    )
    .await?;
    ctx.stores
        .store
        .add_user(&format!("u0 {}", "x".repeat(3_000)))
        .await?;
    ctx.stores
        .store
        .add_assistant(&format!("a1 {}", "y".repeat(3_000)), "", &[])
        .await?;
    ctx.stores.store.add_user("u2").await?;
    ctx.stores.store.add_assistant("a3", "", &[]).await?;
    ctx.stores.store.add_user("u4").await?;
    ctx.stores.store.add_assistant("a5", "", &[]).await?;

    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let active_before = ctx.stores.compaction.active_messages().await?;
    let before_tokens = estimate_candidate_tokens(shape, &active_before, None)?;

    let commit = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(1, 2)],
            &[],
            &[],
            2,
            6,
            before_tokens,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(commit.committed, "{}", commit.detail);
    assert!(
        ctx.stores
            .compaction
            .current_state()?
            .frozen_header
            .is_some()
    );

    let active_after = ctx.stores.compaction.active_messages().await?;
    let tokens_after = estimate_candidate_tokens(shape, &active_after, None)?;
    let (compacted, detail) = ctx
        .stores
        .compaction
        .evaluate_and_compact_with_prefix_bounded(
            "preflight",
            tokens_after,
            LlmModelTarget::new(&resolved.actual, resolved.alias.as_deref()),
            None,
            None,
            Some(1),
            Some(shape),
            None,
            None,
        )
        .await?;
    assert!(compacted, "{detail}");
    let state_after = ctx.stores.compaction.current_state()?;
    assert!(state_after.active_start >= 2);
    assert!(state_after.omitted_ranges.is_empty());
    assert!(
        state_after.frozen_header.is_none(),
        "empty omitted/pinned ranges must clear frozen_header"
    );
    Ok(())
}

#[test]
fn align_cut_outside_omitted_returns_zero_when_no_safe_cut_exists() {
    let active = vec![
        json!({"role": "user", "content": "first user"}),
        json!({
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"path": "a"}}]
        }),
        json!({
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "ok"}]
        }),
        json!({"role": "assistant", "content": "done step"}),
        json!({"role": "user", "content": "second user"}),
    ];

    // Cut 2 falls strictly inside [0, 4). No earlier safe start exists; after [0, 4),
    // only 1 user message remains (< COMPACTION_MIN_TAIL_USER_MESSAGES = 2).
    assert_eq!(
        align_cut_outside_omitted(&active, 0, &[MsgRange::new(0, 4)], 2, true),
        0,
        "strict mode must return 0 rather than cutting inside omitted range"
    );
    assert_eq!(
        align_cut_outside_omitted(&active, 0, &[MsgRange::new(0, 4)], 2, false),
        4,
        "degraded mode may jump after the omitted span"
    );
    assert_eq!(
        align_cut_outside_omitted(&active, 0, &[MsgRange::new(0, 5)], 2, false),
        0,
        "when entire window is covered, even degraded mode returns 0"
    );
}

#[tokio::test]
async fn commit_projection_proposal_supports_labels_and_full_restore_clears_header()
-> anyhow::Result<()> {
    let ctx =
        crate::regression::test_context_for_agent_with_config("projection-restore-clears", |cfg| {
            cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            cfg.max_context_tokens = 200_000;
            cfg.context_reserve_tokens = 8_000;
        })
        .await?;
    ctx.stores
        .store
        .add_user(&format!("turn 1 goal {}", "u".repeat(1_500)))
        .await?;
    ctx.stores
        .store
        .add_assistant(&format!("turn 1 answer {}", "a".repeat(1_500)), "", &[])
        .await?;
    ctx.stores.store.add_user("turn 2 active").await?;

    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let before =
        estimate_candidate_tokens(shape, &ctx.stores.compaction.active_messages().await?, None)?;

    // Whole-turn omission (including T1.0 real user message) with a semantic label.
    let omit_commit = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(0, 2)],
            &[],
            &[OmittedLabel {
                range: MsgRange::new(0, 2),
                label: "completed T1 exploration".into(),
            }],
            2,
            3,
            before,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(omit_commit.committed, "{}", omit_commit.detail);
    let mid_state = ctx.stores.compaction.current_state()?;
    assert_eq!(mid_state.omitted_ranges, vec![MsgRange::new(0, 2)]);
    assert_eq!(mid_state.omitted_labels.len(), 1);
    assert!(mid_state.frozen_header.is_some());
    let mid_view = serde_json::to_string(&ctx.stores.compaction.active_messages().await?)?;
    assert!(mid_view.contains("completed T1 exploration"), "{mid_view}");
    assert!(mid_view.contains("T1"), "{mid_view}");

    // Restore the omitted span verbatim: omitted_ranges, omitted_labels, and
    // frozen_header must all clear cleanly.
    let restore_commit = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[],
            &[MsgRange::new(0, 2)],
            &[],
            2,
            3,
            omit_commit.after_tokens,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(restore_commit.committed, "{}", restore_commit.detail);
    let restored_state = ctx.stores.compaction.current_state()?;
    assert!(restored_state.omitted_ranges.is_empty());
    assert!(restored_state.omitted_labels.is_empty());
    assert!(
        restored_state.frozen_header.is_none(),
        "restoring all omissions must clear frozen_header"
    );
    let restored_view = serde_json::to_string(&ctx.stores.compaction.active_messages().await?)?;
    assert!(restored_view.contains("turn 1 goal"), "{restored_view}");
    assert!(
        !restored_view.contains("<projected-window"),
        "{restored_view}"
    );
    Ok(())
}

#[tokio::test]
async fn auto_threshold_projection_never_restores_folded_history() -> anyhow::Result<()> {
    let ctx = crate::regression::test_context_for_agent_with_config(
        "projection-auto-no-restore",
        |cfg| {
            cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            cfg.max_context_tokens = 200_000;
            cfg.context_reserve_tokens = 8_000;
        },
    )
    .await?;
    for (role, body) in [
        ("user", format!("turn 1 goal {}", "u".repeat(1_500))),
        ("assistant", format!("turn 1 answer {}", "a".repeat(1_500))),
        ("user", format!("turn 2 goal {}", "u".repeat(1_500))),
        ("assistant", format!("turn 2 answer {}", "a".repeat(1_500))),
        ("user", "turn 3 active".to_string()),
    ] {
        if role == "user" {
            ctx.stores.store.add_user(&body).await?;
        } else {
            ctx.stores.store.add_assistant(&body, "", &[]).await?;
        }
    }

    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let before =
        estimate_candidate_tokens(shape, &ctx.stores.compaction.active_messages().await?, None)?;

    // Fold turn 1 on an explicit request.
    let first = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(0, 2)],
            &[],
            &[],
            4,
            5,
            before,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(first.committed, "{}", first.detail);
    assert_eq!(
        ctx.stores.compaction.current_state()?.omitted_ranges,
        vec![MsgRange::new(0, 2)]
    );

    // An automatic pass that also asks to restore turn 1 must only shrink: the
    // restore is dropped even though the accompanying omit leaves room for it.
    let auto = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Auto,
            &[MsgRange::new(2, 4)],
            &[MsgRange::new(0, 2)],
            &[],
            4,
            5,
            first.after_tokens,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(auto.committed, "{}", auto.detail);
    let state = ctx.stores.compaction.current_state()?;
    // Both turns stay folded (adjacent spans merge into one range); had the
    // restore been applied only [2,4) would remain.
    assert_eq!(state.omitted_ranges, vec![MsgRange::new(0, 4)]);
    Ok(())
}

#[tokio::test]
async fn projection_rejects_small_savings_without_publishing() -> anyhow::Result<()> {
    let ctx =
        crate::regression::test_context_for_agent_with_config("projection-small-savings", |cfg| {
            cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
        })
        .await?;
    ctx.stores.store.add_user("old").await?;
    ctx.stores
        .store
        .add_assistant(&"phase ".repeat(1000), "", &[])
        .await?;
    ctx.stores.store.add_user(&"active ".repeat(5000)).await?;
    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let c = &ctx.stores.compaction;
    let active = c.active_messages().await?;
    let before = estimate_candidate_tokens(shape, &active, None)?;
    let state = c.current_state()?;
    let result = c
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(0, 2)],
            &[],
            &[],
            2,
            3,
            before,
            shape,
            None,
            &ctx.config.model,
        )
        .await?;
    assert!(result.after_tokens < before);
    assert!(!result.committed);
    assert!(result.detail.contains("30%") && result.detail.contains("do not retry"));
    assert_eq!(state.view_generation, c.current_state()?.view_generation);
    assert_eq!(active, c.active_messages().await?);
    Ok(())
}

#[tokio::test]
async fn projection_restore_exemption_requires_a_real_restore_in_the_final_omitted_set()
-> anyhow::Result<()> {
    let ctx =
        crate::regression::test_context_for_agent_with_config("projection-restore-gate", |cfg| {
            cfg.context_strategy = crate::config::ContextStrategy::ForkCurator;
            cfg.max_context_tokens = 200_000;
            cfg.context_reserve_tokens = 8_000;
        })
        .await?;
    for (role, body) in [
        ("user", format!("turn 1 goal {}", "u".repeat(1_500))),
        ("assistant", format!("turn 1 answer {}", "a".repeat(1_500))),
        ("assistant", "turn 1 step note".to_string()),
        ("user", "turn 2 active".to_string()),
        ("assistant", "working".to_string()),
    ] {
        if role == "user" {
            ctx.stores.store.add_user(&body).await?;
        } else {
            ctx.stores.store.add_assistant(&body, "", &[]).await?;
        }
    }

    let shape = MainRequestShape {
        system_prompt: "",
        tools: &[],
        openai_tools: None,
    };
    let resolved = crate::config::model_resolver(&ctx.config).resolve(&ctx.config.model);
    let before =
        estimate_candidate_tokens(shape, &ctx.stores.compaction.active_messages().await?, None)?;
    let first = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(0, 2)],
            &[],
            &[],
            5,
            5,
            before,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(first.committed, "{}", first.detail);
    assert_eq!(first.omitted_ranges, vec![MsgRange::new(0, 2)]);

    // Restoring `T1` and folding it again in the same proposal restores nothing.
    // `before_tokens = 1` stands for a view that cannot shrink any further: the
    // restore exemption must not be borrowed here to wave through a trim.
    let reomit = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(0, 3)],
            &[MsgRange::new(0, 2)],
            &[],
            5,
            5,
            1,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(!reomit.committed, "{}", reomit.detail);
    assert!(
        reomit.detail.contains("insufficient token reduction"),
        "{}",
        reomit.detail
    );
    assert_eq!(
        ctx.stores.compaction.current_state()?.omitted_ranges,
        vec![MsgRange::new(0, 2)]
    );

    // A genuine restore still keeps the exemption: the model is allowed to grow
    // the window back as long as the request fits the input limit.
    let restored = ctx
        .stores
        .compaction
        .commit_projection_proposal(
            ProjectionGate::Model,
            &[MsgRange::new(2, 3)],
            &[MsgRange::new(0, 2)],
            &[],
            5,
            5,
            1,
            shape,
            None,
            &resolved.actual,
        )
        .await?;
    assert!(restored.committed, "{}", restored.detail);
    assert_eq!(restored.omitted_ranges, vec![MsgRange::new(2, 3)]);
    Ok(())
}

#[test]
fn projection_gate_checks_exact_percentages_and_only_partial_omissions() {
    for (gate, after) in [
        (ProjectionGate::Auto, 9000),
        (ProjectionGate::Model, 7000),
        (ProjectionGate::PartialModel, 5000),
    ] {
        for preflight in [false, true] {
            assert!(gate.rejection(10000, after, preflight).is_none());
            assert!(gate.rejection(10000, after + 1, preflight).is_some());
            assert!(
                gate.rejection(usize::MAX, usize::MAX - 1, preflight)
                    .is_some()
            );
            assert!(gate.rejection(0, 0, preflight).is_some());
        }
    }
    assert_eq!(
        ProjectionGate::for_proposal("auto_threshold", true),
        ProjectionGate::Auto
    );
    assert_eq!(
        ProjectionGate::for_proposal("model_tool", true),
        ProjectionGate::PartialModel
    );
    assert_eq!(
        ProjectionGate::for_proposal("model_tool", false),
        ProjectionGate::Model
    );
}

#[test]
fn cut_preserves_closure_rejects_cutting_into_open_tool_exchange() {
    let active = vec![
        json!({"role": "assistant", "content": [{"type": "tool_use", "id": "c1", "name": "Read", "input": {"path": "a"}}]}),
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "c1", "content": "ok"}]}),
        json!({"role": "user", "content": "next"}),
    ];
    assert!(!super::cut_preserves_closure(&active, 0, &[], 1));
    assert!(super::cut_preserves_closure(&active, 0, &[], 2));
}
