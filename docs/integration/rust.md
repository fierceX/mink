# Rust 集成

> 更新日期：2026-12-17

进程内 runtime 生命周期与可靠事件。前置：Rust 1.99+。当前以 macOS 与 Linux 为主要验证平台（Windows 为最佳努力兼容：`subprocess_python` PTC 与内置 OS 沙箱为 Unix-only，可通过自定义 backend 接缝适配）；`wasi_python` 后端当前处于实验状态。

评估会话密度和宿主开销时，参阅仓库中的[性能测量方法与记录](../development/performance.md)；历史 mock 结果不包含真实模型延迟。

宿主可用 `SessionCatalog::has_current_format` 筛选可识别的 v2 目录。该函数只检查格式声明，完整校验由运行时启动执行。

`TurnRecord.addressed_turn` 保存用户轮次编号。内部记录可能没有编号。宿主用它生成会话资源路径时应保留原编号，不要根据列表位置推算。`UsageRecord` 只报告用量，不再含费用字段。

## 配置与运行时重建

独立库 `mink-config` 的 `ConfigSources` 接受显式文件路径、配置对象与环境映射。Core 的 `config-file` feature 提供 `mink::config_file` 兼容入口和 `AgentOptions::with_provider_profile`。宿主先读取 `saved_provider()`，解析选择，验证候选选项。一个运行时只绑定一个后端。

宿主需在独立任务内串行管理准入与切换。空闲时调用 `prepare_restart()`，再用 `shutdown_for_restart().await` 取得绑定原目录的 `SessionRestart`。用相同 ID 的 `SessionPolicy::Resume` 和凭证的 `start` 重建，重新装配宿主回调后调用句柄的 `commit_provider_selection().await`。启动成功后凭证即失效。若宿主装配或提交失败，用候选运行时的 `discard_candidate(Some(&mut restart))` 关闭它并换取回滚凭证，然后尝试旧配置。句柄的 `image_input()` 与 `current_image_input()` 均读取当前模型动态能力，变化诊断见 `warnings()`。

嵌入 Server 时，`Registry::with_llm_backend` 固定后端。若需允许 HTTP 选择端点，可组合 `with_provider_document` 与 `with_provider_factory`。工厂接收已解析配置并在预检阶段创建客户端，不应主动发送请求。

## 离线检查

`mink::runtime::SessionReader::new(dir).integrity_check()?` 同步读取会话，返回 `IntegrityReport`。异步宿主可放入阻塞线程。优先判断 `report.status`，显示 `report.findings` 前转义文件名。状态枚举允许扩展，见[检查说明](../guides/sessions-and-guidance.md)。

## 会话写权限与关闭

调用方首次轮询 `shutdown()` 即停止接纳外部写操作。Tokio 执行器仍在运行时，取消等待不会取消清理。需要知道刷新是否成功的宿主应等待关闭结果。已关闭的 Handle、InputInbox 和扩展句柄无法继续编辑输入、写入历史或启动工具。保留的输入快照只代表旧运行时最后的视图。已准入且仍在执行的写入或工具可以延迟锁释放。扩展清理事务日志时使用运行时提供的 `PersistenceFault::with_settlement`，在同步闭包中完成删除与目录同步。闭包返回即释放本次租约，不能将工作转交给后台任务。

附件上传使用 `handle.attachment_store()`。可将其交给阻塞任务，关闭后写入会被拒绝。自行构造的 `AttachmentStore::new(dir)` 和 `ArtifactManager::new(root)` 是独立的文件系统工具，没有关联运行时。仅用于调用方自己独占管理的目录，避免用它们修改运行中的会话。

### 元数据写入迁移

`mink::runtime::session::ensure_metadata` 用于已创建且没有活动写入者的目录。它自行获取租约并验证格式。已有代码若在调用前手动获取 `SessionLease`，请移除那次取锁，避免重复占锁。运行中按以下方式补全标题，调用方无需选择文件路径。

```rust
async fn on_first_prompt(
    handle: &mink::runtime::AgentRuntimeHandle,
    prompt: &str,
) -> anyhow::Result<()> {
    handle.backfill_session_title(prompt).await
}
```

空白输入不生成标题。若提示已写入历史，也可调用 `handle.ensure_session_title().await?` 从历史推导。两条路径都不会覆盖已有的非空标题。

## Rust 库 API 设计

### 兼容边界

