# Trace 契约

> 更新日期：2026-12-08

`mink-trace` 的权威定义：CLI 语法、`TraceGraph` 模型、Span 属性字典与三种导出格式的字段契约。操作步骤见[导出 trace](../guides/trace-export.md)，装配机制见[离线 Trace 装配与导出](../concepts/trace-observability.md)。

## CLI

```text
mink trace export <session_ref_or_dir> [--format perfetto|otlp|html] [-o <path>] [--no-subagents] [--include-tool-io]
```

| 项 | 契约 |
|---|---|
| `<session_ref_or_dir>` | 目录时必须是直接含 `session.json` 的会话目录；否则按 `SessionCatalog` 解析（alias、完整 id、id 前缀、title） |
| `--format` | `perfetto`（默认）/ `otlp` / `html`；别名 `chrome` → perfetto、`otel` → otlp；其他值报错 |
| `-o, --output` | 非空路径；自动创建父目录；写入内容末尾追加换行。省略时写 stdout |
| `--no-subagents` | 等价 `LoadOptions::include_subagents = false` |
| `--include-tool-io` | 等价 `LoadOptions::include_tool_io = true` |
| 退出码 | 成功 `0`；参数、解析或读取失败返回非零并在 stderr 给出原因 |

命令在 CLI 早期分流：不初始化 provider、不申请 sandbox、不加载模型配置。

## Rust API

```rust
use mink_trace::{LoadOptions, load_trace, to_html, to_otlp_json, to_perfetto_json};

let graph = load_trace(session_dir, &LoadOptions::default())?;
let perfetto = to_perfetto_json(&graph)?;
let otlp = to_otlp_json(&graph)?;
let html = to_html(&graph)?;
```

`LoadOptions`：

| 字段 | 默认 | 说明 |
|---|---|---|
| `include_subagents` | `true` | 递归加载 `subagents/` 子会话 |
| `include_tool_io` | `false` | 附带工具输入 / 输出，单侧截断到 4096 字节 |

## TraceGraph

