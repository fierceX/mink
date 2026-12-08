# Trace Export Invariants (`mink-trace`)

> 归属：`crates/mink-trace/`；更新日期：2026-12-08；只读离线 trace 装配与导出 crate，由 `mink trace export` 与宿主 Rust API 使用。

## 关键不变式

- **只读、离线、零反向耦合**：只读磁盘会话目录（`session.json` / `turns.jsonl` / `events.jsonl` / `usage.jsonl` 及递归 `subagents/`），不写会话文件、不启动 runtime、不访问网络或 provider；`mink-core` 对 `mink-trace` 零依赖，由 `Makefile` 的 runtime / sdk-bin 依赖树守卫与 `crates/mink-core/tests/public_api_boundary.rs::mink_core_sources_contain_no_trace_coupling` 共同守护。
- **确定性标识**：`trace_id` 取 SHA-256(`mink-trace-id:` + `root_session_id`) 前 16 字节，`span_id` 取 SHA-256(`mink-span-id:` + 长度前缀分段) 前 8 字节，均为非零小写 hex；标识只由内容派生，禁止随机数、当前时间或哈希表迭代顺序进入导出产物，同一目录重复导出必须逐字节相同。
- **区间完整性**：`finalize_spans` 保证 `end_ms >= start_ms`、父区间包住全部子区间、`parent_span_id` 无悬挂（悬挂即整次导出失败），因此三个导出器可以假设 Span 树闭合，无需各自兜底。
- **时间来源如实标注**：只有持久化的 `started_at_ms` / `duration_ms` / `ts_ms` / turn 的 `started_at` / `completed_at` 才能标 `observed`；父区间或邻近事件插值得到的必须标 `estimated`，`summary.estimated_span_count` 与之一致，禁止把估算值伪装成实测。
- **用量归属唯一**：`usage.jsonl` 记录按 `origin_session_id` 归属到已加载会话；无法归属的孤儿记录只在「从根会话导出且包含子代理」时计入 `unattributed_tokens`，绝不并入 `tokens`，也不重复计入父会话。
- **敏感负载默认不落盘**：`LoadOptions::include_tool_io` 默认 `false`；开启后 `mink.tool.input` / `mink.tool.output`、PTC 摘要与压缩结果统一按 UTF-8 边界截断到 4 KiB，Perfetto / OTLP / HTML 共用同一上限，禁止各导出器另设阈值。
- **HTML 自包含与转义**：报告零外部依赖（无 CDN、字体或脚本请求），嵌入 JSON 必须转义 `<`、U+2028、U+2029，标题等文本必须 HTML 转义；禁止把会话内容拼进可执行上下文。
- **模型单一权威**：`model::{TraceGraph, TraceSpan, TraceSummary, SpanKind, TimingSource, SpanStatus}` 是三个导出器与宿主共用的唯一模型；`schema` 模块集中定义全部 `mink.*` / `gen_ai.*` 属性键常量与 `HTML_CSP` 策略（`builder`/`html`/`otlp`/`perfetto` 与 `mink-server` 共用），跨 crate 事件与计费前缀常量由 `mink::runtime::session` 提供；新增内容只追加 `mink.*` / `gen_ai.*` 属性键，不改既有键语义或状态映射。
- **失败边界**：缺失或损坏的单行（`turns.jsonl` / `events.jsonl` / `usage.jsonl`）按跳过处理，与 `SessionReader` 容错一致；只有目录不可读、会话树超限或 Span 树自检失败才返回错误。

## 验证与文档

- 单元与集成测试：`cargo test -p mink-trace`（含 XSS 转义、JSON 往返、老会话降级、用量一次性归属、Perfetto 排序与 HTML 前端回归）。
- 机制说明见 [离线 Trace 装配与导出](../../docs/concepts/trace-observability.md)，操作见[导出 trace](../../docs/guides/trace-export.md)，字段与输出契约见 [Trace 契约](../../docs/reference/trace.md)。
