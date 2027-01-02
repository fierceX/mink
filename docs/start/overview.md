# 文档总览

> 适用版本：`v1.0.0-rc.3`（应用线：`mink-cli` / `mink-server` / `mink-peer` / `mink-relay`）

Mink 是以 Rust 构建的本地优先 AI coding agent 平台。终端（`mink`）、Web 工作台（`mink-server`）、多端互控（`mink-peer` / `mink-relay`）、Rust 进程内 runtime（`mink-core`）与 Python SDK（`mink-agent`）共用同一套执行内核与 **SessionFormat v2** 持久化会话格式——你可以在终端启动任务，在浏览器审查文件与轨迹，再通过局域网或自建中继在手机上继续跟进。

## 快速上手与版本升级

第一次使用 Mink，从[快速开始](quickstart.md)完成安装、模型配置与首个任务，再按工作方式选择交互界面。若你正从旧版本升级，请先阅读[升级到 1.0](upgrading.md)，了解 `v1.0.0-rc.3` 的版本线策略、破坏性变更与 v1→v2 会话离线迁移步骤。

## 交互界面

Mink 提供三种共享同一会话存储的交互入口，可随时跨端无缝接力：

- **[终端与 TUI](../surfaces/terminal.md)**：面向日常编码的 REPL、Full TUI、Inline TUI、斜杠命令与快捷键。
- **[Web 工作台](../surfaces/web.md)**：单二进制 `mink-server`，在浏览器中管理项目、会话、多端目录挂载、文件预览、通知中心、目标验收与轨迹瀑布图。
- **[多端互控与中继](../surfaces/peers.md)**：基于 Ed25519 双向 TLS 1.3 的局域网直连发现、跨网扫码配对、多组自建 `mink-relay` 部署、按目录远程执行（Mode B）与单会话多端动态挂载（Session Mounts）。

## 核心能力与工作流

围绕长程任务的可靠性、可控性与可观测性，Mink 将常用能力组织为六篇主题指南：

- **[会话、计划与多模态](../guides/collaboration.md)**：v2 会话恢复与离线完整性检查、运行中安全边界引导、Plan/Todo 事务进度与多模态读图输入。
- **[跨轮目标与 DAG 编排](../guides/autonomy.md)**：带独立审核、检查器与预算控制的跨轮 Goal，以及 `mink-dag` 持久化多步工作流编排。
- **[工具、技能、PTC 与 MCP](../guides/extensions.md)**：工具白名单、Skills 技能与 MISSION 提示词定制、Python PTC（`RunCode`）程序化编排与 MCP Server 扩展。
- **[上下文与用量](../guides/context-and-usage.md)**：长任务窗口调优、阈值压缩与选择投影（`fork_curator`）切换，以及请求级 Token 与缓存命中率统计口径。
- **[Trace 与可观测性](../guides/observability.md)**：免 API key 离线只读导出 Perfetto、OTLP 与单文件 HTML 报告，涵盖 Span 装配原理与字段契约。
- **[安全边界与故障排查](../guides/security-and-ops.md)**：进程级 OS 沙箱、CPython WASI 沙箱、服务端与互控网络隔离，以及高频问题定位手册。

## 系统集成与接口参考

需要将 Mink 嵌入自有应用或自动化流水线时，可直接查阅集成文档与权威契约：

- **系统集成**：[Rust 集成](../integration/rust.md)（进程内 `AgentRuntime`、可分离式 `ToolDispatcher` / `LocalToolExecutor`、无盘临时会话与可插拔宿主后端）、[Python 集成](../integration/python.md)（`mink-agent` 子进程与会话复用）、[扩展契约](../integration/extensions.md)（自定义 LLM Backend、只读 VFS 与初始化钩子）。
- **接口参考**：[配置参考](../reference/configuration.md)、[工具参考](../reference/tools.md)、[Goal 契约](../reference/goals.md)、[机器协议](../reference/protocols.md)与[HTTP 与 SSE API](../reference/http-api.md)。

## 内核设计与发布模型

深入理解运行时内部机制，可按顺序阅读四篇架构设计文档：[架构与运行时](../concepts/architecture.md) → [状态、投影与多模态](../concepts/context.md) → [工具与能力解析](../concepts/tools-and-capabilities.md) → [恢复与信号](../concepts/recovery-and-signals.md)。

Mink 采用**核心与外围解耦**的发布策略：应用线 `mink-cli` / `mink-server`（含内嵌 `apps/web`，GitHub Releases `v1.0.0-rc.3`）及配套互控/中继包 `mink-peer` / `mink-relay` 同步推进至 **`1.0.0-rc.3`**；核心运行时库 `mink-core`（crates.io，`core-v1.0.0-rc.2`）与 PyPI `mink-agent`（`py-v1.0.0-rc.2`）保持 `1.0.0-rc.2`；其余 6 个 crates.io 扩展库（`mink-config`、`mink-rim`、`mink-goal`、`mink-mcp`、`mink-trace`、`mink-dag`）各自按独立 SemVer 演进。完整变更历史见根目录[变更日志](../../CHANGELOG.md)。
