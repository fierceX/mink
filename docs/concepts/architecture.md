# 架构与运行时

> 适用版本：`v1.0.0-rc.2`

Mink 的整体分层、核心模块职责、单轮执行数据流、并发与子代理模型、独立扩展包边界及关键不变式。性能基线与测量方法见[性能与验证](../development/performance.md)。

## 核心设计原则

- **单进程统一内核**：CLI、SDK 二进制、Rust 嵌入式宿主与 `mink-server` 共享同一套 `AgentRuntime` → `OrchActor` → `TurnExecutor` → `ToolRunner` 内核，无分叉实现。
- **机器协议优先**：`--print` 输出 Stream-JSON，`--agent-jsonl` 输出 Agent JSONL v3，均以结构化终态收尾。
- **只追加存储与可逆投影**：`conversation.jsonl` 永不改写；压缩、选择投影、Plan 与 Todo 状态通过独立权威文件与尾部追加事件表达，保护 `ImmutablePrefix` 前缀缓存。
- **统一输出与资源边界**：超长工具输出经 `ToolRunner::format_tool_result()` 落盘为 `artifact://<id>`；`Read` 统一承载本地文件、VFS 与 `ResourceRouter` 注册资源。
- **负反馈可靠性闭环**：工具失败、错误模式与编辑循环实时更新信念度 `B`，在提醒、警告与接管区间分层干预。

## 运行时分层

```text
crates/mink-cli/src/main.rs           ← mink 二进制入口
crates/mink-core/src/bin/mink-core.rs ← mink-core SDK 二进制（sdk-bin feature）
crates/mink-cli/src/cli/mod.rs        ← CLI 参数解析、配置合并、sandbox re-exec 与模式分发
  ▼
OrchActor (agent/orchestrator.rs)
  │  管理用户输入、模型切换、手动压缩、BeliefTracker 与活动模型
  ▼
TurnExecutor (agent/turn.rs)
  │  请求投影（每 round 一次）→ 压缩检查 → LLM 流式请求（attempt 重试）
  │  → Scavenge → 候选验收 → 工具执行 → 信号与格式窗口结算 → 决策 → 历史刷新
  ▼
┌─ LLM 层 ───────────────────────────────────────────────────────────┐
│ llm/{client,request,recovery,transport,image_projection}.rs        │
│ sse/{openai,toolcall}.rs  SSE 增量解析、tool_call 归一化与严格校验   │
└────────────────────────────────────────────────────────────────────┘
┌─ 工具、资源与能力层 ───────────────────────────────────────────────┐
│ tools/{catalog,surface,metadata,approval,semantic_capabilities}.rs │
│ tools/runner/   ToolExec 注册表、surface 门禁、StormBreaker、格式化 │
│ tools/{file,hashline/,replace,snapshot,search,vfs,bash,python}.rs  │
│ tools/{sandbox_python,plan,todo}.rs & ptc/* (Python PTC RunCode)   │
│ resources/* & capabilities/*  ResourceRouter / CapabilitySnapshot  │
└────────────────────────────────────────────────────────────────────┘
┌─ 信号、安全与持久化层 ─────────────────────────────────────────────┐
│ guard/{collector,evidence,storm}.rs  信号采集、轨迹证据与风暴抑制   │
│ agent/{belief,decision,recovery_policy}.rs  信念更新与分层干预      │
│ safety.rs / sandbox/  危险命令拦截与 nsjail/bwrap/sandbox-exec     │
│ session/{store,artifacts,stats,usage,prefix,plan,todo,image_cache} │
│ session/compaction/*  显式压缩、选择投影、输入降噪与应急 checkpoint │
└────────────────────────────────────────────────────────────────────┘
┌─ 宿主与表现层 ─────────────────────────────────────────────────────┐
│ runtime/*       mink::runtime / prelude / ext 稳定嵌入接口与 SPI    │
│ mink-cli ui/tui REPL 与 ratatui Full / Inline 双模式 TUI           │
│ mink-server     REST / SSE / 原子快照 / 内嵌 Web 工作台             │
└────────────────────────────────────────────────────────────────────┘
```

### 工具链、提示词与宿主边界

- **工具构造单链**：所有模型可见工具从唯一目录出发：`ToolCatalog -> ModelToolSurface -> ResolvedToolCapabilities -> PromptWorkflowResolver`，`AgentSharedContext` 与 `ToolContext` 共享同一份解析结果与能力绑定。
- **提示词分层装配**：`Core sections → allowlisted MISSION overrides → active tool fragments → resolved capability workflows → runtime/external sections → 校验工具引用 → render`。Plan、Todo 与 Goal 动态状态永不进入 `ImmutablePrefix`。
- **`mink-server` 容量账本**：`session/admission.rs` 维护全局 `max_running` 唯一容量账本（`Reserved` / `Running` / `Draining` 与 `PermitLease`），统一约束新 turn 与目标驱动。

## 单轮执行数据流与 SSE 解析

### TurnExecutor 主循环