- **嵌入基础接口**以 `mink::prelude` 为入口。运行时、句柄、请求结果、事件、模型与工具基础接口以及 `SessionReader` 是下游编译验证的主要对象。机器协议独立使用 Agent JSONL v3 版本号。
- **高级接口**包括策略、观察者、VFS、PTC 与插件装配。依赖高级行为时请固定所用 feature，升级时复跑相应宿主集成测试。
- **实验接口**包括 `runtime::ext` 的内部轮次编排。`#[doc(hidden)]` 辅助导出仅供工作区协作，不建议新宿主依赖。当前 0.x 版本仍可能在次版本升级时引入不兼容调整。

宿主的 `PostInitHook` 返回错误时，启动失败。新建共享会话的未发布目录会保留，集合扫描按[持久化规则](../concepts/state-and-context.md#session-结构)隔离。不要依赖启动失败自动清空目录。运行 `python3 scripts/test_core_host.py` 可用独立 Cargo 工程验证最小运行时、历史会话续写和关闭后的重复恢复。

### Rust 库嵌入

Rust 发布包为 `mink-core`，库 crate 名为 `mink`。发布包提供可嵌入 runtime 和
`AgentEventStream` / `EventSink` 事件协议；启用 `config-file` 时还提供共享配置 schema
解析入口。终端 REPL/TUI 和二进制入口在 `mink-cli` workspace 包。
服务端嵌入时推荐只启用 runtime：

```toml
[dependencies]
mink = { package = "mink-core", version = "0.14", default-features = false, features = ["runtime"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
anyhow = "1"
```

公开入口为 `mink::prelude`、`mink::runtime`（含 `llm`/`tools`/`vfs`/`ptc`/`ui` 分组子模块）和 `mink::sdk_protocol`。启用
`config-file` feature 后还可使用 `mink::config_file`，它提供与 CLI/server 共用的
`.minkrc` schema 解析入口。可选跨轮 Goal 编排由同仓库 crate `mink-goal` 提供；可选声明式微内核外壳（`Scope`/`Disposer`、`SeatRegistry`、`RimProfile`/`RuntimeAssembler`）由 `mink-rim` 提供。

`RuntimeError` 包含 `ExternallyControlled { owner }`，表示当前会话已由外部控制器（如 `GoalEngine`）接管执行所有权而拒绝该 runtime 操作。
新增公开 enum 变体会要求下游穷举 `match` 增加对应分支。

### 只读输入变更与历史窗口

`handle.input_inbox().subscribe()` 返回
`tokio::sync::watch::Receiver<Arc<Vec<InputReceipt>>>`，初始值与订阅在准入锁内建立。
先消费 `borrow_and_update()`，再等待 `changed().await`；只在持久发布成功后通知，快照
包含 pending/applying/unapplied 项。watch 可以合并中间状态，权威正式交接仍由可靠
`ConversationCommitted` / Final 事件判断；写操作仍走公开准入、revision 编辑/撤回接口。

`SessionReader::conversation_turns(from, limit, tail, before)` 流式扫描 JSONL，只保留所需
轮次和当前轮次，保持物理 seq、internal、guidance 和完整工具交换；只容忍未换行的损坏
尾记录，正文损坏返回错误，limit=0 返回空窗口。
`SessionReader::sub_agent(id)` 提供父 session 内的只读子代理 Reader；ID 必须是单个路径
分量，canonical 路径必须仍位于父 session 的 subagents 目录，不接受目录穿越。

### 最小示例

```rust
use mink::prelude::{AgentOptions, AgentRuntime};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let rt = AgentRuntime::start(
        AgentOptions::new("/tmp/mink-session", ".")
            .with_api_key(std::env::var("DEEPSEEK_API_KEY")?)
            .with_model("flash"),
    ).await?;

    let outcome = rt.run_turn("hello").await?;
    println!("{}", outcome.text);

    rt.shutdown().await?;
    Ok(())
}
```

### 流式 turn

`stream_turn()` 逐条消费事件，结束时通过 `outcome()` 取回完整结果：

```rust
use mink::prelude::{AgentEventKind, AgentRuntime};

let mut stream = rt.stream_turn("explain")?;
while let Some(ev) = stream.recv().await {
    match ev.kind {
        AgentEventKind::Text { content } => print!("{content}"),
        AgentEventKind::Thinking { content } => eprint!("{content}"),
        AgentEventKind::ToolCall { name, summary, .. } => eprintln!("[tool] {name} {summary}"),
        AgentEventKind::Final { .. } => break,
        AgentEventKind::Error { message } => eprintln!("error: {message}"),
        _ => {}
    }
}
let outcome = stream.outcome().await?;
```

消费契约（三种方式，按需选择）：

- **持续消费**：如上循环 `recv()`；事件流是可靠通道，Reliable 事件（工具调用/结果、stop/error/usage、控制事件）不丢。
- **只要最终结果**：创建流后直接 `outcome()`；它会主动排空事件并释放进度字节，不会因未消费而积累无界积压。也可以直接用 `run_turn()`。
- **中途放弃**：丢弃 stream 会按既有契约取消当前 turn（消费者显式放弃）。若不希望取消，请不要丢弃未完成的流。

可合并的进度事件（`Text`/`Thinking`）受 1 MiB pending 字节预算约束：慢消费者下超限的增量会被丢弃，并以一条 `Info` 事件说明；最终结果不受影响。`stream.progress_backlog()` 返回 `(pending_bytes, dropped_deltas)` 供诊断。

需要从多个任务共享同一 runtime 时，调用 `rt.handle()` 获取可克隆的
`AgentRuntimeHandle`。handle 只提供 `run_turn`、`stream_turn`、`compact`、`set_model`
和 interrupt，所有克隆共享同一个 Busy 门禁；只有原始 `AgentRuntime` 拥有
`shutdown()`。handle 不暴露 raw actor sender、cancel token 或 interrupt flag。

全局观察者实现异步 `EventSink`：

```rust
#[async_trait::async_trait]
impl mink::runtime::EventSink for Observer {
    async fn on_event(&self, event: mink::runtime::AgentEvent) -> Result<(), String> {
        self.persist(event).await
    }
}
```

observer 通过固定容量队列与核心 turn 隔离；溢出只丢弃最新事件、告警一次并累计 dropped_events；observer 失败不会中断 turn，其错误会在
`AgentRuntime::shutdown()` 返回。Web SSE 会额外加入 `stream_sequence` 作为传输序号，
同时保留核心的 `turn_id + sequence`。事件名使用 `turn_started`、`title_update.stats`、
`sub_agent_status`、`sub_agent_output` 与 `turn_final.outcome`。

### 会话事件与终态失败

`AgentEvent` 是实时 turn 流；`SessionEvent` 是持久 `events.jsonl` 的类型化词汇表，两者不同。
需要 LLM 重试、首事件/idle 超时、压缩、信号与工具诊断时，读取 `SessionEvent`，不要解析原始 JSON。

实时观察（可关闭磁盘日志）：

```rust
use std::sync::Arc;
use mink::prelude::{AgentOptions, AgentRuntime, SessionEvent, SessionEventSink};

struct Observer;
impl SessionEventSink for Observer {
    // 默认接收全部事件；可在这里过滤 Text/Thinking/PrefixSnapshot 等高体积/敏感记录。
    fn wants(&self, _session_id: &str, _event: &SessionEvent) -> bool { true }
    fn on_session_event(&self, _session_id: &str, event: &SessionEvent) {
        if let SessionEvent::LlmRecovery { terminal, .. } = event {
            eprintln!("recovery terminal={terminal:?}");
        }
    }
}

let rt = AgentRuntime::start(
    AgentOptions::new("/tmp/mink-session", ".")
        .with_api_key("sk-...")
        .with_model("flash")
        .with_log_events(false)
        .with_session_event_sink(Arc::new(Observer)),
).await?;
```

sink 同步运行在调用线程：必须非阻塞、不得回调 runtime、不得 panic。子代理继承父 sink，
回调携带各自 session id。压缩引擎的 `compaction_check`、`compact` 与摘要 usage 同样经该
sink 投递，不依赖磁盘日志。事件可能含模型文本、工具输出与 `PrefixSnapshot.system_prompt`，
属敏感数据，由宿主自行保护。

事后读取（可增量 tail）：

```rust
let mut offset = 0u64;
loop {
    let batch = mink::runtime::SessionReader::new(session_dir.clone())
        .events_since(offset, 1024)?;
    for event in batch.events { /* typed */ }
    offset = batch.next_offset;
    if !batch.truncated { break; }
    offset = 0; // 文件被截断/轮转，显式重读
    break;
}
```

读取契约：只消费完整行，末尾半截行留在 `next_offset`；未知类型/坏 JSON 计入 `skipped`；
偏移超出文件返回 `truncated=true, next_offset=0`，不偷偷从头读；`max_events` 必须大于 0。

终态失败原因在 `TurnOutcome.failure`（同时写入 `TurnFinal`/`TurnError`、`SdkFinal` 与 Python
`result["failure"]`）：

```rust
let outcome = rt.run_turn("review this").await?;
match outcome.failure {
    Some(mink::runtime::TurnFailureReason::RequestTimeout) => { /* 可重试的超时 */ }
    Some(mink::runtime::TurnFailureReason::ContextUnavailable) => { /* 需要更大窗口/新会话 */ }
    Some(reason) => eprintln!("failed: {reason}"),
    None if outcome.status == mink::runtime::TurnStatus::Interrupted => { /* 取消，不是失败 */ }
    None => { /* 正常结束 */ }
}
```

`TurnFailureReason` 是稳定 snake_case code，覆盖请求期限/重试耗尽、provider 拒绝/终止、
上下文溢出/不可用、格式窗口耗尽、max_turns、signal abort/handover、持久化、Goal 预算与
内部错误。分类只来自 typed tag/downcast，不使用 error 文本。兼容性：成功轮不序列化
`failure`；旧 `events.jsonl` 与旧 `final` 可解析；外部直接构造 `TurnOutcome` 需补
`failure: None`（`AgentEventKind` 不变）。

### AgentOptions 配置速查

`AgentOptions` 的字段保持私有。运行时策略通过 `ProviderOptions`、`GenerationOptions`、
`ContextPolicy`、`ToolOptions` 和 `SessionPolicy` 分组传入；不存在公开 `Config` 或可变逃生口。

| 类别 | 方法 |
|------|------|
| 独立检索 | `with_web_options(WebOptions { client: true, ..Default::default() })` 配合 `with_web_retrieval(ResolvedRetrieval::new(url, key)?)`。通过 `handle.effective_web()`、`web_commands()` 和 `excluded_tools()` 读取当前工具能力。 |
| Provider | `with_provider_options()`；另有 `with_api_key()` / `with_base_url()` / `with_model()` 快捷方法 |
| Generation | `with_generation_options()` |
| Context | `with_context_policy()`（`ContextPolicy` 含 `strategy`）；另有 `with_context_strategy()` 快捷方法 |
| Tools | `with_tool_options()`；`enabled_tools=None` 用默认集合，空列表禁用全部 |
| Session | `with_session()` / `with_session_layout()`（或布局快捷方法） |
| Signal | `with_signal_policy(SignalPolicy)` |
| Recovery | `with_llm_recovery(LlmRecoveryPolicy { format_window_size, format_max_errors, request_max_retries, request_timeout_secs })` |
| 网页搜索与读取 | `with_web_options(WebOptions { client, native_search, native_read_url })` |
| OpenAI | `with_openai_reasoning_effort()` / `with_openai_tool_choice()` / `with_openai_extra_body()` / `with_openai_token_param()` / `with_openai_include_usage()` / `with_provider_http_timeout_secs()` |
| 多模态 | `with_image_input(ImageInputCapability)` / `with_vision_models(Vec<String>)` / `with_image_limits(ImageLimitsOverrides)` |
| 能力 | `with_mission_content()` / `with_selected_skills()` / `with_runtime_skill_content()` / `with_skill_discovery_policy()` / `with_read_only_file_system()` / `with_resource_session_id()` |
| PTC | `with_ptc()` / `with_ptc_mode()` / `with_ptc_backend()` / `with_ptc_python_executable()` / `with_ptc_timeout_secs()` / `with_ptc_max_timeout_secs()` / `with_ptc_max_parallel_sub_calls()` / `with_ptc_max_sub_calls_per_minute()` / `with_ptc_max_output_bytes()` / `with_ptc_max_message_bytes()` / `with_ptc_max_pending_calls()` / `with_ptc_stop_grace_ms()` / `with_ptc_runtime()` |
| 扩展与策略 | `with_plugin()` / `with_tool()` / `with_turn_policy()` / `with_post_init_hook()` / `with_prefix_source()` / `with_session_event_sink()` / `with_tool_execution_gate()` / `with_tool_output_filter()` / `with_model_request_hook()` / `with_on_closing()` / `with_teardown()` |
| 后端 | `with_llm_backend()` / `with_sandbox()` / `with_sandbox_python()` |

### PTC 嵌入

嵌入式服务可通过 `AgentOptions::with_ptc_mode()` + 单项 `with_ptc_*()` 参数或流式构造 `PtcConfig::tool()` / `PtcConfig::exclusive()` 开启 Python PTC（`RunCode`）：

```rust
use std::sync::Arc;
use mink::prelude::{AgentOptions, AgentRuntime};
use mink::runtime::ptc::{PtcBackendKind, PtcMode, ToolPtcExposure};
use mink::runtime::tools::ToolDefinition;

let rt = AgentRuntime::start(
    AgentOptions::new("/tmp/mink-session", ".")
        .with_api_key("sk-...")
        .with_model("flash")
        .with_ptc_mode(PtcMode::Tool)
        .with_ptc_backend(PtcBackendKind::SubprocessPython)
        .with_ptc_timeout_secs(60)
        .with_ptc_max_parallel_sub_calls(4)
        .with_tool(Arc::new(my_tool)),
).await?;
```

- 自定义 `AgentTool` 可通过 `ToolDefinition::with_ptc_exposure(...)` 控制暴露面：`ToolPtcExposure::Default`（随 `PtcMode`）、`DirectOnly`（即使 `Exclusive` 也只保留在直调 schema，不进 `<ptc-sdk>`）、`ProgrammaticOnly`（开启 PTC 时仅在 `RunCode` 内暴露）。
- 需替换执行环境时实现 `mink::runtime::ptc::PtcRuntime` 并通过 `AgentOptions::with_ptc_runtime()` 注入；`mink::runtime::ptc` 同时导出了 `CancellationToken`、`InterruptSignal`、`SubprocessPythonPtcRuntime`（及启用 `python-sandbox` feature 时的 `WasiPythonPtcRuntime`）与 `PtcConfig::resolve_run_spec()` 辅助解析超时与 `cwd`。
- `RunCode` 的实时工具卡片通过 `AgentEventKind::ToolResult { presentation: Some(ToolPresentation::PtcRun(_)), .. }` 与 `SessionEvent::PtcDispatchStart` / `PtcDispatchEnd` / `PtcRunSummary` 投递。

### 沙箱

同进程 `AgentRuntime` 不会自动 sandbox 当前进程。需要完整进程级沙箱时，由业务服务
spawn 自身 worker 子进程：worker 先调用 `mink::runtime::reexec_in_sandbox()` 进入沙箱，
再创建 `AgentRuntime`（hidden worker 模式，参考
`crates/mink-core/examples/web_api.rs` 的完整实现）。

## 为什么是 Rust 库

`mink-core --agent-jsonl` 通过 stdin/stdout 子进程调用已经可用，但：

- 子进程启动成本（测量方法见仓库性能维护记录）
- JSON 序列化/反序列化开销
- 无法共享内存中的 session store
- 无法订阅实时 typed event

Rust 发布包名为 `mink-core`，库 crate 名为 `mink`。`mink-core` 发布包不包含 REPL/TUI
实现；终端二进制和 UI 实现由 workspace 中的 `mink-cli` 包持有。服务端依赖时推荐只启用嵌入式 runtime：

```toml
[dependencies]
mink = { package = "mink-core", version = "0.14", default-features = false, features = ["runtime"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
anyhow = "1"
```

`mink::runtime` / `mink::prelude` 解决这些问题：**同一套 OrchActor / TurnExecutor / ToolRunner 核心，但无进程边界**。

### 三入口共用核心

```text
mink CLI ────────┐
mink-core SDK ───┴─ crates/mink-core/src/bin/mink-core.rs（独立入口）
Rust crate mink ────────────────────────────────┤
                                              │
                 AgentRuntime::start(AgentOptions)
                         │
                 OrchActor::run()
```

`mink` 二进制经 `crates/mink-cli/src/cli/`（`mod.rs` 等）调用 `mink::runtime`；`mink-core` SDK 二进制是 `crates/mink-core/src/bin/mink-core.rs` 独立入口（`sdk-bin` feature，直接用 `mink::config_file::layers` 与 `mink::sdk_protocol`），Rust 库调用方直接使用
`mink::runtime` / `mink::prelude`。三者最终都进入同一 `runtime::builder` 和 orchestrator 核心，不允许分叉逻辑。

### API 分层

| 层 | 类型 | 定位 |
|----|------|------|
| **唯一构建入口** | `AgentOptions` + grouped options | 私有状态，无配置逃生口 |
| **并发入口** | `AgentRuntimeHandle` | 可克隆，共享同一 turn/control gate，不拥有 shutdown |
| **扩展 SPI（实验）** | `mink::runtime::ext` / `handle.ext()` | 供 `mink-goal` 等外部编排器使用的低层原语（`ExternalController`、`InternalTurnRequest`、`ToolEffectJournal`、`ToolCallObserver` 等），与稳定嵌入层隔离 |
| **stream** | `AgentEventStream` | per-turn 实时事件，`recv()` + `outcome()` |

嵌入式调用方可通过 `AgentOptions::with_read_only_file_system()` 注入 VFS，并通过
`AgentOptions::with_resource_session_id()` 指定业务知识库分区。VFS trait 和请求/结果类型从
`mink::runtime` 导出。

### 关键设计决策

| 决策 | 理由 |
|------|------|
| `EventSink` 为异步 observer trait | 1024 容量 dispatcher 隔离慢 observer；溢出丢弃最新事件、告警并保留 observer |
| `TurnOutcome` 聚合 text/thinking | 调用方不订阅事件也能拿到结果 |
| `shutdown()` 分阶段 5s 预算 | 防止 orchestrator 死锁时无限等待 |
| `stream_turn()` 返回 `RuntimeResult` | 与 `run_turn()` 共用非阻塞 permit，忙时携带活动 turn ID |
| `with_llm_backend()` | 宿主注入自定义 backend，主代理/摘要/子代理共享 |

### 隐藏 worker 模式

私有化业务服务可以通过自身隐藏 worker 分支 + `sandbox::reexec_in_sandbox()` 实现进程级沙箱。沙箱配置走 argv，任务数据走 stdin（re-exec 后读），和 Mink CLI 流程完全一致。该隐藏分支属于业务服务实现细节，不要求 `mink` / `mink-core` 暴露新的公开 CLI。

## Goal 驱动（`mink-goal`）

跨轮目标能力由独立 crate `mink-goal` 提供；不需要 Goal 的 Rust 嵌入宿主可只依赖 `mink-core`，零 Goal 工具与状态开销。需要 Goal 时在 `AgentRuntime::start` 前安装 `GoalPlugin`，启动后再外挂 `GoalEngine::attach`：

```rust
let mut plugin = mink_goal::GoalPlugin::new();
plugin.install_into(&mut options);
let runtime = AgentRuntime::start(options).await?;
let goals = mink_goal::GoalEngine::attach(runtime.handle(), plugin)?;
```

failed 停止当前 run，宿主可显式 `goals.resume(id, revision)` / `resume_and_start` 重试同一目标。`GoalStatus::can_resume()` 与 `can_adjust_limits()` 定义控制状态边界，completed/cancelled 拒绝恢复和改预算，draft 仅能调整预算。显式重试不依赖错误分类或文本；它保留契约、iteration、用量及失败/阻断记录，不重置原期限或已用额度。预算耗尽先调用 `goals.update_limits`，未决副作用先 `goals.reconcile_effects`；Faulted、持久化闩锁、环境和执行租约门槛仍有效。phase=verifying 的恢复继续审核原候选，即使最后一个执行轮已用完；其他阶段启动下一执行轮。

Rust 默认不自动驱动。先订阅 Goal 与接入事件；宿主提交完整契约使用 `goals.draft(spec, duration_secs)`，需要模型形成契约则先 `goals.request_draft(spec, duration_secs)`，再 `goals.generate_draft(feedback).await`。后者从创建时就不可确认，模型保存有效 proposal 后才变为可确认。向用户展示 ID/revision 与完整契约后，明确调用 `goals.confirm(id, revision)`；未确认草案不会执行。

`goals.generate_draft_at(id, revision, feedback)` 对展示过的精确版本修改；陈旧版本在写入或模型请求之前拒绝。`goals.generate_draft_at_with_timeout(id, revision, feedback, Some(duration))` 允许宿主限定讨论时间，到期后中断所属 turn 并等待退出再返回。`goals.start_driver()` 只启用调度。宿主管理容量时使用 `confirm_and_start` / `resume_and_start` 传入 `GoalRunLease`；无容量账本的生命周期宿主可用 `goals.start_driver_and_run()` 接起恢复出的已确认 active。创建目标必须经草案确认。

每轮正常结束后由 `GoalEngine` 自动通过只读子会话运行分流或证据审核，并将描述性报告交给原会话的宿主 agent 调用 `GoalReview` 提交结论；显式工具白名单须包含 `GoalReview`。两步共用验收期限和 Goal usage，提交校验拒绝由宿主在同轮纠正重试，默认 completion basis 为 `agent_reviewed`。`GoalPlugin::with_verifier` 注册宿主检查器，配置的检查器也必须通过；`Human` 再等待宿主 `goals.approve` / `goals.approve_async`，过期批准拒绝。检查器修改证据时以新 generation 在同一执行轮重新审核；已知通过结果只在返回时记录的证据版本仍匹配时复用，恢复不重放已知检查器。所有停止、验收、恢复和 lease 约束见 [Goal 契约](../reference/goals.md)，完整例子在 `crates/mink-goal/examples/goal.rs`。不可恢复故障需要关闭并重开 runtime；未知副作用仍须明确对账。

GoalSnapshot 包含 `review_failure_stage`、`review_stage`、`review_requires_full`、`review_escalation_reason`、`review_report`、`continuations` 和轻量计数。SDK 通过 `GoalReviewSubmission`、`GoalContinueProposal/Record`、`GoalRoundDecision`、`GoalReviewStage` 读取协议类型，`requirement_ids()` 和 `latest_round_decision()` 派生当前要求及最近轮次决策。宿主工具输入为 `GoalHostConclusion`（`decision`/`summary`/`next_step` 及可选剩余要求和阻断描述），runtime 绑定候选与报告；完整提交仍可解码。`reviews` 中的结论携带 `report`、不含 `original_request` 和逐项 `findings`；逐项审核保留其既有字段，不制造逐项通过或未知状态。

## 移动端嵌入

`mink_server::session::registry::Registry::new_with_user_layer(home, model, limit)?` 读取用户配置。配置文件缺失时使用默认层，文件存在但读取或解析失败时返回错误。通过 FFI 调用时，将该错误转换为宿主的启动错误。

`mink::runtime::ptc::BOOTSTRAP_PY` 提供 Python 入口 `run_embedded(reader, writer)`。在独立命名空间加载源码，传入本次运行的二进制控制流，Rust 端将另一端交给 `drive_bootstrap`。已有宿主也可将源码作为脚本运行并通过 `MINK_PTC_CTRL_FD` 传入借用的 FD。每次执行使用独立控制通道，宿主在结束或取消时关闭通道并回收 worker。

嵌入脚本通过 `workspace` 获取项目路径。脚本内置的 `open` 相对该目录解析，`print` 和脚本导入的 `sys.stdout`、`sys.stderr` 进入同一有界输出协议。`pathlib`、原生扩展及其他库遵循宿主进程的 cwd 和流语义，调用时应传入基于 `workspace` 的路径。进程内运行共享宿主的操作系统权限，执行隔离和强制终止由宿主提供。

## 可插拔执行后端

`Bash` 与 `Python` 的执行走两个接缝，默认实现保持本机进程语义：

- `mink::runtime::tools::ShellBackend` / `ProcessShellBackend`：`AgentOptions::with_shell_backend` 注入；`ShellRequest` 携带 `command`、`cwd`、`timeout` 与中断信号，返回 `ShellOutcome { output, exit_code, termination }`。
- `mink::runtime::tools::PythonBackend` / `ProcessPythonBackend`：`AgentOptions::with_python_backend` 注入；`PythonRequest` 携带 `script`、`timeout`、`cwd` 与 `interrupt`，返回 `PythonOutcome { stdout, stderr, exit_code, termination }`。

子代理与 `RunCode` 的嵌套调用继承同一后端。`mink-server` 的对应入口是 `Registry::with_shell_backend` / `with_python_backend` / `with_ptc_runtime` / `with_image_input`，注入值在 `build_options` 末尾应用，胜过 `.minkrc` 与环境变量。受限平台（没有 `execve`、没有系统 `python3`）据此替换执行路径，不必改动工具层与内核。

## 依赖与版本

crates.io 发布七个库 crate：`mink-core`、`mink-config`、`mink-rim`、`mink-goal`、`mink-mcp`、`mink-trace` 与 `mink-dag`（各自独立维护版本并通过 `core-v*` / `mink-*-v*` tag 触发 `release-crates.yml` 发版）。`mink-cli` 与 `mink-server` 不上 crates.io，`mink-server` 通过 Git 依赖锁定应用发行 `v*` tag 或具体提交：

```toml
[dependencies]
mink-core   = "0.14"                                                  # crates.io
mink-goal   = "0.3"                                                   # crates.io
mink-server = { git = "https://github.com/fierceX/mink", tag = "v0.14.0", features = ["web-api"] }
```

本地同时改 mink 时用 `[patch]` 指回工作区源码，改动立即生效：

```toml
[patch."https://github.com/fierceX/mink.git"]
mink-core   = { path = "../mink/crates/mink-core" }
mink-server = { path = "../mink/crates/mink-server" }
```

`mink-rim`、`mink-goal`、`mink-mcp` 与 `mink-trace` 对 `mink-core` 使用 semver 兼容版本范围，`release-crates.yml` 会按拓扑顺序幂等发布未发布的库更新；`mink-cli` 与 `mink-server` 仅使用内部 `path` 依赖并跟随仓库 `v*` 应用发行线。

## 文本工具协议

支持预构建请求体的后端可选实现 `LlmBackend::build_final_answer_body`，在 Curator 最后一轮保留工具定义并要求模型仅输出文本。默认沿用 `build_body`，运行时仍拦截该轮的工具调用。

自定义 `LlmBackend` 默认只派发结构化调用。实现 `supports_wrapped_tool_calls() -> bool` 并返回 true 可启用与内置 backend 相同的包装协议。普通正文支持独立的 XML、bracket 或 DSML 调用序列，reasoning 仅支持 DSML。

## 独立工作流库 mink-dag

实验性 workspace 成员 `mink-dag` 可以脱离 Agent Runtime 使用。宿主实现 `Driver`，用 `Graph::load` 加载模块化 TOML，或用 `Graph::new().node(...).compile(...)` 构建执行计划。`Run::new(root, id, driver)` 指定运行目录、身份和驱动，再用 `with_concurrency`、`with_deadline_ms`、`with_observer`、`with_reset`、`with_retry_confirmed` 组合调用；`Plan::run` 接收该描述和输入。每个运行目录只服务一个运行身份。调用方需检查返回报告中的节点状态与 `RunStatus`，执行返回 Ok 也可能包含失败、超时或待对账节点。

报告包含结构化的 `instances`（`kind`/`node_id`/`title`/`step_id`/`item_key`/`reused`/耗时/`attempts`/`metrics`）与由依赖推导的拓扑边。`Report::to_trace_json()` 给出 `mink-dag-trace/v1` 自包含文档，宿主据此渲染观测页面，无需再反推边或耗时。观察者通过 `Observer`/`BroadcastObserver` 订阅 `DagEvent`，与驱动实现解耦。

运行 `cargo test -p mink-dag` 查看全部离线测试（含 `tests/observability.rs`），`cargo test -p mink-dag --test pipeline` 查看完整的合成流水线。目录隔离依赖宿主提供沙箱，运行记录可能包含业务输出，请仅使用受信任的图和私有运行目录。

文件与目录输出分别声明为 `file` 和 `directory`。消费节点在 `mounts` 中列出输入端口名后，驱动收到本次尝试的只读文件副本路径。目录清单仅保留普通文件，拒绝符号链接和路径越界。宿主自行管理的文件可以通过 `Driver::reusable` 补充复用检查。进程权限、外部调用取消与保密仍由宿主负责。

运行目录使用独占写入租约。开始执行前合并同步已排队的开始记录，外部副作用完成时单独同步。检查点包含日志偏移、前缀摘要、节点输出、指纹和产物索引。恢复逐块校验前缀字节，只对检查点之后的事件解码和重放。早期实验版缺少这些字段的检查点不可直接接管。

默认 feature 为 `mink` 和 `command`。前者提供 `MinkDriver`，后者提供只接受宿主白名单可执行文件的 `CommandDriver`；纯调度宿主可指定 `default-features = false`。通过 `CompositeDriver::default().register("mink", MinkDriver::new(root, revision))` 注册内置驱动。参数 revision 是宿主维护的非敏感资源版本。命名端点由宿主解析后注入 profiles，凭据不得写入图。每次尝试的 mink-session.json 关联实例、序号、重试和用量，驱动同时把 usage 汇总写入节点 `metrics`；`attempt_trace` 从本地会话装配离线 Trace。参见[工作流契约](../reference/protocols.md)。

沙箱子进程可以通过 `MinkDriver::with_worker_options` 注入一次性的 `AgentOptions`。凭据和宿主策略留在进程内，驱动负责工作目录、会话、取消与输出校验。每个子进程只运行一次尝试，多轮提示词共用该会话。调用方负责进程隔离与中断清理。
