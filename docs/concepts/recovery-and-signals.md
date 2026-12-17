# 恢复与信号

> 适用版本：`v1.0.0-rc.1`（`mink-core` `1.0.0-rc.1`）

Mink 的三层可靠性机制：LLM 有界自愈、工具调用维修流水线与信号驱动的贝叶斯信念反馈回路。

## 概述

Agent 在真实环境中会面临三类截然不同的故障，Mink 分别在对应边界处理，避免混为一谈：

1. **传输与上游响应故障**：网络断开、429/502、流式超时、截断输出或上下文溢出——由 **LLM 有界自愈**在逻辑请求与 round 边界处理。
2. **协议与调用格式故障**：碎片化 JSON、非标准包装（DSML/XML/Bracket）、非法参数或重复调用风暴——由 **工具调用维修流水线**在 SSE、Scavenge 与 `ToolRunner` 边界拦截并反馈，绝不污染信念度。
3. **任务执行质量退化**：命令持续失败、编译/测试报错、盲写编辑循环——由 **信号驱动的信念系统**量化为信念度 `B`，在提醒、警告与接管区间分层干预。

## LLM 请求限制与有界自愈

### 内置流式客户端的资源限制

内置 OpenAI 兼容客户端对每次物理响应累计计量：

- 含 SSE 控制行与心跳在内的传输正文上限 **64 MiB**（原有 1 MiB 无换行缓冲保护仍适用）。
- 单次响应工具调用数上限 **1024** 次；现代与旧式函数调用参数片段累计上限 **8 MiB**。

达到边界仍可接受，超过任一上限立即终止请求、丢弃候选且不自动重试（上述限额不代表进程 RSS 上限；自定义 `LlmBackend` 需自行约束输入规模）。

### 供应商拒绝与上下文收缩

- 仅当主请求尚未产生任何可见输出时，才允许按上下文超限收缩并重试。
- HTTP 认证、权限、限流与服务端错误优先依据状态码分类；状态码缺失或为 400/413/422 时识别结构化超限码，仅在无具体错误码时兼容旧服务的超限文本。
- 显式请求期限必须可由平台单调时钟表示，配置阶段拒绝越界值。

### 四种处置路径

有界自愈只引入两个轻量状态对象（turn 内格式窗口、logical request 内重试计数与退避状态），复用现有 `LlmBackend`、`TurnExecutor`、`Retry` 事件与 usage 记录：

1. **接受**：完整响应或确定性兼容（合法调用配 `stop`、旧式 `function_call`、已支持的 `data:` 变体或缺少 `[DONE]` 但已含 `finish_reason`）。
2. **反馈并继续**：工具参数或调用格式错误、不可用输出——写入失败工具结果或一次受限内部诊断供下一 round 纠正，包括 `invalid tool arguments`（serde 严格规则不放宽）、`<tool-call-format-error>`（整批身份不可配对）、`<output-truncated>`（`length`/`max_tokens` 候选整体废弃）、`<incomplete-response>`（空正文或未知 stop）。
3. **重试当前请求**：502/429/连接重置/首事件与 idle 超时（不占格式窗口）以及 SSE 损坏/异常 EOF（占 1 个格式错）。使用固定投影重试、每次恰发一条 `Retry`、可取消退避且尊重 `Retry-After` 作为最早重试时间。
4. **终态结束**：永久拒绝、恢复耗尽、取消或不可恢复本地故障，使用稳定错误前缀（`format_recovery_exhausted`、`request_retry_exhausted`、`request_timeout`），绝不返回空成功。

### 终态失败原因（`TurnFailureReason`）

`TurnOutcome.failure`（同步写入 `TurnFinal`、`TurnError` 与 `SdkFinal`）是宿主重试与告警的唯一稳定分类，仅源自强类型错误标签而非错误文本（取消 `Interrupted` 与成功轮均省略 `failure`）：

