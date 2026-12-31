# Rust 集成

> 适用版本：`mink-core` `1.0.0-rc.2` · `mink-goal` `0.4.0` · `mink-dag` `0.2.1`

在 Rust 进程内直接嵌入 `mink-core` 运行时、消费可靠事件、注入后端与扩展，以及接入 `mink-goal` 和 `mink-dag`。

## 定位与核心设计

前置要求：**Rust 1.99+**。当前以 macOS 与 Linux 为主要验证平台；Windows 为最佳努力兼容（`subprocess_python` PTC 与内置 OS 沙箱为 Unix-only，可通过自定义 backend 接缝适配），`wasi_python` 后端当前处于实验状态。

相比通过子进程调用 `mink-core --agent-jsonl`，直接嵌入 `mink::runtime` / `mink::prelude` 可消除子进程启动与 JSON 编解码开销，共享内存状态并订阅实时强类型事件。性能测量方法与参考基线见[性能测量与维护](../development/performance.md)。

```text
mink CLI ────────┐
mink-core SDK ───┴─ crates/mink-core/src/bin/mink-core.rs（独立入口）
Rust crate mink ────────────────────────────────┤
                                                │
                   AgentRuntime::start(AgentOptions)
                           │
                   OrchActor::run()
```

CLI、SDK 二进制与 Rust 库调用方最终全部汇入同一套 `runtime::builder`、`OrchActor`、`TurnExecutor` 与 `ToolRunner`，不存在分叉逻辑。

### API 分层与兼容边界

| 层级 | 入口 / 类型 | 定位与稳定性 |
|------|-------------|--------------|
| 嵌入基础层 | `mink::prelude`、`AgentOptions`、`AgentRuntime`、`AgentRuntimeHandle`、`AgentEventStream`、`SessionReader` | 下游编译验证的主要对象；机器协议独立按 Agent JSONL v3 演进 |
| 高级能力层 | 策略、观察者、VFS、PTC、`config-file`、插件装配 | 依赖高级行为时请固定对应 feature，升级时复跑宿主集成测试 |
| 扩展 SPI（实验） | `mink::runtime::ext` / `handle.ext()` | 供 `mink-goal` 等外部编排器使用的低层原语（`ExternalController`、`InternalTurnRequest`、`ToolEffectJournal`、`ToolCallObserver` 等）；`#[doc(hidden)]` 仅供工作区内部协作 |

1.x 维护嵌入基础层的源码兼容性，包括启动、提交、取消、关闭、会话读取和终态分类。升级时下游应能用相同的公开 feature 组合重新编译。宿主通过 `AgentOptions` 构建运行时，通过克隆句柄提交工作，只有运行时所有者负责关闭。丢弃未完成的事件流会取消该轮；丢弃手动压缩的等待方后，已接收的操作仍持有许可直到结束。

`TurnOutcome` 的公开字段支持结构体字面量。1.x 保留现有构造方式和可穷举的 `AgentEventKind` 变体，扩展事件使用 `Extension`。匹配 `#[non_exhaustive]` 的 `TurnFailureReason` 时请保留兜底分支。按 `status` 和 `failure` 决策，诊断文字可变。普通宿主的工具门控见[扩展契约](extensions.md)。`mink::runtime::ext` 仍为实验性 SPI。

| 设计决策 | 说明 |
|----------|------|
| 唯一私有构建入口 | `AgentOptions` 字段私有，通过分组 options 构建，无可变 `Config` 逃生口 |
| 并发句柄隔离 | `AgentRuntimeHandle` 可克隆并共享非阻塞 Busy permit，但不拥有 `shutdown()`，也不暴露底层 actor/cancel 原语 |
| 异步 `EventSink` | 1024 容量 dispatcher 隔离慢观察者；溢出丢弃最新事件、告警一次并累计 `dropped_events`，错误在 `shutdown()` 汇出 |
| 分阶段关闭预算 | `shutdown()` 采用分阶段 5s 预算，防止 orchestrator 死锁导致无限等待 |
| 后端共享 | `with_llm_backend()` 注入的自定义后端由主代理、摘要与子代理共享 |

## 依赖与版本

Rust 发布包名为 `mink-core`，库 crate 名为 `mink`（不含 REPL/TUI，终端实现位于 `mink-cli`）。服务端嵌入推荐仅启用 `runtime` feature：

