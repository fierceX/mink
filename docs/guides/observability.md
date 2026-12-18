# Trace 与可观测性

> 适用版本：应用线 `v1.0.0-rc.1`（`mink-trace` `0.1.2`）

`mink-trace` 只读本地会话目录，将磁盘记录离线还原为统一 Span 树（`TraceGraph`），并导出 **Perfetto**、**OTLP/JSON** 与**零依赖单文件 HTML 报告**。导出不启动 runtime、不读取模型配置、不需要 API key，也不修改磁盘会话；同一份输入重复导出保证逐字节一致。

`mink trace export` 和 `mink session check` 可通过 ID、别名或目录只读定位旧会话。检查旧格式时 JSON 报告返回 `unsupported`，恢复前仍需离线迁移。

## 快速导出与 CLI 参数

```bash
# 导出 Perfetto 时间线（在 ui.perfetto.dev 打开）
mink trace export 20261203-073710-27a2a310 --format perfetto -o trace.perfetto.json

# 导出单文件 HTML 报告（浏览器直接打开，无需服务端）
mink trace export 20261203-073710-27a2a310 --format html -o trace.html

# 导出 OTLP/JSON 接入既有可观测栈
mink trace export 20261203-073710-27a2a310 --format otlp -o trace.otlp.json
```

第一个位置参数可以是会话引用（按 alias、完整 ID、ID 前缀、title 解析，同 `--session`）或直接包含 `session.json` 的会话目录路径。

| 参数 | 说明 |
|---|---|
| `--format perfetto\|otlp\|html` | 输出格式，默认 `perfetto`（别名 `chrome` → `perfetto`、`otel` → `otlp`） |
| `-o, --output PATH` | 写入文件并自动建父目录；省略时输出到 stdout |
| `--no-subagents` | 不递归加载 `subagents/` 子会话 |
| `--include-tool-io` | 在 `tool_call` / `ptc_call` Span 附带工具输入输出（单侧按 UTF-8 截断至 4 KiB） |

在 TUI 中也可直接输入 `/trace` 或 `/trace open` 导出并打开当前会话报告；在 Web 工作台可直接查看轨迹视图或经 `GET /api/sessions/{id}/trace` 获取。

### Rust 库调用

```rust
use mink_trace::{LoadOptions, load_trace, to_html, to_otlp_json, to_perfetto_json};

let graph = load_trace(session_dir, &LoadOptions::default())?;
let perfetto = to_perfetto_json(&graph)?;
let otlp = to_otlp_json(&graph)?;
let html = to_html(&graph)?;
```

## 阅读单文件 HTML 报告

报告零外部依赖、内置严格 CSP，深浅色跟随系统：
- **概览看板**：活跃耗时与墙钟跨度、轮次数、LLM 请求、工具/PTC 调用、子代理、错误数，以及缓存命中率与输入/输出 Token（`In` 仅计未命中缓存的新增输入，hover 查看精确整数）。
- **耗时瓶颈聚合**：按工具耗时排行（次数、总耗时、均值、错误、占比）与按模型用量排行。
- **按 Turn 折叠的瀑布流**：折叠行展示 `LLM:N Tool:M`、本轮 `In/Out` 与缓存命中率徽标（低于 80% 自动标橙便于定位缓存失效）；支持按时间、耗时、缓存命中率升序或输出 Token 排序，以及错误/子代理/关键词过滤。
- **侧栏属性**：点击任意 Turn 或 Span 查看完整属性；历史老会话缺少持久化时间戳时标为 `estimated` 并在概览提示「含老会话估算耗时」。

## 离线装配原理

`load_trace()` 只读五个来源：`session.json`、`turns.jsonl`（缺失时由 `conversation.jsonl` 只读回填）、`events.jsonl`、`usage.jsonl` 与递归 `subagents/**`（受 `MAX_SESSION_TREE_DEPTH` 与 512 节点上限保护，拒绝符号链接与单行损坏静默跳过）。

### 固定 Span 层级与确定性 ID

```text
session（根会话）或 sub_agent（子会话容器）
└── turn
    ├── llm_request
    ├── tool_call / ptc_call
    └── compaction
```

