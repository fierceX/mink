# 离线 Trace 装配与导出

> 更新日期：2026-12-06

`mink-trace` 把磁盘上的一个会话目录还原成统一 Span 树（`TraceGraph`），再导出 Perfetto / OTLP / HTML。它不挂运行时、不写会话、不访问网络：同一份磁盘输入重复导出必须得到逐字节相同的产物。

操作入口见[导出 trace](../guides/trace-export.md)，字段与输出契约见 [Trace 契约](../reference/trace.md)。

## 输入与降级

`load_trace(dir, &LoadOptions)` 只读以下内容：

| 文件 | 作用 |
|---|---|
| `session.json` | 会话身份、标题、`created_at` / `updated_at`、子代理 `subagent` 元数据 |
| `turns.jsonl` | 逐轮投影（`TurnRecord`）；老会话缺失时由 `conversation.jsonl` 只读回填 |
| `events.jsonl` | 带 `ts_ms` 的事件流：工具调用与结果、PTC 子调用、压缩、`TurnFinal`、子代理启动 |
| `usage.jsonl` | LLM 请求的 Token 结算记录，按 `origin_session_id` 归属 |
| `subagents/**` | 递归子会话树，深度上限 `MAX_SESSION_TREE_DEPTH`，符号链接安全 |

单个损坏行按「跳过该行」处理，与 `SessionReader` 的容错一致；只有目录不可读、会话树超限或 Span 树自检失败才返回错误。

## Span 归一化

七种 `SpanKind` 构成固定层级：

```text
session（根会话）或 sub_agent（子会话容器）
└── turn
    ├── llm_request
    ├── tool_call / ptc_call
    └── compaction
```

- 每个会话一个容器 Span：根会话是 `session`，子会话是 `sub_agent`（名字 `SubAgent:<label>`），挂在父会话对应位置下。
- `turn` 来自 `turns.jsonl`；缺端点时依次用 `elapsed_ms`、事件 `ts_ms`、父区间补全。
- `llm_request` 来自 `usage.jsonl` 记录（名字 `LLM:<model>`），携带四类 Token 与 `mink.cache_hit_ratio`。
- `tool_call` / `ptc_call` 由 `events.jsonl` 的调用与结果事件配对；`PTC:<tool>` 表示 `RunCode` 发起的子调用。
- `compaction` 来自 `Compact` 事件（名字 `Compaction:<trigger>`），`result` 以 `skipped:` 开头时是零时长记录。

### 时间来源

| 值 | 含义 |
|---|---|
| `observed` | 至少一端来自持久化时间戳（`started_at_ms` / `duration_ms` / `ts_ms` / turn 的 `started_at` / `completed_at`） |
| `estimated` | 端点靠父区间或邻近事件插值得到 |

`summary.estimated_span_count` 统计 `estimated` Span；HTML 概览据此提示「含老会话估算耗时」，不会把它当作实测耗时展示。

### 状态映射

| 来源 | `ok` | `error` | `cancelled` |
|---|---|---|---|
| Turn | `ok` | `failed` / `max_turns_exceeded` | `interrupted` |
| 工具 | `Succeeded` | `Failed` / `Blocked` | `Interrupted` |
| 会话容器 | 末轮非失败 | 末轮失败 | 末轮中断 |

## 装配顺序

1. `SessionReader::tree()` 读出会话树；`--no-subagents` 直接清空子节点，其余流程不变。
2. 定位权威 `usage.jsonl`：优先当前目录；从 `subagents/<id>` 直接导出时，向上最多 `MAX_SESSION_TREE_DEPTH` 层寻找最近祖先目录的 `usage.jsonl`。
3. 按 `origin_session_id` 把记录归属到已加载会话；无法归属的孤儿记录只在「根会话 + 含子代理」时汇总为 `unattributed_tokens`。
4. 深度优先构建每个会话的容器、Turn、工具 / PTC、LLM、压缩 Span。子会话容器优先挂到父会话的 `parent_tool_use_id` 对应工具 Span，其次按 `parent_turn_id` + 创建时间就近匹配父 Turn，兜底挂到父容器。
5. `finalize_spans` 自底向上扩张父区间使其包住子 Span，并校验没有悬挂父引用。
6. `build_summary` 汇总各类型计数、错误数、估算数、根区间时长、Token 与缓存命中率。

## 确定性标识

- `trace_id` = SHA-256(`mink-trace-id:` + `root_session_id`) 前 16 字节 → 32 位小写 hex。
- `span_id` = SHA-256(`mink-span-id:` + 长度前缀分段) 前 8 字节 → 16 位小写 hex。
- 两者都保证非零。标识只由内容派生，因此同一目录重复导出可直接 diff，也便于接入按 ID 去重的下游系统。
- 工具 Span 由 `["tool", session_id, tool_use_id]` 派生；同一会话内 `tool_use_id` 重复时追加出现序号（`["tool", session_id, tool_use_id, index]`），保证 `span_id` 唯一。
- 悬空 `PtcDispatchStart`（没有配对 `PtcDispatchEnd`）按 `BTreeMap` 键序输出，重复导出逐字节一致。
- 投影属性 `mink.projection.omitted_ranges` 一律写成半开 `[#s,#e)`。

## 敏感数据边界

- 默认 `include_tool_io=false`：`mink.tool.input` / `mink.tool.output` 不进入 Span。
- 开启后按 UTF-8 边界截断到 4 KiB，三种导出器共用同一上限。
- 即使不开启，会话标题、`mink.turn.user_preview`（首行 120 字符）、压缩结果与工具名仍会进入产物；导出文件应与会话目录同等敏感处理，不要提交到公开仓库。

## 导出器分工

| 格式 | 用途 | 关键约定 |
|---|---|---|
| Perfetto | 时间线排查 | 微秒相对时间、每会话一个 pid、并发子泳道、跨进程 Flow Events |
| OTLP | 接入既有可观测栈 | `resourceSpans` + GenAI 语义约定，LLM Span 为 `CLIENT` |
| HTML | 单文件分享 | 零外部依赖、内嵌 JSON、Token 与缓存命中率看板 |

各格式的字段级契约见 [Trace 契约](../reference/trace.md)。