```toml
[dependencies]
mink = { package = "mink-core", version = "1.0.0-rc.2", default-features = false, features = ["runtime"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
anyhow = "1"
```

公开模块包括 `mink::prelude`、`mink::runtime`（含 `llm`/`tools`/`vfs`/`ptc`/`ui` 子模块）与 `mink::sdk_protocol`；启用 `config-file` 后可用 `mink::config_file` 共享 `.minkrc` 解析。

crates.io 独立发布 7 个生态库 crate：`mink-core`（`1.0.0-rc.2`）以及 `mink-config`（`0.1.2`）、`mink-rim`（`0.4.0`）、`mink-goal`（`0.4.0`）、`mink-mcp`（`0.4.1`）、`mink-trace`（`0.1.3`）、`mink-dag`（`0.2.1`）（各自维护版本并通过 `core-v*` / `mink-*-v*` tag 发版）。`mink-cli` 与 `mink-server` 不发布至 crates.io；嵌入 `mink-server` 时通过 Git 依赖锁定应用发行 `v*` tag：

```toml
[dependencies]
mink-core   = "1.0.0-rc.2"                                            # crates.io
mink-goal   = "0.4"                                                   # crates.io
mink-server = { git = "https://github.com/fierceX/mink", tag = "v1.0.0-rc.2", features = ["web-api"] }
```

本地联调时使用 `[patch]` 指向本地工作区：

```toml
[patch."https://github.com/fierceX/mink.git"]
mink-core   = { path = "../mink/crates/mink-core" }
mink-server = { path = "../mink/crates/mink-server" }
```

## 快速上手与流式控制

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

运行 `python3 scripts/test_core_host.py` 可用独立 Cargo 工程验证最小运行时、历史续写与关闭后重复恢复。

### 流式 turn 与消费契约

`stream_turn()` 逐条消费实时事件并在结束时通过 `outcome()` 取回聚合结果（忙时与 `run_turn()` 共用非阻塞 permit 并携带活动 turn ID）：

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

- **持续消费**：循环 `recv()`；Reliable 事件（工具调用/结果、stop/error/usage、控制事件）不丢。可合并的进度增量（`Text`/`Thinking`）受 1 MiB pending 预算约束，慢消费超限时丢弃增量并发出 `Info` 提示，不影响最终结果，可通过 `stream.progress_backlog()` 查看 `(pending_bytes, dropped_deltas)`。
- **仅取终态**：创建流后直接 `outcome()`（或直接用 `run_turn()`），内部自动排空进度字节。
- **中途放弃**：丢弃未完成的 `stream` 会取消当前 turn。

### 并发句柄与全局观察者

多任务共享同一 runtime 时调用 `rt.handle()` 获取可克隆 `AgentRuntimeHandle`（支持 `run_turn`、`stream_turn`、`compact`、`set_model`、`interrupt`）。全局异步观察者实现 `EventSink`：

```rust
#[async_trait::async_trait]
impl mink::runtime::EventSink for Observer {
    async fn on_event(&self, event: mink::runtime::AgentEvent) -> Result<(), String> {
        self.persist(event).await
    }
}
```

## 会话事件、终态失败与生命周期

### 实时观察与增量读取

`AgentEvent` 面向实时 turn 流，`SessionEvent` 则是持久化 `events.jsonl` 的强类型词汇表。实时监听可通过 `SessionEventSink`（可配合 `with_log_events(false)` 关闭磁盘事件日志）：