- **时间与状态**：至少一端来自持久化时间戳标 `observed`，插值补全标 `estimated`。`Turn` 的 `ok` / `failed|max_turns_exceeded` / `interrupted` 与工具的 `Succeeded` / `Failed|Blocked` / `Interrupted` 分别映射为 `ok` / `error` / `cancelled`。
- **确定性标识**：`trace_id` 为 SHA-256(`mink-trace-id:` + `root_session_id`) 前 16 字节（32 位小写 hex），`span_id` 为 SHA-256(`mink-span-id:` + 长度前缀分段) 前 8 字节（16 位小写 hex），均保证非零且重复导出可精确 diff。
- **装配流程**：读会话树 → 定位权威 `usage.jsonl` 并按 `origin_session_id` 归属（孤儿记录仅在根会话含子代理时计入 `unattributed_tokens`）→ 深度优先挂接子会话（优先 `parent_tool_use_id`，次选 `parent_turn_id` + 创建时间）→ 自底向上扩张父区间并校验无环 → 汇总 `TraceSummary`。

## TraceGraph 与导出格式契约

### 核心 Span 与属性字典

`TraceSpan` 包含 `span_id`、`parent_span_id`、`session_id`、`billing_turn_id`、`depth`、`kind`、`name`、`start_ms`/`end_ms`、`timing_source`、`status` 与 `attributes`：

| `kind` | `name` 约定 | 关键属性 |
|---|---|---|
| `session` / `sub_agent` | 标题或 `session:<id>` / `SubAgent:<label>` | `gen_ai.operation.name=invoke_agent`、`mink.session_id`、子代理 `origin`/`mode`/`label`/`stop_reason`/`incomplete` |
| `turn` | `Turn:<billing_turn_id>` 或 `Turn #<n>` | `mink.turn_index`、`mink.turn.internal`、`tool_call_count`、`tool_error_count`、`touched_files`、`user_preview`（首行 120 字符） |
| `llm_request` | `LLM:<model>` | `gen_ai.operation.name=chat`、`gen_ai.request.model`、`mink.request_id`、`mink.usage_kind/status`、`gen_ai.usage.*`、`mink.cache_hit_ratio` |
| `tool_call` / `ptc_call` | 工具名 / `PTC:<tool>` | `gen_ai.operation.name=execute_tool`、`gen_ai.tool.name/call.id`、`mink.tool.status/exit_code/incomplete`、`mink.ptc.parent_tool_use_id`、可选 `mink.tool.input/output` |
| `compaction` | `Compaction:<trigger>` | `mink.compaction.trigger`、`mink.compaction.result`（截断至 4 KiB） |

### 三种格式与 Web 边界

- **Perfetto / Chrome Trace JSON**：`ts`/`dur` 为相对 `trace_start_ms` 的微秒；每会话独立 `pid`，固定四组 `tid`（`1 Turns`、`2 LLM`、`3 Tools`、`4 PTC & Compaction`），同组重叠自动拆子泳道（`base_tid * 1_000_000 + 子序号`）；跨进程子代理附带 `subagent_flow` Flow Events。
- **OTLP/JSON（`ExportTraceServiceRequest`）**：`resource.attributes` 含 `service.name=mink` 与 `mink.root_session_id`；`llm_request` 为 `CLIENT (3)`，其余 `INTERNAL (1)`；`ok` → `code:1`，`error`/`cancelled` → `code:2`。
- **HTML 与 Web 读取**：HTML 通过 `<script id="mink-trace-data">` 安全转义内嵌数据。`mink-server` 的 `GET /api/sessions/{id}/trace` 固定 `include_subagents=true`、`include_tool_io=false` 且对 `span.meta` 做白名单过滤，不向浏览器暴露工具原始输入输出。

## 数据敏感性与常见排错

导出物包含会话标题、用户请求预览、工具名、命令与文件路径（开启 `--include-tool-io` 时还含工具正文），与会话目录同等敏感，切勿提交到公开仓库。

| 现象 | 原因与处理 |
|---|---|
| `session not found: <ref>` | 引用不存在或前缀歧义；先运行 `mink --list-sessions` 或直接传入会话目录 |
| `directory <path> does not contain session.json` | 传入了项目目录而非具体会话目录 |
| `unsupported trace format` | 仅接受 `perfetto`（`chrome`）、`otlp`（`otel`）、`html` |
| 概览提示估算 / Turn 数为 0 | 老会话缺持久化时间戳仅近似还原；新会话需至少完成一轮后再导出 |
