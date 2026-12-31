# 扩展契约

> 适用版本：`mink-core` `1.0.0-rc.2` · `mink-rim` `0.4.0` · `mink-mcp` `0.4.1` · `mink-trace` `0.1.3`

面向高级嵌入式宿主，本页定义 `mink-core` 的事件交付契约、自定义 LLM Backend、嵌入式只读 VFS、运行期策略接缝，以及官方外环扩展 crate 的接入边界。

## 事件接口与交付语义

`mink-core` 仅公开 `AgentEventStream`（turn 级可靠流）与 `EventSink`（遥测 observer）。工具结果事件直接携带 `tool_name`、`tool_use_id`、`ToolStatus`、`ToolFailureKind`、presentation 与 artifact 元数据，实时流与历史重放共用同一套 reducer。

- **可靠流（`AgentEventStream`）**：宿主须持续消费 `recv()` 至终态或直接调用 `outcome()`（内部主动排空，避免死锁）。`Text`/`Thinking` 进度在生产者侧受 1 MiB pending 预算约束（单条按 `max(payload, 128B)` 计费），可靠事件不丢弃；上游 SSE 生产者队列容量 1024 并异步背压；丢弃未完成 stream 触发当前 turn 取消。
- **事件日志两级提交**：关键事件（`prefix_snapshot`、signal rollback/replan/handover、`policy_effect`）经 `log_critical_event` 在 5 秒期限内等待 writer 真实落盘结果（同时响应 runtime cancel 与当轮 interrupt）；诊断事件经 `send_best_effort` 非阻塞投递，队列满时可见丢弃并计入丢失水位（详见[状态、投影与多模态](../concepts/context.md)）。
- **尽力 observer（`EventSink` + `EventDispatcher`）**：有界队列（1024），溢出丢弃最新事件并告警一次，与 `AgentEventStream` 进度预算完全解耦，适合遥测而不承担 UI 完整性。
- **三套事件词汇分离**：`EventLog`（落盘审计）、`AgentEventKind`（turn 运行时流）与 `TuiSignal`（终端状态）各自独立，仅在 `Display → EventDisplay` 与 `Display → TuiDisplay` 两条编译期穷尽边界转换。

## 自定义 LLM Backend

### OpenAI-Compatible 扩展参数

多数兼容端点无需实现 trait，通过 `AgentOptions` 即可覆盖推理档位、工具选择、额外请求体与超时：

```rust
use std::collections::BTreeMap;
use mink::prelude::{AgentOptions, AgentRuntime};
use serde_json::json;

let runtime = AgentRuntime::start(
    AgentOptions::new("/tmp/mink-session", ".")
        .with_model("local")
        .with_openai_reasoning_effort("high")
        .with_openai_tool_choice("auto")
        .with_openai_extra_body(BTreeMap::from([
            ("custom_budget".to_string(), json!(8192)),
        ]))
        .with_provider_http_timeout_secs(0), // 长流式生成：不设总超时
).await?;
```

### 实现 `LlmBackend` Trait

非 OpenAI-compatible 协议可实现 `mink::runtime::llm::LlmBackend` 并通过 `with_llm_backend()` 注入（完整示例运行 `cargo run -p mink-core --example custom_llm_backend`）：

```rust
use std::sync::Arc;
use mink::prelude::{AgentOptions, AgentRuntime};

let runtime = AgentRuntime::start(
    AgentOptions::new("/tmp/mink-session", ".")
        .with_model("local")
        .with_llm_backend(Arc::new(MyLlmBackend::new())),
).await?;
```

