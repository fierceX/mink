# 上下文与用量

> 适用版本：`v1.0.0-rc.1`

本页覆盖长任务上下文压力观测、阈值压缩与选择投影策略调优，以及请求级 `usage.jsonl`、Token 分区与缓存命中率的权威统计口径。

## 上下文策略与调优

所有上下文参数均为显式配置，不按窗口大小隐式猜档（完整配置项见[配置参考](../reference/configuration.md#上下文参数)）。无论采用哪种策略，`conversation.jsonl` 始终只追加不改写；空闲时可用 `/compact` 手动压缩，运行中可用 `/status`（或 Web「诊断」页签）观察压力。

### 两种上下文管理策略

- **阈值滚动摘要（默认，`strategy = "auto_only"`）**：达到触发阈值后，在不拆开 `tool_use`/`tool_result` 配对的安全边界处将较早历史交由 LLM 合并为 `<compacted-summary>`，并通过临时文件 + rename 原子提交 `context-state.json`。
- **选择投影（`strategy = "fork_curator"`）**：通过 `.minkrc` 的 `[context] strategy = "fork_curator"` 或 `MINK_CONTEXT_STRATEGY=fork_curator` 启用。核心原则是「投影而非改写」：基于 v2 持久化消息地址（`T<turn>.<step>`），Fork Curator 优先通过 `SelectProjection` 将已完成阶段折叠为带语义标签的占位标记，同时保留 `session://current/turns`、`session://current/turn/<id>`、`session://current/message/<idx>` 供按需回查；当前活动轮、最新 `todo_revision`、活跃计划转换与证据尾部自动受保护，窗口继续逼近上限时再由滚动摘要与应急 checkpoint 兜底。底层机制见[状态、投影与多模态](../concepts/context.md)。

### 触发点、软预算与应急兜底

- **触发点与校准**：取 `context_compact_pct` 与 `max_context - context_reserve_tokens` 中较早者。自动触发优先使用最近一次同模型、同不可变前缀、同压缩 generation 的 provider prompt usage 校准；preflight 始终使用保守本地估算。设置 `max_context_tokens = 0` 会禁用自动与 preflight 压缩，仅保留手动 `/compact`。
- **软目标与候选验收**：`context_compact_tail_tokens`（热尾部）与 `context_compact_max_output_tokens`（摘要输出）均为软目标，空间紧张时自动收紧；硬约束仅 `reserve < 窗口`。摘要请求在 backend 支持时复用上一轮公共缓存前缀，新候选必须通过完整主请求预算验收才提交。
- **确定性应急 checkpoint**：摘要侧不可用且主请求仍超窗口时，转为不调用 LLM 的确定性有损摘录（`trigger=emergency`）；连最小工作空间都装不下时明确报错。Plan/Todo/Goal 的模型可见 checkpoint 均按「输入预算 / 8」有损截短，不影响磁盘权威文件与 `TodoRead`。

### 常见窗口配置示例

```toml
# 1M 窗口（如 DeepSeek）
[context]
max_context = "1M"
context_compact_pct = 94
context_reserve_tokens = 64000
context_compact_tail_tokens = 256000
# 可选：开启选择投影
# strategy = "fork_curator"

# 64K 私有模型（须同步调小响应预留）
# max_context = "64K"
# context_compact_pct = 65
# context_reserve_tokens = 12000
# context_compact_tail_tokens = 16000
# context_compact_max_output_tokens = 4096
```

## 用量采集与统计口径

每轮 `run_turn()` 结束时，`TurnOutcome` 返回本轮所有 LLM 请求明细与汇总：

```text
Turn / Compaction / SubAgent → MeteredStream → usage.jsonl
→ OrchActor::finish_usage() → TurnOutcome
```

Agent 工具循环、自动压缩与子代理共用同一 `billing_turn_id`（手动压缩使用 `operation-*`）；选择投影的 curator 请求以 `kind = sub_agent` 写入父会话 `usage.jsonl` 并归并入父 `stats.json`。同一份 `usage.jsonl` 可通过[Trace 与可观测性](observability.md)离线渲染成时间线报告。

### 关键数据结构

| 字段（Rust / Python） | 说明 |
|---|---|
| `billing_turn_id` | 本轮稳定归属标识（Agent / Compaction / SubAgent 共用） |
| `usage_records` | 每笔 LLM 请求的 `UsageRecord` 明细 |
| `usage` | `UsageSummary`：`request_count`、`reported_request_count`、`unreported_request_count`、`attempt_count` 与 `tokens` |
| `session.usage_path` / `usage_path` | 会话 `usage.jsonl` 路径 |

**`TokenUsage` 分区**（三类输入互斥，不包含费用计价）：
- `input_tokens`：未命中缓存的新增输入 Token（`prompt_tokens - cache_read_tokens - cache_creation_tokens`）
- `cache_read_tokens`：供应商报告的缓存读取 Token
- `cache_creation_tokens`：供应商报告的缓存创建 Token
- `output_tokens`：输出 Token

**状态栏与诊断口径**：`T` 为真实用户轮数，`R` 为已结算 LLM 请求数，`I` 显示 `input + cache_read`，`O` 为输出，`C` 为当前上下文与上限占比。缓存命中率为 `floor(cache_read × 100 / (input + cache_read + cache_creation))`，缺失分区或统计不完整时显示未知，不以 0 代替。命名端点记录可携带 `provider` 字段，统计按端点与实际模型分组。

### `usage.jsonl` 记录格式

```json
{"version":1,"billing_turn_id":"turn-01","request_id":"request-01","kind":"agent","origin_session_id":"session-01","model":"deepseek-v4-flash","attempt_count":1,"status":"reported","tokens":{"input_tokens":100,"cache_read_tokens":40,"cache_creation_tokens":0,"output_tokens":50},"reason":null,"completed_at":"2026-12-17T00:00:00Z","duration_ms":1234}
```

| `UsageRecord` 字段 | 类型 | 说明 |
|---|---|---|
| `version` | `u32` | journal 版本，当前为 `1` |
| `billing_turn_id` / `request_id` | `String` | 归属轮次与请求稳定 ID |
| `kind` | `UsageKind` | `agent` / `compaction` / `sub_agent` |
| `origin_session_id` / `model` | `String` | 发起请求的会话与实际模型名 |
| `attempt_count` | `u32` | 可观察尝试数（含首次） |
| `status` | `UsageStatus` | `reported` / `unreported` |
| `tokens` / `reason` | `Option<TokenUsage>` / `Option<String>` | 未上报时 `tokens` 为 `null`（不伪造 0），`reason` 记录诊断原因 |
| `completed_at` / `duration_ms` | `String` / `Option<u64>` | 结算时刻与耗时（毫秒） |

### 在 CLI、Rust 与 Python 中读取

```bash
mink -m flash --print "hello" | jq 'select(.type=="final") | {billing_turn_id, usage}'
cat ~/.mink/projects/<project_key>/<session_id>/usage.jsonl | jq -c
```

```rust
use mink::prelude::{AgentOptions, AgentRuntime};

let rt = AgentRuntime::start(
    AgentOptions::new("/tmp/mink-session", ".")
        .with_api_key(std::env::var("DEEPSEEK_API_KEY")?)
        .with_model("flash"),
).await?;
let outcome = rt.run_turn("解释这段代码").await?;
println!(
    "input: {}, output: {}",
    outcome.usage.tokens.input_tokens, outcome.usage.tokens.output_tokens
);
rt.shutdown().await?;
```

```python
from mink_agent import AgentSession, SandboxConfig

session = AgentSession(SandboxConfig(api_key="sk-...", read_dirs=["."]))
result = session.run("解释这段代码")
print(f"input: {result['usage']['tokens']['input_tokens']} tokens")
for record in result["usage_records"]:
    print(f"  {record['request_id']}: kind={record['kind']}")
session.close()
```
