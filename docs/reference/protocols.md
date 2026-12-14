# 机器协议

> 更新日期：2026-12-14

Stream-JSON 与 Agent JSONL v3。

## Protocol 事件

`Event` enum 是流式响应的统一接口：

```rust
pub enum Event {
    Text(TextEvent),          // 文本内容
    Thinking(ThinkingEvent),  // 推理内容
    ToolCall(ToolCallEvent),  // 工具调用
    Usage(UsageEvent),        // Token 用量
    UsageUnavailable,        // 上游未上报 usage
    Stop(StopEvent),          // 停止原因
    Error(ErrorEvent),        // 错误
    Retry(RetryEvent),        // 重试信号
}
```

事件由 SSE parser 产生，由 `TurnExecutor` 消费。stream-json 模式下，事件也被序列化为 JSON 行输出到 stdout：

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

每行一个 JSON 事件：

```json
{"type":"thinking","content":"Let me analyze..."}
{"type":"text","content":"Here is the explanation..."}
{"type":"tool_call","name":"Read","id":"...","input":{"path":"/x"}}
{"type":"tool_result","tool_use_id":"...","name":"Read","content":"...","status":{"state":"succeeded"},"result_kind":"file_read","artifacts":[]}
{"type":"usage","input_tokens":100,"output_tokens":50,"cache_read_input_tokens":20,"cache_creation_input_tokens":0,"kind":"agent"}
{"type":"stop","reason":"end_turn"}
```

运行期事件流以 `final` 事件结束，`final` 携带用量信息；预运行失败（配置、密钥等）在进入运行期前退出，可能没有 `final`，只有错误诊断与退出码。

```bash
mink -m flash --print "hello" | jq 'select(.type=="final") | {billing_turn_id, usage}'
```

JQ 下游处理：

```bash
mink -m flash --print "fix the bug" | jq 'select(.type=="text") | .content'
```

## Agent JSONL（`--agent-jsonl`）

SDK 专用 single-shot 协议：stdin 读入一个 versioned JSON request，stdout 输出事件流，
最后以 `final` 结束。协议版本为 **3**；v3 的 `options` 各分组对未知字段直接拒绝
（`deny_unknown_fields`），不兼容 v2 的扁平 options。

```bash
# 最小请求
echo '{"version":3,"prompt":"scan this repo"}' | mink-core --agent-jsonl
```

### Request

| 字段 | 类型 | 说明 |
|------|------|------|
| `version` | `u32` | 协议版本（当前 `3`） |
| `prompt` | `string` | 用户输入（**必需**） |
| `session_id` | `string?` | session 引用（alias / id / 前缀 / title） |
| `mission` | `string?` | MISSION.md 内联内容（避免临时文件 I/O） |
| `options` | object | 见下 |

### Grouped options

| 分组 | 主要字段 | 说明 |
|------|------|------|
| `provider` | `model`, `http_timeout_secs` | 模型名（别名或真实名）；`http_timeout_secs` 为 provider HTTP 请求总超时（秒，`0` = 不设，默认 7200） |
| `generation` | `max_tokens`, `max_turns`, `llm_*_timeout` | 生成和流超时 |
| `context` | `max_context`, `context_compact_*`, `context_reserve_tokens` | 上下文与压缩；`max_context=0` 禁用自动压缩 |
| `tools` | `enabled_tools`, `tool_timeout`, `tool_timeout_max`, `sub_agent_timeout`, `sub_agent_max_depth`, edit 和 skill 字段 | 工具 surface 与执行策略；`sub_agent_timeout` 必须 >0，`sub_agent_max_depth` 为 0..=3 |
| `session` | `session_id`, `session_layout` | session 引用与布局 |
| `output` | `verbose`, `stream_events` | 输出策略 |
| `signal` | `policy` | `off` / `evidence` / `state_ops` / `restart` / `full` |
| `recovery` | `format_window_size`, `format_max_errors`, `request_max_retries`, `request_timeout_secs` | 有界 LLM 恢复；全部可选，缺省保留 Rust 默认（10 / 3 / 3 / 不设），非法值拒绝 |

示例：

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

### Events