`TurnExecutor::execute()` 接收一次用户输入，执行零到多轮 LLM 调用并返回 `TurnDecision`（`Stop` / `Interrupted` / `MaxTurnsExceeded` / `Failed(String)`）与 `Vec<TurnEffect>`：

```text
用户输入 → OrchActor.handle_user_input()（belief 衰减、重置 interrupt、解析活动模型）
  └── TurnExecutor::execute()
       ├── 重置 StormBreaker / Compactor / SignalProcessor / DecisionEngine
       ├── 写入正式 user 消息（或消费 Inbox）+ ensure_prefix()
       └── while turn < max_turns:
            ├── 安全边界消费当前 turn 引导 → auto + preflight 压缩检查
            ├── 构建本 round 唯一 RequestProjection（图片单次消费、转换、估算、fingerprint）
            ├── attempt 重试循环（共享 round deadline，每次 attempt 独立经 MeteredStream 结算 usage）
            ├── Scavenge 回收 thinking/text 中遗漏工具调用
            ├── 候选验收：拒答/截断/调用身份校验/完成确认（仅接受后持久化 assistant 消息）
            ├── ToolRunner::execute_all()（surface 门禁、StormBreaker、Plan 原地交接、SubAgent 收集）
            ├── finalize_deferred_results() 大小保护（超限落盘 artifact://）
            ├── ToolSignalProcessor 更新 belief → ConversationStore::add_tool_results() → 发射 ToolResult
            ├── 唯一 round 尾部结算格式恢复窗口（超限 → format_recovery_exhausted）
            └── DecisionEngine 决策（None / Inject / Abort）→ 刷新活跃投影 → 汇总 TurnOutcome
```

- **候选验收边界**：`interrupt` 优先结束；明确 provider 错误/拒答直接终态失败；`length`/`max_tokens` 废弃整份候选并追加截断诊断进入有界格式恢复；工具名/ID 缺失或重复时整批不执行并记一次格式错；无调用响应仅在 `end_turn`/`stop`/`done` 且正文非空时确认完成。
- **SSE 增量解析**：`OpenAIParser` 按 `index` 跨 chunk 聚合 `pending_calls`（`BTreeMap`），同时识别 `reasoning_content` 与 `reasoning`，缓存命中数按 `cached_tokens` → `prompt_tokens_details.cached_tokens` 顺序提取，通过 `saw_done`/`saw_usage` 保证终态事件只发一次。
- **LLM Backend 注入**：主代理、子代理与自动压缩共用同一 `Arc<dyn LlmBackend>`。`messages`/`tools`/`system_prompt` 以 `Arc` 只读共享；backend 可选声明 `supports_prebuilt_body() -> true` 复用预构建请求体。

## 子代理与并发模型

### SubAgent 隔离与并发

`SubAgentExecutor` 为每个子代理在父会话 `subagents/<id>/` 创建独立 `AgentSharedContext`：
- **独立模式（默认）**：空 isolated home，继承父能力快照、工具集、只读 VFS 与 `resource_session_id`，使用独立子 `agent_session_id`。
- **Fork 模式（`fork=true`）**：递归克隆父会话目录（跳过 `subagents/`，重置 `session.json`/`events.jsonl`/`stats.json`/`usage.jsonl`），继承对话历史、压缩状态、计划与 artifact 索引，但不继承父图片缓存。
- **并发与超时**：`SubAgentCoordinator` 批内并发上限 20（超出排队等待名额，不拒绝）；`sub_agent_timeout_secs` 从获得名额起算（覆盖 setup + run），单子代理超时不影响同批其他成员；结果按输入顺序回填，`thinking` 不进入父模型上下文，`diagnostic` 限 4096 字节。
- **深度限制**：`tools.sub_agent_max_depth` 默认 `1`（范围 `0..=3`）；达到上限时隐藏 `SubAgent` 并在运行时以 `SafetyBlocked` 拒绝。

### 异步边界与锁中毒策略

异步主循环运行于 Tokio Runtime，同步文件 I/O 与子进程执行通过 `spawn_blocking` 隔离；全局退出用 `CancellationToken`（子代理通过 `linked_child_token` 单向继承），当前轮中断用 `AtomicBool`（SSE 流 25ms 检查窗口内停止并回收子进程）。

锁按中毒后是否可重建分类处理，不盲目恢复也不以 `unwrap()` 替代恢复策略：

| 类别 | 代表位置 | 中毒行为 |
|---|---|---|
| 可重建缓存 | `read_memo`、`snapshots`、`immutable_prefix`、子代理显示缓冲 | 取回数据继续（可由源重建） |
| 线程独占（无锁） | event-log `WriterState` | 仅 writer 线程读写，跨线程只读 `FlushAck` |
| 权威内存状态 | `TodoStore.state`、`Registry.active` | **写路径 fail-closed**：闩锁 session 或返回 `Internal` 要求重启 |
| 文件事务串行化 | `PlanStore.transition_lock` | 取回继续，真相由磁盘 journal 重放保证 |

### 跨轮目标编排（GoalRunner）

