# 机器协议

> 适用版本：`v1.0.0-rc.1`（`mink-core` `1.0.0-rc.1` / `mink-dag` `0.2.0`）

Mink 的程序化与持久化协议规范：流式 `Event` 模型、Stream-JSON（`--print`）、Agent JSONL v3（`--agent-jsonl`）、会话事件日志（`events.jsonl`）、前端展示元数据与 `mink-dag/v1` 工作流协议。

## 流式事件模型（`Event`）

`Event` enum 是 Provider SSE 解析层向 `TurnExecutor` 输送流式响应的统一接口：

```rust
pub enum Event {
    Text(TextEvent),          // 文本内容
    Thinking(ThinkingEvent),  // 推理内容
    ToolCall(ToolCallEvent),  // 工具调用
    Usage(UsageEvent),        // Token 用量
    UsageUnavailable,         // 上游未上报 usage
    Stop(StopEvent),          // 停止原因
    Error(ErrorEvent),        // 错误
    Retry(RetryEvent),        // 重试信号
}
```

在 `--print` 等流式输出模式下，事件按行序列化为 JSON 输出到 stdout：

```json
{"type":"text","content":"Hello"}
{"type":"tool_call","name":"Read","id":"...","input":{"path":"/x"}}
{"type":"usage","input_tokens":100,"output_tokens":50,"cache_read_input_tokens":40}
{"type":"stop","reason":"end_turn"}
```

## Stream-JSON（`--print`）

```bash
mink -m flash --print "explain this"
```

stdout 每行输出一个 JSON 事件：

```json
{"type":"thinking","content":"Let me analyze..."}
{"type":"text","content":"Here is the explanation..."}
{"type":"tool_call","name":"Read","id":"...","input":{"path":"/x"}}
{"type":"tool_result","tool_use_id":"...","name":"Read","content":"...","status":{"state":"succeeded"},"result_kind":"file_read","artifacts":[]}
{"type":"usage","input_tokens":100,"output_tokens":50,"cache_read_input_tokens":20,"cache_creation_input_tokens":0,"kind":"agent"}
{"type":"stop","reason":"end_turn"}
```

进入运行期后的事件流以携带汇总用量的 `final` 事件收尾；配置或密钥等预运行错误在进入运行期前退出，仅输出错误诊断与非零退出码，不保证产出 `final`。常用 `jq` 提取示例：

```bash
mink -m flash --print "hello" | jq 'select(.type=="final") | {billing_turn_id, usage}'
mink -m flash --print "fix the bug" | jq 'select(.type=="text") | .content'
```

## Agent JSONL（`--agent-jsonl`）

SDK 专用 single-shot 协议：从 stdin 读取单个带版本号的 JSON 请求，向 stdout 输出事件流并以 `final` 结束。当前协议版本为 **3**，所有 `options` 分组均启用 `deny_unknown_fields`，不兼容 v2 扁平参数。

```bash
echo '{"version":3,"prompt":"scan this repo"}' | mink-core --agent-jsonl
```

- **配置隔离**：`--agent-jsonl` 不自动读取用户级或项目级 `.minkrc`，仅应用命令行显式传入的 `--config <toml>`（避免 SDK 调用产生额外文件 I/O）。命名端点也必须经由该显式配置提供：`mink --agent-jsonl --provider local` 可显式指定，`mink-core` 按会话记录、`MINK_PROVIDER` 或配置默认值解析；v3 stdin 不接受临时 URL 或密钥。

### Request

v3 保留现有字段的类型和含义。发送方只使用目标版本支持的选项，接收方忽略响应中不认识的可选字段。一次正常结束的协议交换以唯一的 `final` 收尾。进程异常退出且缺失终帧时，宿主不能推断任务成功。破坏性变更需要新的协议版本。

| 字段 | 类型 | 说明 |
|------|------|------|
| `version` | `u32` | 协议版本（当前为 `3`） |
| `prompt` | `string` | 用户输入（必填） |
| `session_id` | `string?` | 会话引用（alias / ID / 前缀 / title） |
| `mission` | `string?` | 内联 `MISSION.md` 正文（避免临时文件 I/O） |
| `options` | object | 分组配置选项，见下表 |

### Grouped options

