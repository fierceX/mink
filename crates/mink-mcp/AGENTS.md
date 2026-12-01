# MCP Subsystem Invariants (`mink-mcp`)

> 归属：`crates/mink-mcp/`；更新日期：2026-12-01；基于 `mink::runtime` 公开接缝实现的独立 MCP（Model Context Protocol）客户端扩展包。

## 关键不变式

- **零 Core 耦合**：`mink-core` 对 `mink-mcp` 零依赖、源码零提及；`mink-mcp` 仅使用 `mink::runtime` 公开 API（`AgentOptions`、`AgentTool`、`RuntimePlugin`、`PostInitHook`、`ModelRequestHook`、`RuntimeSkill`、`add_on_closing`、`add_teardown`），不得引入 `mink::runtime::ext`。
- **双层所有权（`McpHub` vs `McpPlugin`）**：
  - `McpHub` 拥有连接、子进程、工具/资源/Prompt 快照、健康状态与根取消令牌，并通过 `Drop` 兜底触发幂等清理；支持在 `mink-server` 等多会话宿主中跨会话共享。热重载时若旧 `McpHub` 仍被活跃会话持有，不得强制中断老会话，而应由最后持有者释放时回收。
  - `McpPlugin` 是轻量会话级适配器（`connect_owned` 独享 Hub；`from_hub` 共享 Hub）。共享模式下，单会话 `on_closing` 只取消该会话的 `session_cancel` 令牌，严禁关闭共享 `McpHub`；共享 `McpHub` 由宿主 `Registry::shutdown_all` 显式关闭。
- **项目级 `.mcp.json` Fail-Closed 信任边界**：
  - 用户级 `~/.mink/mcp.json` 与显式 `--mcp-config` 路径默认信任。
  - 项目级 `<cwd>/.mcp.json` 默认不信任：未命中 `~/.mink/mcp-trust.json`（匹配规范化项目路径 + server 名 + 原始配置 SHA-256；Unix `0600` + 进程锁原子写入）且未显式开启 `TrustAll` 时，仅记录到 `untrusted_servers`，严禁展开 `${ENV}`、严禁拉起 stdio 子进程、严禁发起 HTTP 连接；未信任项目文件或条目的格式错误降级为 `warnings`，不得阻断用户级 MCP 或进程启动。
  - `stdio` 子进程强制 `Command::env_clear()` + 最小安全基线环境变量 + 显式配置 `env`，开启 `kill_on_drop(true)`，stderr 采集限单行 4 KiB / 最多 64 行并脱敏传输层密钥；媒体落盘统一写入 `std::env::temp_dir()` 下按用户隔离的目录（Unix 为 `mink-mcp-media-<uid>`、`0700`/`0600` 权限且校验属主，16 MiB 上限，零参 Prompt 预取不落盘），不污染项目工作区。
- **暴露降级与连接退役**：
  - `Auto` 暴露模式若检测到某 Server 存在顶层开放对象参数（`relaxed_open_properties == true`）或超出 `direct_tool_limit`，自动降级为 `Meta`。
  - 传输层返回 `TransportClosed` / `TransportSend` 时立即退役连接（清空 `peer` 并标 `Failed`），不做有副作用风险的盲目自动重连。
- **`rmcp` Feature 隔离**：`rmcp` 必须保持 `default-features = false`；`stdio` 与 `streamable-http` 按需启用，保证仅启用 `streamable-http` 时不拉入 `process-wrap`、`schemars` 或第二份 `reqwest`。
- **可观测性与 `ModelRequestHook` 克制原则**：
  - `McpPlugin` 通过 `PostInitHook` 比对 `ctx.tools()` 记录每个 MCP 工具的最终激活/过滤状态（含 `enabled_tools` 与审批过滤原因）。
  - 纯 `Direct` 模式且所有已连接 Server 均无 `instructions` 时，不注册 `ModelRequestHook`（零每轮开销、不污染前缀缓存）。