```rust
use std::sync::Arc;
use mink::prelude::{AgentOptions, AgentRuntime, SessionEvent, SessionEventSink};

struct Observer;
impl SessionEventSink for Observer {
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

`SessionEventSink` 在调用线程同步执行，必须非阻塞、不回调 runtime、不 panic；子代理继承父 sink 并携带各自 `session_id`；压缩相关事件同样经此投递。事件可能包含模型文本、工具输出与 `PrefixSnapshot.system_prompt`，请由宿主妥善保护。

离线增量读取：

```rust
let mut offset = 0u64;
loop {
    let batch = mink::runtime::SessionReader::new(session_dir.clone())
        .events_since(offset, 1024)?;
    for event in batch.events { /* typed */ }
    offset = batch.next_offset;
    if !batch.truncated { break; }
    offset = 0; // 文件被截断或轮转，显式重读
    break;
}
```

`events_since` 仅消费完整行（半截行留在 `next_offset`），未知类型或坏 JSON 计入 `skipped`，偏移越界返回 `truncated = true, next_offset = 0`，`max_events` 必须大于 0。

### 终态失败分类

结构化失败原因由 `TurnOutcome.failure` 提供（同步写入 `TurnFinal`/`TurnError`、`SdkFinal` 与 Python `result["failure"]`），分类严格源自强类型错误而非错误文本：

```rust
let outcome = rt.run_turn("review this").await?;
match outcome.failure {
    Some(mink::runtime::TurnFailureReason::RequestTimeout) => { /* 可重试超时 */ }
    Some(mink::runtime::TurnFailureReason::ContextUnavailable) => { /* 需更大窗口或新会话 */ }
    Some(reason) => eprintln!("failed: {reason}"),
    None if outcome.status == mink::runtime::TurnStatus::Interrupted => { /* 取消，非失败 */ }
    None => { /* 正常结束 */ }
}
```

### 离线检查、历史窗口与输入订阅

- **格式筛查与离线校验**：`SessionCatalog::has_current_format` 快速筛选 v2 会话目录（完整校验在启动时执行）；`SessionReader::new(dir).integrity_check()?` 同步返回 `IntegrityReport`（异步宿主请置于阻塞线程，优先判断 `report.status` 并在展示 `findings` 前转义文件名，详见[会话、计划与多模态](../guides/collaboration.md)）。
- **轮次窗口与子代理只读访问**：`SessionReader::conversation_turns(from, limit, tail, before)` 流式扫描 JSONL 并保留物理 `seq`、`internal`/`guidance` 与完整工具交换（`TurnRecord.addressed_turn` 保存真实用户轮次编号，切勿按列表位置推算；`UsageRecord` 仅含用量不含费用）。`SessionReader::sub_agent(id)` 返回父会话内子代理只读 Reader，严格校验单路径分量且不越出 `subagents/`。
- **输入订阅**：`handle.input_inbox().subscribe()` 返回 `watch::Receiver<Arc<Vec<InputReceipt>>>`（在准入锁内建立初始值与订阅），先 `borrow_and_update()` 再 `changed().await`；正式交接仍以可靠 `ConversationCommitted`/`Final` 事件为准。

### 会话写权限、标题补全与关闭

- **关闭与租约释放**：首次轮询 `shutdown()` 即停止接纳外部写入（Tokio 仍在运行时取消等待不会中止清理）。已关闭的 Handle、InputInbox 与扩展句柄拒绝继续写入；已准入的执行中写入或工具会延迟锁释放。扩展清理事务日志须在 `PersistenceFault::with_settlement` 同步闭包内完成删除与目录同步，不得转交后台任务。`PostInitHook` 返回错误时启动失败，新建共享会话的未发布目录按[Session 结构](../guides/collaboration.md#session-layout-与目录结构)隔离保留。
- **附件与元数据**：运行中上传附件使用 `handle.attachment_store()`（关闭后拒绝写入）；独立构造的 `AttachmentStore::new(dir)` 与 `ArtifactManager::new(root)` 不关联运行时，仅用于调用方独占目录。对已创建且无活动写入者的目录，使用 `mink::runtime::session::ensure_metadata`（内部自行获取 `SessionLease`，请勿外层重复取锁）。运行中补全标题不会覆盖已有非空标题：

```rust
async fn on_first_prompt(
    handle: &mink::runtime::AgentRuntimeHandle,
    prompt: &str,
) -> anyhow::Result<()> {
    handle.backfill_session_title(prompt).await
}
```

若提示已写入历史，也可调用 `handle.ensure_session_title().await?` 从历史推导。

## 配置选项与运行时切换

### AgentOptions 配置速查

| 类别 | 方法 |
|------|------|
| Provider | `with_provider_options()`；快捷方法 `with_api_key()` / `with_base_url()` / `with_model()` |
| Generation | `with_generation_options()` |
| Context | `with_context_policy()`（含 `strategy`）；快捷方法 `with_context_strategy()` |
| Tools | `with_tool_options()`（`enabled_tools = None` 用默认集，空列表禁用全部） |
| Session | `with_session()` / `with_session_layout()` |
| Signal & Recovery | `with_signal_policy(SignalPolicy)` / `with_llm_recovery(LlmRecoveryPolicy)` |
| 联网与独立检索 | `with_web_options(WebOptions)` 配合 `with_web_retrieval(ResolvedRetrieval::new(url, key)?)`；经 `handle.effective_web()`、`web_commands()`、`excluded_tools()` 查询生效能力 |
| OpenAI 兼容 | `with_openai_reasoning_effort()` / `with_openai_tool_choice()` / `with_openai_extra_body()` / `with_openai_token_param()` / `with_openai_include_usage()` / `with_provider_http_timeout_secs()` |
| 多模态 | `with_image_input(ImageInputCapability)` / `with_vision_models(Vec<String>)` / `with_image_limits(ImageLimitsOverrides)` |
| 能力与 VFS | `with_mission_content()` / `with_selected_skills()` / `with_runtime_skill_content()` / `with_skill_discovery_policy()` / `with_read_only_file_system()` / `with_resource_session_id()` |
| PTC | `with_ptc()` / `with_ptc_mode()` / `with_ptc_backend()` / `with_ptc_python_executable()` / `with_ptc_timeout_secs()` / `with_ptc_max_timeout_secs()` / `with_ptc_max_parallel_sub_calls()` / `with_ptc_max_sub_calls_per_minute()` / `with_ptc_max_output_bytes()` / `with_ptc_max_message_bytes()` / `with_ptc_max_pending_calls()` / `with_ptc_stop_grace_ms()` / `with_ptc_runtime()` |
| 扩展与策略 | `with_plugin()` / `with_tool()` / `with_turn_policy()` / `with_post_init_hook()` / `with_prefix_source()` / `with_session_event_sink()` / `with_tool_execution_gate()` / `with_tool_output_filter()` / `with_model_request_hook()` / `with_on_closing()` / `with_teardown()` |
| 后端注入 | `with_llm_backend()` / `with_sandbox()` / `with_sandbox_python()` / `with_shell_backend()` / `with_python_backend()` |

### 命名配置与运行时重建

独立库 `mink-config` 的 `ConfigSources` 接受显式文件路径、配置对象与环境映射；启用 `config-file` 后可用 `mink::config_file` 与 `AgentOptions::with_provider_profile`。每个运行时只绑定一个后端，在线切换须在独立任务内串行执行：

1. 读取 `saved_provider()` 并解析、校验目标选项。
2. 空闲时调用 `prepare_restart()` 与 `shutdown_for_restart().await` 取得绑定原目录的 `SessionRestart` 凭证。直接调用后者遇到准入冲突时，从 `RestartError::Rejected { reason, runtime }` 取回运行时。丢弃错误也会丢弃其中的运行时。`RestartError::Shutdown` 表示已进入关闭流程。
3. 使用相同 ID 的 `SessionPolicy::Resume` 与凭证的 `start` 启动候选运行时，重新装配回调后调用 `commit_provider_selection().await`（启动成功后凭证即失效）。
4. 若装配或提交失败，调用候选运行时的 `discard_candidate(Some(&mut restart))` 换取回滚凭证并恢复旧配置。

切换后 `image_input()` 与 `current_image_input()` 反映当前模型动态能力，变化诊断见 `warnings()`。嵌入 `mink-server` 时，`Registry::with_llm_backend` 固定后端；若需支持 HTTP 切换端点，组合使用 `with_provider_document` 与 `with_provider_factory`（工厂在预检阶段构造客户端，不应主动发请求）。

## 扩展、后端注入与特殊场景

### PTC 嵌入

通过 `with_ptc_mode()` + 单项 `with_ptc_*()` 或 `PtcConfig::tool()` / `PtcConfig::exclusive()` 开启 Python PTC（`RunCode`）：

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

- 自定义 `AgentTool` 经 `ToolDefinition::with_ptc_exposure(...)` 控制暴露面：`Default`（随 `PtcMode`）、`DirectOnly`（即便 `Exclusive` 仍留直调 schema）、`ProgrammaticOnly`（开启 PTC 时仅在 `RunCode` 内暴露）。
- 替换执行环境时实现 `mink::runtime::ptc::PtcRuntime` 并通过 `with_ptc_runtime()` 注入；`mink::runtime::ptc` 同时导出 `CancellationToken`、`InterruptSignal`、`SubprocessPythonPtcRuntime`（及 `python-sandbox` feature 下的 `WasiPythonPtcRuntime`）与 `PtcConfig::resolve_run_spec()`。
- 实时卡片经 `AgentEventKind::ToolResult { presentation: Some(ToolPresentation::PtcRun(_)), .. }` 与 `SessionEvent::PtcDispatchStart` / `PtcDispatchEnd` / `PtcRunSummary` 投递。

### 沙箱

同进程 `AgentRuntime` 不会自动对当前宿主进程施加 OS 沙箱。需要完整进程级隔离时采用**隐藏 worker 模式**：业务服务 spawn 自身子进程，worker 先调用 `mink::runtime::reexec_in_sandbox()`（沙箱配置走 argv、任务数据在 re-exec 后经 stdin 读取，参考 `crates/mink-core/examples/web_api.rs`），再启动 `AgentRuntime`。

### 可插拔执行后端与文本工具协议

- **执行后端接缝**：`Bash` 与 `Python` 分别走 `mink::runtime::tools::ShellBackend`（默认 `ProcessShellBackend`，`with_shell_backend`）与 `PythonBackend`（默认 `ProcessPythonBackend`，`with_python_backend`），子代理与 `RunCode` 嵌套调用自动继承。`mink-server` 对应提供 `Registry::with_shell_backend` / `with_python_backend` / `with_ptc_runtime` / `with_image_input`，单点注入同时覆盖本机会话（`build_from_layer_for`）与远端目录执行器（`ExecExecutorPool` / `build_local_executor_options`，覆盖 Mode B 与 Session Mounts）：宿主后端始终以最高优先级覆盖 `.minkrc` 与环境变量，且远端执行器严格忽略共享目录内的项目 `.minkrc`、清空交互审批并按宿主 `agent_layer` 热更新代际平滑重建，便于移动端及无 `execve`/无系统 `python3` 的受限平台统一适配。
- **可分离式工具委托与无盘兼容（Cloud Brain + Local Executor）**：
  - 宿主可通过 `AgentOptions::with_tool_dispatcher(Arc<dyn ToolDispatcher>)` 按 Tool Call 粒度异步接管内置执行面工具（`Read`/`Write`/`Edit`/`Glob`/`Grep`/`Bash`/`Python`/`PythonSandbox`/`RunCode` 等），完整保留云端治理（`ToolExecutionGate`/`ToolEffectJournal`/`ToolOutputFilter`/`StormBreaker`/图片 v7 §4 校验与预算）；控制面工具（`Todo*`/`Plan*`/`SelectProjection`/`SubAgent`）与显式命中 `artifact://`/`skill://`/`rule://`/`session://`/`image://` 等资源 URI 的 `Read`/`Grep` 始终留在内核执行（`Grep` 缺省 `path` 正常走 `ToolDispatcher`），子代理自动继承。
  - `ToolDispatcher` 采用单边格式化契约：云端跳过磁盘 stat、JSON 有效性回读与重复头部拼接。本地执行节点可直接复用无 LLM、无会话文件的 `mink::runtime::tools::LocalToolExecutor`（保持本机 `FileSnapshotStore`、支持 `memo_epoch` 同步与 `strict_cwd_boundary` 路径边界防护）。
  - 云端无本地工作区盘场景可组合 `AgentOptions::with_local_workspace_discovery(false)`（跳过对逻辑 `cwd` 的本地 `AGENTS.md`/项目 skills 扫描）与 `SessionPolicy::Ephemeral`（进程独占受管临时目录，在 `shutdown()`、`Drop` 与启动失败回滚路径自动清理）。`SessionPolicy`、`SessionInfo` 与 `ToolOutput` 均已标记 `#[non_exhaustive]`。