| 分组 | 主要字段 | 说明 |
|------|----------|------|
| `provider` | `model`, `http_timeout_secs` | 模型别名或真实名；`http_timeout_secs` 为 HTTP 总超时秒数（`0` 表示不设，默认 7200） |
| `generation` | `max_tokens`, `max_turns`, `llm_*_timeout` | 生成长度、最大轮次与流式超时 |
| `context` | `max_context`, `context_compact_*`, `context_reserve_tokens`, `strategy` | 上下文窗口、压缩策略与选择投影（`max_context=0` 禁用自动压缩） |
| `tools` | `enabled_tools`, `tool_timeout`, `tool_timeout_max`, `sub_agent_timeout`, `sub_agent_max_depth`, edit/skill 字段 | 工具面与执行策略（`sub_agent_timeout > 0`，`sub_agent_max_depth` 为 `0..=3`） |
| `session` | `session_id`, `session_layout` | 会话引用与目录布局 |
| `output` | `verbose`, `stream_events` | 过程输出控制 |
| `signal` | `policy` | `off` / `evidence` / `state_ops` / `restart` / `full` |
| `recovery` | `format_window_size`, `format_max_errors`, `request_max_retries`, `request_timeout_secs` | 有界 LLM 恢复（缺省沿用 Rust 默认 10 / 3 / 3 / 不设，非法值拒绝） |
| `ptc` | `mode`, `backend`, `python_executable`, `timeout_secs`, `max_*`, `stop_grace_ms` | Python PTC 运行配置 |
| `web` | `client`, `native_search`, `native_read_url` | 仅布尔开关；`false` 可关闭宿主已启用能力，地址与密钥仅取自受信任配置 |

```json
{
  "version": 3,
  "prompt": "scan this repo and summarize",
  "session_id": "work-001",
  "options": {
    "provider": {"model": "flash", "http_timeout_secs": 0},
    "generation": {"max_tokens": 8192, "max_turns": 20},
    "context": {
      "max_context": 64000,
      "context_compact_pct": 65,
      "context_reserve_tokens": 12000
    },
    "tools": {
      "tool_timeout": 300,
      "tool_timeout_max": 600,
      "edit_mode": "hashline",
      "edit_enforce_seen_lines": false,
      "enabled_tools": ["Read", "Write", "Edit", "Grep", "Glob", "Bash"]
    },
    "recovery": {"format_window_size": 10, "request_max_retries": 3},
    "output": {"stream_events": false}
  }
}
```

### Events 与 Final