实现与重试语义要点：
- **只读共享载荷**：`LlmRequest.messages`/`tools` 为 `Arc<Vec<Value>>`，`system_prompt` 为 `Arc<str>`，attempt 重试不复制正文，backend 不应修改它们；`model` 为解析后真实模型名，`model_alias` 保留用户别名。
- **结构化重试与 Usage**：返回 `LlmUpstreamError`（`Recoverable` / `ProtocolDamaged`，可选 HTTP 状态码、`Retry-After`）并可包裹于 `LlmRequestFailure { attempt_count, error }` 以接入 runtime 外层重试（指数退避 1s/2s/4s…上限 10s，受 `request_max_retries` 约束）。每次请求只发一次 `Event::Usage`（重复 Usage 记一条 `Unreported` 诊断而不覆盖首条）；无用量时发 `Event::UsageUnavailable`。`Event::Retry` 作废当前候选但不增加重试额度。
- **图片能力与缓存投影**：覆写 `image_input_capability(model)` 声明图片能力（默认 `Unsupported`，优先级低于 `with_image_input`）；可选实现 `cache_projection(request, source_prefix_len)` 让压缩摘要复用上一轮公共缓存前缀；动态改写请求体的 backend 应覆写 `prompt_usage_calibration_safe() -> false` 关闭 provider usage 校准。
- **预构建请求体（可选）**：同时覆写 `supports_prebuilt_body() -> true`、`build_body()` 与 `stream_prepared()` 可复用预序列化请求体；默认关闭且无需改动 `stream()`。

## 嵌入式只读 VFS

宿主可通过 `ReadOnlyFileSystem` 将普通路径上的 `Read`、`Glob`、`Grep` 重定向到数据库或内存知识库，无需注册新工具：

```rust
use std::sync::Arc;
use mink::prelude::{AgentOptions, AgentRuntime};

let vfs = Arc::new(MyReadOnlyFileSystem::open("knowledge.db")?);
let runtime = AgentRuntime::start(
    AgentOptions::new("/tmp/mink-session", ".")
        .with_resource_session_id("tenant-task-001")
        .with_read_only_file_system(vfs),
).await?;
```

- 每次调用携带 `VfsScope { resource_session_id, agent_session_id }`，子代理继承父 `resource_session_id`。
- `artifact://`、`skill://`、`rule://`、`session://` 始终先于 VFS 路由。
- 虚拟读取不生成可编辑 snapshot，VFS 模式下自动隐藏 `Edit`（显式白名单要求 `Edit` 时启动 fail-fast）；`Write` 仍作用于本地文件系统。

## 可分离式工具委托（`ToolDispatcher` 与 `LocalToolExecutor`）

当推理内核运行在云端而工具需运行在用户本机时，可按 Tool Call 粒度注入 `mink::runtime::tools::ToolDispatcher`（经 `AgentOptions::with_tool_dispatcher`），与本地无 LLM 入口 `LocalToolExecutor` 配合使用：

- **强制留驻内核边界**：控制面内置工具（`TodoRead`/`TodoWrite`/`TodoAdvance`/`PlanDraft`/`PlanConfirm`/`PlanClear`/`SelectProjection`/`SubAgent`）以及 `Read`/`Grep` 显式命中 `artifact://`/`skill://`/`rule://`/`session://`/`image://`、自定义 `ResourceHandler` 或未知 `scheme://` 的调用始终在内核内执行（`Grep` 缺省 `path` 正常走 `ToolDispatcher`）。
- **单边格式化与完整治理**：前置门禁（surface/`ToolExecutionMask`/`ToolExecutionGate`/`ToolEffectJournal`/`StormBreaker`）与后置流水线（`Bash` 幂等 ANSI 清洗、`ToolOutputFilter`、artifact spill、v7 §4 图片校验与按序 `ImageBatchBudget` 准入、`edited_paths` 采集）保持与本地工具等价；`ToolExecutionContext` 透传 `call_id()`、逐调用 `cancel_token()`、`timeout()`、`memo_epoch()` 及 `RunCode` 收窄后的 `allowed_ptc_tools()`；`ToolError::is_argument()` 公开以跨网络保留 `ModelFormat` 语义。
- **无盘工作区与临时会话**：`AgentOptions::with_local_workspace_discovery(false)` 禁止扫描逻辑 `cwd` 下的本地指令与项目技能；`SessionPolicy::Ephemeral` 使用受管临时目录并在 `shutdown()`、`Drop` 与启动失败回滚时自动清理。`LocalToolExecutor` 支持跨调用 `FileSnapshotStore`、图片字节经 `ToolOutput.images` 回传与 `strict_cwd_boundary` 路径越界防护（进程内代码隔离仍需配合 `SandboxConfig`）。