- **文本工具协议与 Curator 终轮**：支持预构建请求体的 `LlmBackend` 可实现 `build_final_answer_body`，在 Curator 最后一轮保留工具定义并约束仅输出文本（默认沿用 `build_body`，运行时仍拦截工具调用）。自定义 `LlmBackend` 默认仅派发结构化工具调用；实现 `supports_wrapped_tool_calls() -> bool` 返回 `true` 可启用与内置 backend 相同的文本包装协议（正文支持独立 XML/bracket/DSML，reasoning 仅支持 DSML）。

### 移动端嵌入

- `mink_server::session::registry::Registry::new_with_user_layer(home, model, limit)?` 读取用户层配置：文件缺失回退默认层，存在但读取/解析失败时返回错误（FFI 宿主应转为启动错误）。
- `mink::runtime::ptc::BOOTSTRAP_PY` 提供进程内 Python 入口 `run_embedded(reader, writer)`：在独立命名空间加载源码并传入本次运行的二进制控制流，Rust 侧将对端交给 `drive_bootstrap`（也支持作为脚本经 `MINK_PTC_CTRL_FD` 传入借用 FD）。脚本通过 `workspace` 获取项目路径，内置 `open` 相对该目录解析，`print`/`sys.stdout`/`sys.stderr` 进入统一有界输出协议（`pathlib` 与原生扩展遵循宿主 cwd，调用时应传基于 `workspace` 的路径）；隔离与强杀由宿主负责。