当 `options.output.stream_events = true` 时，过程事件（`thinking`/`text`/`tool_call`/`tool_result`/`usage`/`stop` 等）格式与 [Stream-JSON](#stream-json--print) 一致；为 `false` 时仅输出终态 `final`，SDK 从 `conversation.jsonl` 回读最后一条 assistant 消息补齐 `text`/`thinking`。

```json
{
  "type": "final",
  "version": 3,
  "status": "ok",
  "billing_turn_id": "turn-...",
  "session_id": "session-...",
  "session_ref": "work-001",
  "home": "/app/mink-home",
  "cwd": "/app/work",
  "events_path": ".../events.jsonl",
  "conversation_path": ".../conversation.jsonl",
  "artifacts_dir": ".../artifacts",
  "summary_path": ".../summary.txt",
  "usage_path": ".../usage.jsonl",
  "tool_call_count": 3,
  "tool_error_count": 0,
  "error": null,
  "usage_records": [],
  "usage": {"request_count": 1, "reported_request_count": 1, "unreported_request_count": 0, "attempt_count": 1, "tokens": {"input_tokens": 100, "cache_read_tokens": 0, "cache_creation_tokens": 0, "output_tokens": 50}}
}
```

- `usage` 与 `usage_records` 仅记录 token 与请求统计，不含费用字段。
- `status` 取值：`ok` / `failed` / `interrupted` / `max_turns_exceeded`。
- 失败且已分类时追加可选 `failure`（snake_case，成功时省略）：`request_timeout` / `request_retry_exhausted` / `provider_rejected` / `provider_stopped` / `context_overflow` / `context_unavailable` / `format_recovery_exhausted` / `max_turns_exceeded` / `signal_aborted` / `signal_handover` / `goal_budget_exhausted` / `persistence` / `internal`。

## 持久化事件与客户端元数据

### Session 事件日志（`events.jsonl`）

`events.jsonl` 使用 `mink::runtime::SessionEvent`（内部 `EventLog`）词汇表，每行一个带 `type` 标签与磁盘注入 `ts_ms`（Unix 毫秒时间戳；`--print` stdout 不注入）的 JSON 对象。`EventLog::ToolResult` 可附带 `started_at_ms` 与 `duration_ms`。`turn_final` 与 `turn_error` 均可带可选 `failure` 字段（旧记录无此字段仍可解码）；策略门控、输出脱敏与动态注入产生的 `policy_effect`（`EventLog::PolicyEffect`）属关键事件，工具阶段记录与 `_mink.policy_effect` 同步落盘。

宿主读取接口：

- `SessionReader::events` / `events_since(offset, max_events)`：只消费完整行，末尾半截行留在 `next_offset`；未知类型与坏 JSON 计入 `skipped`；偏移越界返回 `truncated = true, next_offset = 0`。
- `SessionReader::events_timestamped()` 返回 `TimestampedEvent { ts_ms, event }`；`usage_records()` 返回 `usage.jsonl` 列表。
- `SessionEventSink` 支持多订阅者与 `wants` 过滤，不依赖磁盘日志；压缩引擎的 `compaction_check`、`compact` 与摘要 usage 同样经此投递。

### Goal 事件兼容

Rust `AgentEventKind` 包含 `GoalUpdated` 与 `GoalFinished`，携带权威 `GoalSnapshot`，不改变单轮 `Final` 语义。目标边界消息在 `conversation.jsonl` 中标记 `_mink.internal`、`_mink.source = "goal_continuation"`，并携带 `_mink.goal`（`GoalContinuation`：`goal_id`/`contract_revision`/`iteration`）与 typed `_mink.goal_message`（`GoalMessage`：`kind`/`objective`/验收条目/约束/上次决策），宿主据此渲染目标卡片而不解析自然语言，也不生成伪造的人类输入回执。stream-json 日志追加派生 `goal_updated` 事件。Agent JSONL 与 Python SDK 不暴露 Goal 入口，活动目标期间独立提交返回 `busy`。

### 客户端输入与 `_mink` 元数据

- **人类输入协议**：Web 的任务、引导、图片上传及 Full/Inline TUI 的运行中 Enter 引导与 `/inputs`、`/resume`、`/withdraw` 均走 runtime 人类输入 Inbox 协议，不进入模型工具面。引导在完整工具交换提交后写入正式历史；图片上传仅存 session 传输副本并附绝对路径，捕获仍由 `Read` 完成。Web 的文件只读预览、剪贴板复制、轮次跳转、自动换行、目录筛选、首页导航、展示设置与手机阅读模式均属纯客户端交互，不发起模型工具调用、不改写 `conv_content` 或 Artifact 保护。
- **诊断与工具卡片**：诊断直接读取 `StatsSnapshot` 与可靠事件 `activity`，不从工具正文反推，缓存创建不计入缓存命中；Plan/Todo 仅显示权威资源快照。工具卡片按真实参数解码（Python/PythonSandbox 为 `script`/`script_file`，Replace 为 `edits[].old_text/new_text/all`，Plan/Todo 优先用 `ToolPresentation`），文件和命令正文不做通用 JSON 解码。SubAgent 记录在父会话工具结果中展示，其独立 session 不进入用户会话目录。
- **工具结果与批处理元数据**：批处理发生致命错误时，正式历史按调用 ID 配对并保持声明顺序，已派发但结果未知的调用保留失败状态及 `_mink.execution_outcome = "unknown"`（Goal 据此保留未决副作用）。正式工具结果 `_mink` 保留 `status`、`tool_name`、`result_kind`、`exit_code`、`presentation`、`artifacts`；正式用户消息 `_mink` 包含 `input_id`/`turn_id`/`guidance`/`attachment_ids`。所有 `_mink` 字段在模型请求转换时剥离；旧历史缺少 `ToolStatus` 时界面显示“状态未记录”，不从正文推测成功。

## Agent JSONL 字段索引

以下类型名直接对应公开 Rust 协议（`crates/mink-core/src/sdk_protocol.rs`）。`Option<T>` 表示可省略或为 `null`，各分组未知字段一律拒绝；`provider` 分组仅接受 `model` 与 `http_timeout_secs`，认证与端点由启动参数或环境提供。

### `SdkRequest`

| 字段 | Rust 类型 |
|---|---|
| `version` | `Option<u32>` |
| `prompt` | `String` |
| `session_id` | `Option<String>` |
| `mission` | `Option<String>` |
| `options` | `SdkOptions` |

### `SdkOptions`

| 字段 | Rust 类型 |
|---|---|
| `provider` | `SdkProviderOptions` |
| `generation` | `SdkGenerationOptions` |
| `context` | `SdkContextOptions` |
| `tools` | `SdkToolOptions` |
| `session` | `SdkSessionOptions` |
| `output` | `SdkOutputOptions` |
| `signal` | `SdkSignalOptions` |
| `recovery` | `SdkRecoveryOptions` |
| `ptc` | `SdkPtcOptions` |
| `web` | `SdkWebOptions` |

### `SdkProviderOptions`

| 字段 | Rust 类型 |
|---|---|
| `model` | `Option<String>` |
| `http_timeout_secs` | `Option<u64>` |

### `SdkGenerationOptions`

| 字段 | Rust 类型 |
|---|---|
| `max_tokens` | `Option<i32>` |
| `max_turns` | `Option<i32>` |
| `llm_first_event_timeout` | `Option<i32>` |
| `llm_idle_timeout` | `Option<i32>` |
| `llm_wait_heartbeat` | `Option<i32>` |

### `SdkContextOptions`

| 字段 | Rust 类型 |
|---|---|
| `max_context` | `Option<usize>` |
| `context_compact_pct` | `Option<u8>` |
| `context_reserve_tokens` | `Option<usize>` |
| `context_compact_tail_tokens` | `Option<usize>` |
| `context_compact_max_output_tokens` | `Option<i32>` |
| `context_compact_input_reduction` | `Option<bool>` |
| `strategy` | `Option<crate::config::ContextStrategy>` |

### `SdkToolOptions`

| 字段 | Rust 类型 |
|---|---|
| `tool_timeout` | `Option<i32>` |
| `tool_timeout_max` | `Option<i32>` |
| `sub_agent_timeout` | `Option<i32>` |
| `sub_agent_max_depth` | `Option<u32>` |
| `enabled_tools` | `Option<Vec<String>>` |
| `edit_mode` | `Option<crate::config::EditMode>` |
| `edit_fuzzy_match` | `Option<bool>` |
| `edit_fuzzy_threshold` | `Option<f64>` |
| `edit_enforce_seen_lines` | `Option<bool>` |
| `skills` | `Option<Vec<String>>` |
| `inline_skills` | `Option<Vec<SdkInlineSkill>>` |
| `skill_discovery_policy` | `Option<SdkSkillDiscoveryPolicy>` |

### `SdkSessionOptions`

| 字段 | Rust 类型 |
|---|---|
| `session_id` | `Option<String>` |
| `session_layout` | `Option<SessionLayout>` |

`project`、`home`、`direct` 会话集合不列出[尚未发布的初始化目录](../guides/collaboration.md#session-layout-与目录结构)，未发布目录也不能经 `Resume` 打开；`isolated` 仅操作指定目录。

### `SdkOutputOptions`

| 字段 | Rust 类型 |
|---|---|
| `verbose` | `Option<bool>` |
| `stream_events` | `Option<bool>` |

### `SdkSignalOptions`

| 字段 | Rust 类型 |
|---|---|
| `policy` | `Option<crate::config::SignalPolicy>` |

### `SdkRecoveryOptions`

| 字段 | Rust 类型 |
|---|---|
| `format_window_size` | `Option<usize>` |
| `format_max_errors` | `Option<usize>` |
| `request_max_retries` | `Option<u32>` |
| `request_timeout_secs` | `Option<u64>` |

### `SdkPtcOptions`

| 字段 | Rust 类型 |
|---|---|
| `mode` | `Option<crate::ptc::PtcMode>` |
| `backend` | `Option<crate::ptc::PtcBackendKind>` |
| `python_executable` | `Option<String>` |
| `timeout_secs` | `Option<u64>` |
| `max_timeout_secs` | `Option<u64>` |
| `max_parallel_sub_calls` | `Option<usize>` |
| `max_sub_calls_per_minute` | `Option<usize>` |
| `max_output_bytes` | `Option<usize>` |
| `max_message_bytes` | `Option<usize>` |
| `max_pending_calls` | `Option<usize>` |
| `stop_grace_ms` | `Option<u64>` |

### `SdkInlineSkill`

| 字段 | Rust 类型 |
|---|---|
| `name` | `String` |
| `description` | `String` |
| `content` | `String` |
| `exposure` | `Option<SdkCapabilityExposure>` |
| `revision` | `Option<String>` |

### `SdkFinal`

| 字段 | Rust 类型 |
|---|---|
| `type` | `&'static str` |
| `version` | `u32` |
| `status` | `SdkStatus` |
| `billing_turn_id` | `String` |
| `session_id` | `String` |
| `session_ref` | `String` |
| `home` | `String` |
| `cwd` | `String` |
| `events_path` | `String` |
| `conversation_path` | `String` |
| `artifacts_dir` | `String` |
| `summary_path` | `String` |
| `usage_path` | `String` |
| `tool_call_count` | `u32` |
| `tool_error_count` | `u32` |
| `error` | `Option<String>` |
| `failure` | `Option<TurnFailureReason>` |
| `usage_records` | `Vec<crate::session::usage::UsageRecord>` |
| `usage` | `crate::session::usage::UsageSummary` |

## 工作流协议（`mink-dag/v1`）

### 模块与图语义

- **模块结构**：声明 `schema`、`imports`（相对模块路径解析，禁止递归）、`inputs`、`nodes` 与 `outputs`。节点在 `action`、`graph`、`switch`、`join` 四种类型中选一；`graph` 配合 `map`/`key`/`limit`/`max_items` 展开单层有界集合。
- **表达式与条件**：输入可引用 `input.port`、`node.port`、`node.outcome` 或逐项上下文 `item`（`?` 后缀将缺失值映射为 `null`）；`when` 支持布尔引用、嵌套字段、前缀取反与 JSON 字面量相等比较；`after` 声明允许的前驱状态（`join` 仅用其键选成员）。可选挂载值缺失保留 `null`，已提供文件仍须过摘要校验。
- **Map、Join 与超时**：Map 按稳定键返回 `results` 与 `summary`，默认要求全成功，可通过 `min_success`/`min_ratio` 设定阈值、`on_failure = "partial"` 保留部分成功（非空集合全失败始终判失败）。Join 支持 `all_success`/`all_settled`/`min_success`（读 `minimum`）/`min_ratio`（读 `ratio`）。图与 Map 的 `on_timeout` 默认 `fail`，`partial` 允许保留输出，均标记 `timed_out`。外部副作用未确认时返回 `needs_reconciliation`，须宿主对账。

### 运行、观察者与内置驱动

- **运行与报告**：`Run` 描述运行目录、身份、驱动、并发上限、`deadline_ms`、`observer`、`reset` 与 `retry_confirmed`；命名池任务同时拿到全局与局部许可才执行，等待期间释放已持许可。任务 `Attempt` 含 `id`/`number`/`retry`/`dir`/`inputs`/`spec`/`cancel`，驱动返回 `ExecuteResult`（具名输出 + 通用 `metrics`，标准键 `driver`/`session_dir`/`sessions`/`usage`）；超时或取消清理宽限 2 秒。无论成功、超时、取消或报错均写检查点（记录已提交前缀与产物相对路径，日志校验运行身份、顺序与摘要链，`deadline_ms` 触发时已完成节点可续跑）。`Report` 含 `run_id`、`status`（`succeeded`/`partial`/`failed`/`timed_out`）、`timed_out`、墙钟区间与全量 `instances`（含 `kind`/`node_id`/`title`/`step_id = {map_id}.{相对路径}`/`item_key`/`reused`/耗时/`attempts`/`metrics`）；`Report::to_trace_json()` 输出自包含 `mink-dag-trace/v1`（含推导的有序 `edges`）。
- **观察者**：`Run::with_observer` 传入 `Observer`（内置 `BroadcastObserver` 扇出 `tokio::sync::broadcast`），同步接收 `DagEvent`（`run_started`/`attempt_started`/`attempt_finished`/`instance_settled`/`run_finished`）。缓存命中仅发 `instance_settled(reused = true)`，内部错误也以 `run_finished(failed)` 收尾；回调必须非阻塞，事件不含凭据、输入或产物内容。
- **内置驱动**：由 `mink` 与 `command` 两个默认 feature 隔离。`MinkDriver` 以 `isolated` 保留字选尝试目录，共享目录在 `retry > 0` 时将未完成输出归档至 `previous/<rel>`。`CommandDriver` 仅执行 `programs` 白名单可执行文件，`args` 逐参数替换 `{{inputs}}`/`{{attempt_dir}}` 不经 shell；子进程 `env_clear()` 后仅注入 `inherit_env` 与 `spec.env`；Unix 独立进程组取消时依次 SIGTERM/SIGKILL 并 `wait()` 回收（限 2 秒宽限内）；输出端口支持 `stdout_text`/`stdout_json`/`file:<相对路径>`（共享 cwd 已有文件首次 fail-closed，重试归档至 `attempt.dir/previous/<rel>`），stdout/stderr 各默认 16 MiB 上限（`with_max_output_bytes` 可调），超限排空管道后判失败并保留截断日志。

### 指纹、缓存与兼容性边界

- `title`、pool、超时与重试不计入 `Plan::fingerprint()`。
- `Outcome` 与检查点对缺少 `timing`/`metrics`/`reused` 的历史文件保持反序列化兼容；`reused` 仅属当次实例事实而不序列化进 `Outcome`，避免缓存命中改变下游输入字节。
- `results` 包含 `Outcome.timing`：显式 `reset` 重跑上游时，即便 `outputs` 相同，消费 `results` 的下游仍会因 `timing` 变化重算（消费 `join.summary` 或上游端口不受影响）；`map` 嵌入的嵌套 `Report` 运行字段恒为零值且不带 `instances`。