`GoalRunner` 在 `TurnExecutor` 之外按 `IterationKey`（goal/iteration/turn）协调迭代：每轮正常结束后经固定只读子会话执行两阶段独立审核（轻量继续与完整证据审核分离，同一剩余要求连续三轮升级检查），再由宿主 Agent 在原会话内部提交轮调用 `GoalReview` 落盘结论（不消耗 Goal 执行轮数，不消费人类引导）。所有阶段共用 600 秒验收上限与绝对 Goal 期限；审核或提交失败时保留候选供显式重试。完整状态机见[Goal 契约](../reference/goals.md)。

### 可分离式工具执行与无盘兼容

- **`ToolDispatcher` 接缝**：宿主可通过 `AgentOptions::with_tool_dispatcher` 按 Tool Call 粒度异步委托内置执行面工具（`Read`/`Write`/`Edit`/`Glob`/`Grep`/`Bash`/`Python`/`PythonSandbox`/`RunCode`），完整保留云端治理门控、图片 v7 §4 校验与批次预算，子代理自动继承；控制面工具（`Todo*`/`Plan*`/`SelectProjection`/`SubAgent`）及 `Read`/`Grep` 显式命中的云端会话资源 URI（`artifact://`/`skill://`/`rule://`/`session://`/`image://` 等）始终留在内核执行（`Grep` 缺省 `path` 正常走委托）。委托通道遵循单边格式化契约，避免双边重复截断或磁盘回读。
- **`LocalToolExecutor` 与无盘模式**：`mink::runtime::tools::LocalToolExecutor` 以无 LLM、无会话文件的方式直接复用内核原生工具实现（含 hashline `FileSnapshotStore`、`memo_epoch` 同步与 `strict_cwd_boundary` 路径边界防护）。无本地工作区盘的服务端可组合 `AgentOptions::with_local_workspace_discovery(false)` 与 `SessionPolicy::Ephemeral`（进程独占受管临时目录，在 `shutdown()`、`Drop` 与启动失败回滚路径可靠清理）。

## 独立扩展 Crate 与互控边界

| Crate | 职责边界 |
|---|---|
| `mink-config` | 分层 `.minkrc` / 命名端点 / 检索配置解析与校验 |
| `mink-goal` | 跨轮目标引擎，经 `mink::runtime::ext` SPI 接入，纯 `mink-core` 零开销 |
| `mink-rim` | 基于内核可逆接缝的可选声明式微内核外壳与两段式 `RuntimeAssembler`（失败异步 LIFO 回滚） |
| `mink-mcp` | 基于 `rmcp` 的独立 MCP 客户端（`McpHub`/`McpPlugin`，SHA-256 信任钉扎与 `auto` 暴露） |
| `mink-trace` | 零运行时依赖的只读离线 Trace 装配器与 Perfetto/OTLP/HTML 导出器 |
| `mink-dag` | 独立持久化 DAG 调度引擎，内置 `MinkDriver` 与白名单 `CommandDriver` |
| `mink-peer` / `mink-relay` | Ed25519 RPK TLS 1.3 双向认证、`mink-mux/1` 多路复用、mDNS/中继自动回切与盲转发中继 |

## 核心不变式矩阵

| 领域 | 关键不变式 | 维护位置 |
|---|---|---|
| 前缀与缓存 | `ImmutablePrefix` 经完整依赖 fingerprint 校验，漂移即重建；压缩摘要、Plan/Todo/Goal 永不进入不变前缀 | `agent/prefix.rs`、`session/prefix.rs` |
| 历史与压缩 | `conversation.jsonl` 只追加不改写；压缩边界绝不拆分 tool call/result 配对；同轮压缩受严格净降门控 | `session/store.rs`、`session/compaction/` |
| 请求投影 | 每物理请求仅构建一次 `RequestProjection`；auto 压力由同指纹/代际 provider usage 校准，preflight 保守本地估算 | `llm/request.rs`、`llm/client.rs` |
| Plan 与 Todo | `plan-transaction.json` 协调落盘与历史追加；`todos.json` 原子替换后才更新内存 revision；历史领先文件 fail-closed | `session/{plan,todo}.rs` |
| 图片与 Artifact | `conversation.jsonl` 仅存 `image://` 引用，单次消费且批次配额从 0 重置；子代理不继承父图片缓存；Artifact 独占创建 | `llm/image_projection.rs`、`session/{image_cache,artifacts}.rs` |
| 工具与安全 | `ModelToolSurface` 与 `ToolRunner` 共享解析结果；注册资源先于 VFS，未知 scheme fail-closed；VFS 隐藏 `Edit`；`ToolDispatcher` 强制保留控制面与云端资源 URI | `tools/{surface,runner/,vfs}.rs`、`runtime/local_executor.rs` |
| 信号与终端 | 每用户输入衰减 belief 并重置 StormBreaker/cooldown；Inline TUI 仅将连续 sealed 前缀写入 scrollback 一次 | `agent/{orchestrator,turn}.rs`、`mink-cli/src/tui/` |