## 跨轮目标与独立工作流

### Goal 驱动（`mink-goal`）

跨轮目标能力由独立 crate `mink-goal` 提供（不需要时可只依赖 `mink-core`）。接入方式为在 `AgentRuntime::start` 前安装 `GoalPlugin`，启动后挂载 `GoalEngine`：

```rust
let mut plugin = mink_goal::GoalPlugin::new();
plugin.install_into(&mut options);
let runtime = AgentRuntime::start(options).await?;
let goals = mink_goal::GoalEngine::attach(runtime.handle(), plugin)?;
```

- **草案与确认**：Rust 侧默认不自动驱动。宿主提交完整契约调用 `goals.draft(spec, duration_secs)`；由模型起草则调用 `goals.request_draft(spec, duration_secs)` 与 `goals.generate_draft(feedback).await`（精确版本修订用 `generate_draft_at` / `generate_draft_at_with_timeout`，陈旧版本直接拒绝）。向用户展示 ID/revision 与完整契约后调用 `goals.confirm(id, revision)`（带容量账本用 `confirm_and_start` / `resume_and_start` 传 `GoalRunLease`，无账本重启接续可用 `start_driver_and_run()`）。
- **审核、恢复与状态边界**：每轮正常结束后由 `GoalEngine` 调度只读审核子会话，再由原会话宿主 agent 调用 `GoalReview` 提交 `GoalHostConclusion`（显式白名单必须含 `GoalReview`），默认 completion basis 为 `agent_reviewed`。`GoalPlugin::with_verifier` 注册宿主检查器，`Human` 模式等待 `goals.approve` / `approve_async`。`GoalStatus::can_resume()` 与 `can_adjust_limits()` 限定控制边界：`failed` 后可显式 `resume` 重试（保留契约、iteration、用量与记录，不重置原期限；预算耗尽先 `update_limits`，未决副作用先 `reconcile_effects`；`phase=verifying` 恢复继续审核原候选）。`GoalSnapshot` 及 `GoalReviewSubmission`/`GoalContinueProposal`/`GoalRoundDecision`/`GoalReviewStage` 提供结构化观测，完整规则见 [Goal 契约](../reference/goals.md) 与 `crates/mink-goal/examples/goal.rs`。

