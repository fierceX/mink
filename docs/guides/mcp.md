# MCP 工具扩展（`mink-mcp`）

> 更新日期：2026-12-07

连接外部 MCP（Model Context Protocol）服务器，按信任与暴露策略向模型提供工具、资源与 Prompt。

## 配置分层与信任边界

`mink-mcp` 支持两级 JSON 配置与命令行显式覆盖：

| 来源 | 路径 / 参数 | 默认信任 | 说明 |
|---|---|---|---|
| 用户级 | `~/.mink/mcp.json` | 信任 | 默认为全用户工作区可用 |
| 显式文件 | `--mcp-config PATH` | 信任 | 单次运行加载指定配置文件 |
| 项目级 | `<cwd>/.mcp.json` | **不信任（fail-closed）** | 未经信任钉扎前不展开 `${ENV}`、不启动子进程、不发 HTTP 请求 |
| 禁用开关 | `--no-mcp` | — | 本次运行跳过所有 MCP Server |
| 放行开关 | `--trust-project-mcp` | 信任本项目 | 允许加载当前项目 `<cwd>/.mcp.json` |

项目级 `.mcp.json` 采用内容哈希钉扎（记录于 `~/.mink/mcp-trust.json`，权限 `0600` 并带 `fs2` 进程锁）：配置文本变化后需要重新确认信任；损坏或不信任的项目配置只记录为告警，不会阻断用户级 MCP 或主进程启动。

## 传输与示例配置

支持 `stdio` 子进程与 `streamable-http`（仅允许 `http://` / `https://`）两种传输：

```json
{
  "exposure": "auto",
  "direct_tool_limit": 12,
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "${WORKSPACE_DIR}"],
      "env": {
        "NODE_ENV": "production"
      },
      "cwd": "${WORKSPACE_DIR}"
    },
    "docs": {
      "url": "https://example.com/mcp",
      "headers": {
        "Authorization": "Bearer ${MCP_DOCS_TOKEN}"
      }
    }
  }
}
```

- **环境隔离**：`stdio` 子进程强制 `env_clear()`，仅保留最小安全基线环境变量与显式 `env`，退出自动清理子进程（`kill_on_drop`）；`stderr` 有界采集并脱敏密钥。
- **HTTP 防护**：禁止自动跟随跨站重定向并配置连接超时；错误日志对 Authorization Header、Bearer/Basic 凭据、URL userinfo 与 CLI secret 参数脱敏。
- **媒体输出**：工具返回的二进制图像/音频统一写入系统临时目录下的用户隔离目录（`mink-mcp-media-<uid>`，Unix `0700`/`0600`），单次上限 16 MiB、单响应最多 16 个媒体块。

## 暴露模式（`direct` / `meta` / `auto`）

| 模式 | 行为 |
|---|---|
| `direct` | 将 Server 工具直接注册为模型原生工具，适合工具数较少且参数结构严格的场景 |
| `meta` | 只暴露 `McpSearchTools`、`McpCallTool`（仅针对 meta Server）、资源与 Prompt 工具，节省上下文前缀 |
| `auto`（默认） | 若某 Server 工具数量超过 `direct_tool_limit` 或包含复合/开放 Schema（`additionalProperties`、`oneOf` / `anyOf` / `allOf` / `patternProperties`），自动降级为 `meta`；列表变更可跨模式动态重调 |

## 终端、Web 与 API 入口

- **终端（REPL / TUI）**：输入 `/mcp` 查看已加载 Server 状态、暴露模式、工具数与信任/断连告警，详见[终端操作](terminal.md)。
- **Web 与 `mink-server`**：服务启动时仅从用户级 `~/.mink/mcp.json` 初始化共享 `McpHub`（不加载项目 `.mcp.json`）；通过 `GET /api/mcp` 查询状态、`POST /api/mcp/reload` 串行热重载（旧 `McpHub` 在活跃会话释放前保持可用），详见 [HTTP API](../reference/http-api.md)。当配置显式收紧 `enabled_tools` 白名单时，`mink-server` 按**严格交集**裁剪已注册的 MCP 工具名称（不再自动放行只读白名单外的 MCP 工具）；如需在自定义白名单中统一启用当前所有已就绪的 MCP 工具，可在 `enabled_tools` 中显式加入 `"mcp:*"`。
- **Rust 嵌入**：通过独立 crate `mink-mcp` 的 `McpHub` / `McpPlugin` 或 `mink-rim` 声明式接入，详见 [Rust 集成](../integration/rust.md)。