| 字段 | 类型 | 说明 |
|---|---|---|
| `trace_id` | string | 32 位小写 hex，由 `root_session_id` 派生，非零 |
| `root_session_id` | string | 根会话 id；子会话导出时取元数据中的 `root_session_id` |
| `root_span_id` | string | 第一个 Span 的 id；无 Span 时为 `session` 派生 id |
| `spans` | array | 按构建顺序（深度优先，父在子前）排列 |
| `summary` | object | 见 [TraceSummary](#tracesummary) |

### TraceSpan

| 字段 | 类型 | 说明 |
|---|---|---|
| `span_id` | string | 16 位小写 hex，非零 |
| `parent_span_id` | string \| null | 根容器为 `null`；其余必须指向本图内 Span |
| `session_id` | string | Span 归属会话 |
| `billing_turn_id` | string \| null | 归属轮次；无法归属时为 `null` |
| `depth` | number | 会话树层级，根为 `0` |
| `kind` | enum | `session` / `turn` / `llm_request` / `tool_call` / `ptc_call` / `compaction` / `sub_agent` |
| `name` | string | 见下表 |
| `start_ms` / `end_ms` | number | Unix epoch 毫秒；保证 `end_ms >= start_ms` |
| `timing_source` | enum | `observed` / `estimated` |
| `status` | enum | `ok` / `error` / `cancelled` |
| `attributes` | object | 见[属性字典](#属性字典) |

Span `name` 约定：

| kind | name |
|---|---|
| `session` | 会话标题；无标题时 `session:<session_id>` |
| `sub_agent` | `SubAgent:<label>`（label 缺省用子会话 id） |
| `turn` | `Turn:<billing_turn_id>`；无 id 时 `Turn #<n>`（n 从 1 起） |
| `llm_request` | `LLM:<model>` |
| `tool_call` | 工具名 |
| `ptc_call` | `PTC:<tool>` |
| `compaction` | `Compaction:<trigger>` |

## 属性字典

未标注「可选」的键在对应 Span 上始终存在。

### 会话容器（`session` / `sub_agent`）

| 键 | 值 |
|---|---|
| `gen_ai.operation.name` | `invoke_agent` |
| `mink.session_id` | 会话 id |
| `mink.session.title` | 可选；会话标题 |
| `mink.subagent.origin` | 可选；仅子会话 |
| `mink.subagent.mode` | 可选；仅子会话 |
| `mink.subagent.label` | 可选；仅子会话 |
| `mink.subagent.stop_reason` | 可选；仅子会话 |
| `mink.subagent.incomplete` | 可选；仅子会话，进行中或未完成结束时为 `true`（对应状态 `cancelled`） |
| `mink.parent_turn_id` | 可选；仅子会话 |
| `mink.parent_tool_use_id` | 可选；仅子会话 |

### Turn

| 键 | 值 |
|---|---|
| `gen_ai.operation.name` | `invoke_agent` |
| `mink.turn_index` | 从 `0` 起的轮次序号 |
| `mink.turn.internal` | 引擎内部轮次标记 |
| `mink.turn.tool_call_count` | 本轮工具调用数 |
| `mink.turn.tool_error_count` | 本轮工具错误数 |
| `mink.turn.touched_files` | 可选；字符串数组 |
| `mink.turn.user_preview` | 可选；用户请求首行，最多 120 字符 |

### LLM 请求

| 键 | 值 |
|---|---|
| `gen_ai.operation.name` | `chat` |
| `gen_ai.request.model` | 模型名 |
| `mink.request_id` | 请求 id |
| `mink.usage_kind` | `agent` / `compaction` / `sub_agent` |
| `mink.usage_status` | `reported` / `unreported` |
| `mink.attempt_count` | 尝试次数 |
| `mink.usage_reason` | 可选；未报告原因 |
| `gen_ai.usage.input_tokens` | 新增输入 Token |
| `gen_ai.usage.output_tokens` | 输出 Token |
| `gen_ai.usage.cache_read.input_tokens` | 缓存读取 Token |
| `gen_ai.usage.cache_creation.input_tokens` | 缓存创建 Token |
| `mink.cache_hit_ratio` | 可选；`cache_read / (input + cache_read + cache_creation)`，分母为 0 时缺省 |

状态：`reported` → `ok`；`unreported` 且原因含 cancel / interrupt → `cancelled`，否则 `error`。

### 工具调用（`tool_call` / `ptc_call`）

| 键 | 值 |
|---|---|
| `gen_ai.operation.name` | `execute_tool` |
| `gen_ai.tool.name` | 工具名 |
| `gen_ai.tool.call.id` | 工具调用 id |
| `mink.tool.status` | 序列化的工具状态对象，形如 `{"state":"succeeded"}` 或 `{"state":"failed","reason":…}`（仅 `tool_call`） |
| `mink.ptc.parent_tool_use_id` | 父 `RunCode` 调用 id（仅 `ptc_call`） |
| `mink.tool.exit_code` | 可选；命令退出码 |
| `mink.tool.incomplete` | 仅 `tool_call`；只有调用没有结果时为 `true` |
| `mink.tool.input` | 可选；`--include-tool-io` 时存在，截断到 4 KiB |
| `mink.tool.output` | 可选；`--include-tool-io` 时存在，截断到 4 KiB |

### 压缩

| 键 | 值 |
|---|---|
| `gen_ai.operation.name` | `invoke_agent` |
| `mink.compaction.trigger` | 压缩触发来源 |
| `mink.compaction.result` | 压缩结果摘要，截断到 4 KiB |

## TraceSummary

| 字段 | 说明 |
|---|---|
| `session_count` | `session` Span 数（根会话恒为 1） |
| `turn_count` | `turn` Span 数 |
| `llm_request_count` | `llm_request` Span 数 |
| `tool_call_count` / `ptc_call_count` | 工具调用与 PTC 子调用数 |
| `compaction_count` | `compaction` Span 数 |
| `subagent_count` | `sub_agent` Span 数 |
| `error_count` | `status == error` 的 Span 数 |
| `estimated_span_count` | `timing_source == estimated` 的 Span 数 |
| `total_duration_ms` | 根容器 `end_ms - start_ms` |
| `tokens` | 已归属会话的 `TokenUsage` 合计 |
| `unattributed_tokens` | 可选；无法归属的孤儿 Token，仅在根会话且含子代理时出现 |
| `cache_hit_ratio` | 可选；对 `tokens` 计算 `cache_read / (input + cache_read + cache_creation)` |

`TokenUsage` 字段：`input_tokens`、`cache_read_tokens`、`cache_creation_tokens`、`output_tokens`。

## Perfetto / Chrome Trace JSON

顶层为 `{ "traceEvents": [...], "displayTimeUnit": "ms", "metadata": {...} }`。

- `metadata`：`trace_id`、`root_session_id`、`trace_start_ms`、`summary`（同 `TraceSummary`）。
- `ts` 与 `dur` 单位是**微秒**，相对 `trace_start_ms`。
- 每个会话一个 `pid`，按会话首次出现顺序赋 1、2、3…；`process_name` 为会话标签。
- `tid` 固定四组：`1 Turns`（会话容器与 Turn）、`2 LLM`、`3 Tools`、`4 PTC & Compaction`。同组并发重叠的 Span 自动分到 `Tools #2` 这类子泳道，避免出现非法重叠切片。
- 子泳道 `tid` 由基础 `tid` 派生：`base_tid * 1_000_000 + 子序号`（`SUBLANE_TID_MULTIPLIER`，子序号从 1 起），并为每个派生 `tid` 补一条 thread metadata。
- 完整事件按 `(ts, 时长降序)` 排序，保证容器先于子事件。
- 跨进程子代理派生额外发一对 Flow Event：父泳道 `ph: "s"`、子泳道 `ph: "f"` + `bp: "e"`，`cat` 为 `subagent_flow`，`name` 为 `spawn_subagent`。

## OTLP/JSON

输出是 `ExportTraceServiceRequest`：

- `resourceSpans[0].resource.attributes`：`service.name = mink`、`mink.root_session_id`。
- `scopeSpans[0].scope`：`name = mink-trace`、`version = <crate 版本>`。
- 每个 Span：`traceId`、`spanId`、`parentSpanId`（可选）、`name`、`kind`、`startTimeUnixNano`、`endTimeUnixNano`、`attributes`、`status`。
- `kind`：`llm_request` 为 `3`（CLIENT），其余为 `1`（INTERNAL）。
- `status`：`ok` → `{code: 1}`；`error` → `{code: 2, message: "error"}`；`cancelled` → `{code: 2, message: "cancelled"}`。
- 属性映射：先写 `mink.span_kind`、`mink.session_id`、`mink.billing_turn_id`（可选）、`mink.timing_source`、`mink.depth`，再追加 Span 自身的 `attributes`（跳过重复的 `mink.session_id`）。数字按 `intValue` / `doubleValue` 输出，整数以字符串承载；超出 `i64::MAX` 的 `u64` 改用 `stringValue`。

## HTML

- 单文件、零外部依赖：CSS 与脚本内联，无 CDN、字体或网络请求。
- 数据以 `<script id="mink-trace-data" type="application/json">` 内嵌；序列化时把 `&`、`<`、`>`、U+2028、U+2029 转成 `\uXXXX`，页面文本统一 HTML 转义（`& < > " '`）。
- 安全与健壮性：`<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none';">`；瀑布流按 `visited` 集合做 DFS 展开，遇到环路或缺失 Span 直接跳过而不递归。
- 页面结构：概览看板 → 耗时瓶颈聚合 → 过滤 / 排序工具栏 → 按 Turn 懒加载的瀑布流 → Span 详情侧栏。
- 排序模式：时间顺序、耗时降序、缓存命中率升序（无 LLM 请求的轮次置末）、输出 Token 降序；缓存命中率低于 80% 的 Turn 与单次请求以警告色标注。
- 界面文案为中文，深浅色跟随 `prefers-color-scheme` 切换。

## Web 读取（`mink-server`）

`GET /api/sessions/{id}/trace`（`?project=` 消歧、`format=json|html`）把同一棵会话树交给 Web 工作台，完整字段见 [HTTP API](./http-api.md)。它与上面三种导出共享装配与不变式，差别只在映射层：

- 装配固定 `include_subagents = true`、`include_tool_io = false`：工具输入输出不进入浏览器可读的载荷；HTML 导出同样对 `TraceGraph` span 属性按白名单过滤。
- JSON 是面向前端的映射（`summary` 计数、`session_spans[]` 会话级非 Turn Span 与 `turns[].spans[]` 的 `start_pct`/`width_pct`），不是 `TraceGraph` 本身；`timing_source` 原样透出，前端必须把 `estimated` 区间标注为估算。
- `span.meta` 只暴露白名单属性；新增属性键须先评审再放行。
- 磁盘会话树加载限制最多 512 个会话节点（`MAX_SESSION_TREE_NODES`）并限制单文件读取体积（`session.json` 4 MiB / JSONL 64 MiB），拒绝符号链接与非普通文件；装配时校验重复 `span_id`、父子环并过滤异常零时间戳。
- 读取不写会话目录；无历史的会话返回空 `turns` 与零计数。