## 运行期策略接缝与官方外环 Crate

### 内核可逆接缝（`mink::runtime::ext`）

| 接缝 | 作用与失败语义 |
|---|---|
| `PostInitHook` / `RuntimePlugin` | 启动期按序 fail-closed 初始化与 LIFO `on_closing`/`teardown` 清理 |
| `SessionEventSink` / `TurnPolicyProvider` | 读锁外事件观察、工具掩码严格交集（`ToolExecutionMask`）与单 `ToolEffectJournal` |
| `PrefixSource` | 替换编译生成的 `ImmutablePrefix`（如从 `prefix_snapshot` 恢复精确历史前缀）；返回 `None` 回退默认编译 |
| `ToolExecutionGate` | 异步工具门禁，覆盖直调、verifier、PTC 与子代理；超时/报错/关闭均 fail-closed 为 `ToolBlocker::Policy` |
| `ToolOutputFilter` | 同步脱敏/改写输出（Bash 清洗后、artifact 落盘前运行；改写 `Read` 自动失效 snapshot 与 `ReadMemo`） |
| `ModelRequestHook` | 异步注入单次 `EphemeralContextBlock`（不入前缀、不落 `conversation.jsonl`；超时/报错 fail-closed） |

上述运行期策略与 `SessionEventSink` 均支持按路径段前缀（`scopes_related`）隔离主代理（`primary/...`）、子代理（`subagent/<id>`）或全局作用域，并记录关键事件 `EventLog::PolicyEffect`。

### 宿主工具门控

1.x 保留 `AgentOptions::with_tool_execution_gate`、`ToolExecutionGate` 和 `ToolGateDecision` 的公开接入方式。启动时先按配置确定可见工具。注册 gate 只会进一步限制执行，无法恢复被隐藏的工具。无交互审批时，显式 `prompt` 的工具保持隐藏，`always-ask` 模式默认仅开放读取。

每个适用的 gate 在副作用登记与派发前接收会话、调用 ID、工具名、参数、工作目录、子代理与 PTC 标记、权限等级及修改标记。全部放行才执行。单个 gate 默认限时 30 秒，拒绝、超时、错误或关闭都阻止派发。取消优先，尚未开始的同批操作不会继续。宿主应响应取消令牌，避免把敏感参数写进拒绝理由或审计日志。

### 官方独立扩展 Crate

- **`mink-rim`**：基于内核接缝的声明式微内核外壳，提供异步 `Scope`/`Disposer`、`SeatRegistry`/`SeatHub` 与两段式 `RimBundle` / `RuntimeAssembler`（失败时异步 LIFO 原子回滚）。
- **`mink-mcp`**：独立 MCP 客户端（`McpHub` + `McpPlugin`），支持用户/项目（SHA-256 信任钉扎）/显式三层配置、`direct`/`meta`/`auto` 暴露模式及 `McpRimBundle`。详见[工具、技能、PTC 与 MCP](../guides/extensions.md)。
- **`mink-trace`**：零运行时依赖的只读离线 Trace 装配与导出器（Perfetto / OTLP / HTML）。详见[Trace 与可观测性](../guides/observability.md)。

完整可运行参考示例：[custom_llm_backend.rs](../../crates/mink-core/examples/custom_llm_backend.rs)、[redb_vfs.rs](../../crates/mink-core/examples/redb_vfs.rs)、[web_api.rs](../../crates/mink-core/examples/web_api.rs) 与 [rim_demo.rs](../../crates/mink-rim/examples/rim_demo.rs)。