### 独立工作流库（`mink-dag`）

实验性 crate `mink-dag` 可脱离 Agent Runtime 独立运行。宿主实现 `Driver`，经 `Graph::load` 加载模块化 TOML 或用 `Graph::new().node(...).compile(...)` 构建计划，构造 `Run::new(root, id, driver)` 并组合 `with_concurrency`/`with_deadline_ms`/`with_observer`/`with_reset`/`with_retry_confirmed` 执行 `Plan::run`。

- **观测与检查点**：返回报告包含全量 `instances` 与拓扑边，`Report::to_trace_json()` 输出自包含 `mink-dag-trace/v1`；`Observer`/`BroadcastObserver` 实时推送 `DagEvent`。运行目录持独占写入租约，检查点含日志偏移、前缀摘要、节点输出、指纹与产物索引，恢复逐块校验前缀后仅重放增量事件。文件/目录输出经 `mounts` 以只读副本挂载（拒绝符号链接与路径越界），宿主可经 `Driver::reusable` 补充复用判定。
- **内置驱动**：默认启用 `mink`（`MinkDriver`，支持 `with_worker_options` 注入一次性 `AgentOptions` 与 `attempt_trace` 装配离线 Trace）与 `command`（白名单 `CommandDriver`），纯调度宿主可关闭默认 feature；通过 `CompositeDriver::default().register("mink", MinkDriver::new(root, revision))` 组合注册。协议细节见 [mink-dag/v1](../reference/protocols.md)，离线测试见 `cargo test -p mink-dag` 与 `cargo test -p mink-dag --test pipeline`。

启动已开始后取消 `AgentRuntime::start` 或 `SessionRestart::start`，会触发关闭通知和逆序清理。已提交给后台线程的元数据写入仍持有租约直至结束。
