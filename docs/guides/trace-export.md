# 导出 trace

> 更新日期：2026-12-03

`mink trace export` 只读本地会话目录，导出 Perfetto / OTLP / 单文件 HTML 三种产物。导出不启动 runtime、不读取模型配置，因此不需要 API key，也不会改写会话。机制见[离线 Trace 装配与导出](../concepts/trace-observability.md)，字段定义见 [Trace 契约](../reference/trace.md)。

## 快速开始

```bash
# 时间线：在 ui.perfetto.dev 打开
mink trace export 20261203-073710-27a2a310 --format perfetto -o trace.perfetto.json

# 单文件报告：浏览器直接打开，无需服务端
mink trace export 20261203-073710-27a2a310 --format html -o trace.html

# 接入既有可观测栈
mink trace export 20261203-073710-27a2a310 --format otlp -o trace.otlp.json
```

省略 `-o` 时产物写到 stdout，便于管道处理；给出路径时会自动创建父目录。

## 选择目标

第一个位置参数可以是：

- **会话引用**：与 `--session` 相同的解析规则（alias、完整 id、id 前缀、title），规则见[会话与运行中引导](sessions-and-guidance.md)。不确定有哪些会话时先跑 `mink --list-sessions`。
- **会话目录**：必须是直接包含 `session.json` 的目录，例如 `~/.mink/projects/<project>/<session>/`。指向项目目录或更上层会报 `does not contain session.json`。

## 参数

| 参数 | 说明 |
|---|---|
| `--format perfetto\|otlp\|html` | 输出格式，默认 `perfetto`；`chrome` 等价 `perfetto`，`otel` 等价 `otlp` |
| `-o, --output PATH` | 写入文件（自动建父目录）；省略则输出到 stdout |
| `--no-subagents` | 不加载递归 `subagents/` 子会话 |
| `--include-tool-io` | 在 `tool_call` / `ptc_call` Span 上附带工具输入与输出（各截断到 4 KiB） |
| `-h, --help` | 打印子命令用法 |

`mink trace --help` 只列子命令；`mink trace export --help` 打印上面的完整参数。

## 读 HTML 报告

报告是单个文件，直接用浏览器打开（`file://` 即可），零外部依赖，深浅色跟随系统。

- **概览看板**：活跃耗时与墙钟跨度、轮次数、LLM 请求数、工具调用（含 PTC）、子代理、错误数，以及缓存命中率与输入 / 输出 Token 两张卡。Token 以 `1.03B` / `6.88M` / `12.4K` 紧凑显示，hover 可看精确整数；`In` 只计未命中缓存的新增输入，缓存读写单列。
- **耗时瓶颈聚合**：工具耗时排行（次数、总耗时、平均、错误、占比）与模型用量排行（请求、耗时、Input / CacheRead / Output、命中率）。
- **瀑布流**：按 Turn 折叠。折叠行显示 `LLM:N Tool:M`、本轮 `In/Out` 与本轮缓存命中率徽标；命中率低于 80% 自动标橙，便于一眼找到缓存失效或重算的轮次。展开后每条 LLM 请求显示 `in:… out:… (命中率)`，同样低于 80% 标橙。
- **排序**：时间顺序、耗时降序、缓存命中率升序（无 LLM 请求的轮次排最后）、输出 Token 降序。
- **过滤与搜索**：只看错误、只看含子代理，或按预览、工具名、模型名、修改文件、Turn ID 搜索。
- **侧栏**：点击 Turn 或 Span 查看完整属性；导出时开启 `--include-tool-io` 才会出现工具输入 / 输出正文。

老会话缺少持久化时间戳时，部分 Span 会被标为估算，概览同时提示「含老会话估算耗时」——此时时间线只用于相对顺序，不要当作精确耗时。

## 数据敏感性

导出物包含会话标题、用户请求预览、工具名与命令、文件路径，开启 `--include-tool-io` 后还包含工具输入与输出正文。这些内容与会话目录同等敏感：不要提交到公开仓库，分享前先确认没有密钥、内网地址或用户数据。

## 排错

| 现象 | 原因 | 处理 |
|---|---|---|
| `session not found: <ref>` | 引用不存在或前缀有歧义 | `mink --list-sessions` 确认，或直接传会话目录 |
| `directory <path> does not contain session.json` | 传的是项目目录或上层目录 | 指向具体 session 目录 |
| `unsupported trace format: <x>` | 格式拼写错误 | 只接受 `perfetto` / `otlp` / `html` |
| `unknown option` / `unexpected extra argument` | 参数不在契约内 | 对照 `mink trace export --help` |
| 时间线对不齐、概览提示估算 | 老会话没有 `ts_ms` / `duration_ms` | 只能近似还原；新会话重新导出 |
| 导出的 Turn 数为 0 | 会话刚创建，或 `turns.jsonl` 与 `conversation.jsonl` 都为空 | 会话至少完成一轮后再导出 |