过程事件（`stream_events=true` 时输出）：`thinking` / `text` / `tool_call` /
`tool_result` / `usage` / `stop` 等，格式与 [Stream-JSON](#stream-json--print) 一致。

### Final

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

> `usage` 不包含 `cost` 字段；`usage_records[].cost_nano_cny`
> 为兼容字段，已上报记录为 `0`、未上报记录为 `null`。

失败时 `final` 追加可选 `failure`（snake_case code，失败且已分类时出现；成功时省略）：
`request_timeout` / `request_retry_exhausted` / `provider_rejected` / `provider_stopped` /
`context_overflow` / `context_unavailable` / `format_recovery_exhausted` / `max_turns_exceeded` /
`signal_aborted` / `signal_handover` / `goal_budget_exhausted` / `persistence` / `internal`。

`status` 取值：`ok` / `failed` / `interrupted` / `max_turns_exceeded`。
`request.options.stream_events=false` 时只输出此 `final`；SDK 侧从
`conversation.jsonl` 回读最后一条 assistant 消息补齐 `text` / `thinking`。

`--agent-jsonl` 模式不会读取用户级/项目级 `.minkrc`，但仍应用同一命令行传入的
`--config <toml>`，避免 SDK 调用产生额外文件 I/O。命名端点也必须通过这份显式配置提供。
`mink --agent-jsonl --provider local` 可显式选择，`mink-core` 使用会话记录、`MINK_PROVIDER` 或配置默认值。
端点选择不增加 v3 请求字段，标准输入不能传入临时 URL 或密钥。

### Session events（`events.jsonl`）

`events.jsonl` 的词汇表以 `mink::runtime::SessionEvent`（内部 `EventLog`）公开，每行一个
`type` 标签的 JSON 对象。宿主用 `SessionReader::events` / `events_since(offset, max_events)`
读取：只消费完整行，末尾半截行留在 `next_offset`；未知类型与坏 JSON 计入 `skipped`；
偏移超出文件时 `truncated=true`、`next_offset=0`。`SessionEventSink` 支持多订阅者与作用域路径隔离（`wants` 可过滤），不依赖磁盘日志；压缩产生的 `compaction_check`、`compact`
与摘要 usage 也经该出口。策略门控、输出脱敏与模型请求前动态注入产生的 `policy_effect`（`EventLog::PolicyEffect`）属关键事件，其中工具阶段记录与工具结果 `_mink.policy_effect` 同步落盘。

磁盘 `events.jsonl` 的每一行额外注入 `ts_ms`（Unix 毫秒时间戳；`--print` 的 stream-json stdout 不变）。`EventLog::ToolResult` 可带可选 `started_at_ms` 与 `duration_ms`（工具开始时刻与耗时）。`SessionReader` 另有两个只读入口：`events_timestamped()` 返回 `TimestampedEvent { ts_ms, event }`，`usage_records()` 返回 `usage.jsonl` 的 `UsageRecord` 列表。

`turn_final` 与 `turn_error` 均可带可选 `failure`（同上 code 集）；旧记录没有该字段仍可解码。
其余事件字段（`llm_recovery` 的 `category`/`terminal`、`turn_error` 的 `category`、
`compaction_check`、`signal` 等）保持既有稳定字符串语义。

## Web 输入与展示元数据

Web 的任务、引导和图片上传属于 runtime 人类输入协议，不是模型工具。Plan/Todo 仍只能经现有公开工具修改。引导在完整工具调用/result 交换之后加入正式历史；图片上传仅存 session 传输副本并附绝对路径，模型图片捕获仍走 `Read`。

Full/Inline TUI 也使用此 Inbox 协议，运行中 Enter 提交引导，`/inputs`、`/resume ID`、`/withdraw ID` 是本地人类输入管理命令，不进入模型 tool surface。图片仍随绝对路径请求交给 `Read`，没有第二套图片入口。

Web 文件详情的加载、返回目录与上一级属于只读预览交互，不发起模型工具调用；当前磁盘正文与历史工具输出分别展示，失败保留明确错误。输入区图片/发送图标、轮次跳转和 Reka UI 菜单均属于客户端控件，不改变工具执行协议。

诊断展示直接读取 runtime `StatsSnapshot` 和可靠事件 activity，不从工具正文反向解析；缓存创建不计入缓存命中，Plan/Todo 仅显示权威资源快照，统计与任务详情均不增加模型工具。

对话和路径的复制仅使用客户端剪贴板，不调用模型工具或 server；优先 Clipboard API，失败后使用选区复制兼容路径，实际成功后才确认。

工具卡片解码的是实际调用参数：Python/PythonSandbox 使用 `script`/`script_file`，Replace 使用 `edits[].old_text/new_text/all`；Plan/Todo 结果优先使用 `ToolPresentation` 的正式结构。原始参数/结果保留折叠入口，文件和命令的正文不做通用 JSON 解码，Artifact 输出保护不变。

轮次选择是客户端限高纵向菜单，键盘或点击只改变阅读位置，不创建模型请求或改变工具执行顺序。

自动换行只改变客户端的代码、工具输出和文件预览排版；完整原始文本及换行、工具参数、`conv_content`、Artifact 保护和复制内容均不改写。

目录筛选只匹配已发现的项目/会话元数据，不调用 Grep、Read 或模型工具，也不改变当前会话。

首页导航只断开当前视图订阅并清除会话地址参数，后台执行与工具状态不变。

顶栏菜单的设置面板只修改浏览器展示偏好，不发起模型工具调用，不重启或停止任务。

手机阅读模式只隐藏客户端操作栏，不调用 interrupt/close、不卸载会话或丢弃草稿；运行中保留停止控件，待处理/失败输入和附件优先显示。内层工具输出滚动不得触发外层操作栏隐藏。

SubAgent 的执行记录仍在父会话工具结果中展示；其独立 session（含恢复子代理）不进入 Web 用户会话目录。

批处理发生致命错误时，正式历史按调用 ID 配对并保持声明顺序。已派发但结果未知的调用保留失败状态及 `_mink.execution_outcome="unknown"`。Goal 遇到此标记保留未决副作用，旧记录沿用既有状态判定。

正式工具结果 `_mink` 保留 `status`、`tool_name`、`result_kind`、`exit_code`、`presentation`、`artifacts` 及既有状态元数据，供 Web 历史与实时展示统一。正式用户消息 `_mink` 包含 input_id / turn_id / guidance / attachment_ids。所有 `_mink` 在模型请求转换时剥离；`format_tool_result()` 与 conversation 的 conv_content 优先规则保持不变。旧历史缺少 ToolStatus 时界面显示“状态未记录”，不从正文推测成功。

## Agent JSONL 字段索引

类型名对应公开 Rust 协议；Option 表示字段可省略或为 null，分组未知字段拒绝。SDK 的 provider 分组只接受 model/http_timeout_secs；认证与端点由启动参数/环境提供。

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

`options.web` 只接受 `client`、`native_search`、`native_read_url` 三个可选布尔值。false 可关闭宿主已启用的能力。地址和密钥仅从受信任配置读取。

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

`project`、`home`、`direct` 的会话集合不列出[尚未发布的初始化目录](../concepts/state-and-context.md#session-结构)。`isolated` 只处理指定目录。未发布目录不能通过 `Resume` 打开。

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

`failure` 省略表示无失败分类（成功或未分类）。

## Goal 事件兼容

Rust AgentEventKind 增加 GoalUpdated/GoalFinished，携带权威 GoalSnapshot；每轮 Final 语义不变。目标边界消息在 conversation 标记 `_mink.internal`、`_mink.source=goal_continuation`，并同时携带 `_mink.goal`（GoalContinuation：goal_id/contract_revision/iteration）与 typed `_mink.goal_message`（GoalMessage：kind/objective/验收条目/约束/上次决策），宿主据此渲染目标卡片，不解析模型可见句子；不生成伪造的人类输入回执。stream-json 日志追加 goal_updated 派生事件。Agent JSONL/Python 不增加 Goal 入口或自动驱动，活动目标期间独立提交返回 busy。

## mink-dag/v1

模块声明 schema、imports、inputs、nodes 和 outputs。导入相对模块路径解析，禁止递归。节点在 action、graph、switch、join 中四选一。graph 配合 map、key、limit 和 max_items 展开单层有界集合。输入引用 input.port、node.port、node.outcome 或逐项上下文 item，问号后缀将缺失值映射为 null。when 支持布尔引用、嵌套字段、前缀取反和与 JSON 字面量的相等比较。after 声明允许的前驱状态，Join 只使用其键选择成员。

Map 按稳定键返回 results 和 summary。默认要求全部成功，显式 min_success、min_ratio 规定阈值，on_failure 取 partial 时可保留部分成功，非空集合全失败始终失败。Join 支持 all_success、all_settled、min_success 和 min_ratio，后两者分别读取 minimum、ratio。图与 Map 的 on_timeout 默认为 fail，partial 允许保留输出，两种模式都记录 timed_out。外部副作用未确认时返回 needs_reconciliation，宿主须对账。

任务专属 spec 由驱动校验。Attempt 包含 id、number、retry、dir、inputs、spec 与 cancel。驱动返回 `ExecuteResult`：声明的具名输出加通用 `metrics`，标准键为 driver、session_dir、sessions 与 usage。超时或取消先通知驱动，清理宽限为两秒。宿主应检查报告中的分支状态和诊断。日志按运行身份、顺序与摘要链校验，检查点记录已提交前缀和产物相对路径。

运行由 `Run` 描述：运行目录、身份、驱动、并发上限、`deadline_ms`、`observer`、`reset` 与 `retry_confirmed`。报告同时给出 `run_id`、`status`（succeeded/partial/failed/timed_out）、`timed_out`、墙钟区间和全量 `instances`。实例携带 `kind`（task/graph/map/switch/join）、`node_id`、`title`、`step_id`、`item_key`、`reused`、耗时、本次运行的 `attempts` 与驱动 `metrics`；`step_id` 为 `{map_id}.{相对路径}`，同一逻辑步骤在各 item 间稳定。无论成功、超时、取消还是报错，运行结束都写检查点。`deadline_ms` 触发时已完成节点仍可续跑；`Report::to_trace_json()` 输出 `mink-dag-trace/v1` 自包含文档，含实例与由依赖推导的有序 `edges`。

观察者与驱动解耦。宿主向 `Run::with_observer` 传入 `Observer`（内置 `BroadcastObserver` 扇出 `tokio::sync::broadcast`），同步收到 owned `DagEvent`：`run_started`、`attempt_started`、`attempt_finished`、`instance_settled`、`run_finished`。缓存命中只发送 `instance_settled` 且 `reused` 为 true；内部错误也会以 `run_finished`（failed）收尾。回调必须非阻塞，事件不含凭据、输入或产物内容。

可选挂载值缺失时保留 null，已提供的文件仍须通过摘要校验。命名池任务同时取得全局和局部许可后才开始执行。等待另一项资源时释放已经取得的许可。MinkDriver 使用 isolated 保留字选择尝试目录，显式共享目录在 retry 大于零时将未完成输出归档至 previous 下的原相对路径。

内置驱动由 feature 隔离：`mink` 提供 MinkDriver，`command` 提供 CommandDriver，默认两者都开启。CommandDriver 只执行宿主显式注册的可执行文件：`program` 必须命中 `programs` 白名单，`args` 逐参数替换 `{{inputs}}` 与 `{{attempt_dir}}` 且不经过 shell；子进程先 `env_clear()`，仅注入 `inherit_env` 白名单与 `spec.env`；Unix 下每次尝试独立进程组，取消时依次发送 SIGTERM/SIGKILL 并 `wait()` 回收整组。输出端口为 `stdout_text`、`stdout_json` 与 `file:<相对路径>`：端口名与相对路径在 `validate` 阶段校验；共享 cwd 下已存在的 file 目标在首次执行时 fail-closed，重试时归档到 `attempt.dir/previous/<rel>`；stdout/stderr 各有内存上限（默认 16 MiB，`with_max_output_bytes` 可调），超出后继续排空管道防止子进程阻塞，然后以 `stdout|stderr exceeds N bytes` 判失败并保留截断日志；取消回收（进程组终止、stdin 与输出排空）限制在运行时两秒宽限内。

`title` 只用于展示，与 pool、超时、重试一样不计入 `Plan::fingerprint()`。`Outcome` 与检查点对旧版记录保持反序列化兼容：缺少 timing、metrics、reused 的历史文件照常恢复。`reused` 是本次运行的实例事实，不序列化进 `Outcome`：`join`/`map` 的 `results` 嵌入上游 `Outcome`，持久化该标记会让缓存命中改变下游输入字节并导致无意义重算。

边界：`results` 仍包含 `Outcome.timing`。显式 reset 重跑上游、即使 outputs 相同，消费 `results` 的下游也会因 timing 变化而重算；消费 `join.summary` 或上游端口不受影响。`map` 嵌入的嵌套 `Report` 运行字段恒为零值、不带 instances。