| `failure` 值 | 触发来源 |
|---|---|
| `request_timeout` | 整次逻辑请求的绝对期限耗尽（主请求与压缩摘要共享期限） |
| `request_retry_exhausted` | 可重试失败或首事件/idle 超时耗尽重试预算 |
| `provider_rejected` | 永久拒绝、鉴权失败、schema 或参数拒绝 |
| `provider_stopped` | Provider 返回 `error`/拒绝等终态 stop |
| `context_overflow` | 无可见输出的 context overflow 经收缩后仍失败 |
| `context_unavailable` | 摘要与应急 checkpoint 均无法将请求压入输入预算 |
| `format_recovery_exhausted` | 格式窗口耗尽（含损坏流或不可配对调用） |
| `max_turns_exceeded` | 达到 `max_turns`（同时置 `TurnStatus::MaxTurnsExceeded`） |
| `signal_aborted` | 可靠性策略中止且未触发 handover |
| `signal_handover` | 可靠性策略交由用户或宿主接管 |
| `goal_budget_exhausted` | Goal 审核或执行预算耗尽 |
| `persistence` | 会话状态发布、目录同步失败或持久化闩锁 |
| `internal` | 无强类型来源的内部错误 |

### 关键设计边界

- **格式窗口按 round 计**：一个 round 内多个坏参数调用或多次损坏流仅计 1 次 `true`；预判（`would_exceed`）不修改窗口，提交仅在唯一 round 尾部完成（先结算窗口、再执行分支决策、最后重载已提交历史）。
- **参数错与请求重试严格分离**：坏参数不会原样重发同一请求，502 不会通过给模型追加提示恢复；已知格式调用不消耗恢复首步守卫，也不触发信念下降或重启。
- **不执行不确定词法修复**：截断 JSON 仅附带 parse error 与原始参数摘要交由模型重发，不猜测补全；内置 backend 一次调用严格对应一次物理请求，重试收敛于 runtime attempt 循环。
- **统一绝对期限**：建流、流消费与退避共享同一个 `request_timeout_secs` deadline；首事件与 idle 超时仅由真实进度推进，`Retry` 不延长 idle，失败 attempt 重试前先取消自身子 token。

## 工具调用维修流水线

```text
SSE 候选组装与严格校验
  → Turn 级 Scavenge 回收与结构化校验
  → resolved ModelToolSurface 执行门禁
  → StormBreaker 重复抑制
  → ToolExec dispatch
```

1. **候选组装与严格校验**：SSE 按 index 合并 `name`、`id` 与 `arguments`，`build_tool_call_event()` 仅接受完整 JSON object。不可解析参数转为带 parse error 与原始参数摘要的降级候选；非字符串 `arguments` 错误在流内保持粘性（区分字段缺失默认 `{}` 与类型错误）；`length`/`max_tokens` 响应整体废弃；缺名、缺 ID 或重复 ID 的批次不持久化、不执行。
2. **Scavenge（包装回收）**：启用 `supports_wrapped_tool_calls()` 的 backend 在流结束后从 `thinking` 与 `text` 回收遗漏调用，按 `(tool_name, input_json)` 去重，并按顺序识别三类容器协议：
   - **DSML invoke**：`<|DSML|invoke name="Read">`（推理渠道仅接受 DSML；参数头须完整含 `>`，声明 JSON 的参数解码失败不回退字符串，截断均降级）。
   - **XML 包装**：`<tool_call>{...}</tool_call>`。
   - **Bracket 包装**：`[TOOL_CALL]{...}[/TOOL_CALL]`。
   普通正文仅在整个渠道由包装序列组成时回收，裸 JSON、说明示例与代码围栏保持为普通文本。回收层仅将内容规整为 `{name, arguments}`，后续仍严格按当前 `tools.json` schema 与 `ToolExec` 反序列化校验，例如 Hashline 调用（TAG 须来自实际 `Read` snapshot）：

```json
{"name":"Edit","arguments":{"input":"[src/lib.rs#0A3B]\nPUT 40:\n+    return new_value;"}}
```

   `Read`/`Grep`/`Python` 对常见外部框架惯用冗余键（如 `limit`/`offset`）做无害忽略，其余未知键以及 `Edit` 的 `path + patch` / `old_string`/`new_string` 一律拒绝（见[工具参考](../reference/tools.md#edit)）。
3. **Surface 门禁与 StormBreaker**：`ToolRunner` 先校验调用属于唯一的 resolved `ModelToolSurface`（防止恢复历史、异常模型输出或自定义 backend 越界执行），再经 `StormBreaker` 检测重复调用——合法 JSON 按序列化参数、不可解析输入按原始参数摘要作为身份键，滑动窗口 6 内同一 `(name, args)` 出现 >3 次即返回 `Blocked(StormBreaker)`。调用 `mutating` 工具时自动清空窗口内只读条目（保障 `Edit → Re-read` 正常）；`SubAgent`、`Plan*`、`TodoWrite`、`TodoAdvance` 标记为 `StormExempt`。

## 信号驱动的信念系统

信号系统结合**工程控制论的负反馈回路**与**贝叶斯 Beta-Binomial 推断**，将杂散的工具执行结果合成为稳定的置信度 `B ∈ [0, 1]`，并在低信念时向模型注入它自身无法计算的轨迹统计证据：

```text
工具执行并定稿 → SignalCollector（三类信号）→ BeliefTracker（Beta 平滑 + 窗口 W=16）
  → EvidenceTracker（重复/失败聚类/预算统计）→ DecisionEngine（分层决策 + 冷却）
  → [trajectory]/[detector] 独立 User 消息追加至 conversation 尾部
```

### 贝叶斯信念模型

- **观测合并**：单次工具调用产生的多条信号取 `failure = max(severity)`、`success = 1 - failure`，不叠加权重（符合单次伯努利试验假设，避免同一编译错误既触发退出码又匹配正则而被重复惩罚）。
- **拉普拉斯平滑与信任先验**：$\alpha = \alpha_0 + \sum s_i$，$\beta = \beta_0 + \sum f_i$，$B = \alpha / (\alpha + \beta)$。先验固定为 $\alpha_0 = 3, \beta_0 = 1$（初始 $B = 0.75$，单次严重错误后降至约 `0.63`）。
- **有限记忆与跨轮衰减**：滑动窗口 `W = 16` 使旧错误自然滑出；每个新用户输入按 `Config.signal.decay_per_input`（默认 `0.6`）向先验衰减，使跨轮持续失败逐步累积、偶发错误自然消退。

### 信号采集与 `ModelFormat` 分离

`SignalCollector::collect()` 是唯一信号入口，采集三类信号：

| 信号 | 检测方式 | 确定性 | 权重 |
|------|----------|--------|------|
| `ToolFailed` | `Bash` 非零退出码，或其它工具经定稿与大小保护后的 `"Error:"` 前缀 | 确定 | `1.0` |
| `ToolError` | 预编译正则按优先级（编译 → 测试 → 权限 → 超时）命中首条即返回 | 启发式 | `0.3`–`0.9` |
| `EditLoop` | 窗口 `W = 6`：Edit 占 5/6 次（0.6/0.8），或无读操作下 Edit↔Diff 交替 1/2/≥3 次（0.4/0.7/0.9） | 确定 | `0.4`–`0.9` |

`ToolError` 主要模式：`error[E\d+]:` / `error: aborting due to ...`（0.9）、`FAILED ...::...` / `FAILURES===` / `Traceback (most recent call last):`（0.8）、`Permission denied`/`EACCES`/`command not found`/`No such file`/`does not exist`（0.5）、`Timed? ?out`/`timeout`/`killed`（0.3）。`exit_code = 0` 不触发 `ToolFailed`，前 5 次调用不触发 `EditLoop`。

**`ModelFormat` 严格隔离**：模型工具参数解码失败（`Failed(ArgumentInvalid)` + `ToolFormat(ModelFormat)`）属格式反馈而非工具故障，**不生成信号、不进 `belief.observe`、不触发回滚/重启/接管**，仅由 `ToolSignalProcessor` 单独计数并记入 `events.jsonl` 的 `llm_recovery(tool_format)`。重复坏参数被 `StormBreaker` 抑制时亦保留 `ModelFormat` 来源。

### 分层决策、冷却与注入协议

阈值与超参为内部策略常量，响应能力面由 `SignalPolicy`（`MINK_SIGNAL_POLICY`：`off` / `evidence` / `state_ops` / `restart` / `full`）门控：

| 信念区间 | 控制动作 | 说明 |
|----------|----------|------|
| `B ≥ 0.70`（`remind`） | 无操作（单次软失败仅记录不干预） | 稳态运行 |
| `0.50 ≤ B < 0.70` | 轨迹证据注入（提醒级） | 注入事实，不注入命令 |
| `0.30 ≤ B < 0.50` | 证据注入 + 近期编辑复核 + 恢复首步守卫 | 拦截反馈喂回信念；连续拦截达 `guard_max_blocks` 后绕过并强制注入 |
| `B < 0.30`（`abort`） | 用户接管（`signal_handover`） | 绕过冷却立即触发，请求外部介入 |

- **抗积分饱和冷却**：每次注入后 `DecisionEngine` 内部置 `cooldown_remaining = 3`（跳过接下来 3 次 `decide` 调用，比 2 次 clean call 恢复期多留 1 拍），新用户输入重置冷却，用户接管绕过冷却。同一证据批按新鲜度哈希去重。
- **不污染前缀缓存**：注入内容以独立 User 消息追加至 conversation 尾部，提供模型无法自行统计的轨迹事实：

```text
[trajectory]
- 4 identical calls to Grep(pattern="missing_helper") returned no results
- 2 failed calls to Bash(cargo check): process exited with code 101
- budget: 3 of 6 evidence slots used by repeats
[detector] belief 0.63 (reference only)
```

- **系统提示词感知与守卫边界**：`SignalPolicy != off` 时系统提示词包含 `<belief-awareness>` 段落说明 `[trajectory]` 仅为行为证据而非新指令；`SignalPolicy = off` 时省略该段落并完全关闭采集、更新与干预。恢复首步守卫由 `RecoveryPolicy` 按 resolved capabilities 校验首个调用，与普通 Bash 安全/误用提示相互独立。`errors.rs` 的 `ErrorCategory` 仅用于日志与用户提示，不驱动决策。

## 组件接口与实时展示

| 组件 | 位置 | 职责与核心接口 |
|------|------|----------------|
| `SignalCollector` | `guard/collector.rs` | `new()`、`collect()` 统一采集三类信号 |
| `EvidenceTracker` | `guard/evidence.rs` | `record()`、`render()`、`is_fresh()`、`edited_paths` 统计与去重渲染 |
| `BeliefTracker` | `agent/belief.rs` | `new_with_priors()`、`observe()`、`belief()`、`decay()`、`reset()` |
| `DecisionEngine` | `agent/decision.rs` | `from_config()`、`decide_with_signals()`、`cooldown_remaining()`、`reset()` |
| `ToolSignalProcessor` | `agent/tool_signals.rs` | `process()` 一站式完成信号采集、证据记录、格式隔离与信念更新 |
| `RecoveryPolicy` | `agent/recovery_policy.rs` | 依据已解析能力校验恢复首步资格 |

每次工具调用后、`DecisionEngine` 决策前与本轮结束时，最新信念度同步写入 `StatsSnapshot.belief`，并展示在 TUI 状态栏与非 TUI 终端标题栏（ANSI `\x1b]0;...\x07`）：

```text
flash B:0.73 T:12 R:45 I:200K(50%) O:20K C:400K(40%)
```

其中 `B` 为信念度（`0.0` 表示未追踪，当前以纯数值展示，未按区间着色），`T`/`R` 为轮次与请求数，`I`/`O`/`C` 分别为输入（含缓存命中率）、输出与上下文统计，流式等待以精简标签（如 `·30s`）呈现，不显示累计费用。
