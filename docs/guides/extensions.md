# 工具、技能、PTC 与 MCP

> 适用版本：应用线 `v1.0.0-rc.1`（`mink-mcp` `0.3.0`）

本页说明如何通过工具白名单、Skills、MISSION 提示词、SubAgent、Python PTC（`RunCode`）与 MCP Server 定制 Mink 的能力边界。配置键全集见[配置参考](../reference/configuration.md)，工具 schema 见[工具参考](../reference/tools.md)。

## Skills（技能）

Skills 将可复用的工程工作流封装为 `SKILL.md`；启动时内核一次构建 `CapabilitySnapshot`，供 system prompt、selected skills、rules 与 `Read skill://` 共用，子代理直接继承。

```bash
mink -m flash --skill debugging --skill tdd -i   # 预载指定技能正文（与 [tools].skills 等价）
mink --list-skills                               # 列出所有可用技能
```

### 内置技能与搜索优先级

编译期嵌入 4 个零 I/O 内置技能：`debugging`（四阶段调试）、`verification`（交付前验证门控）、`tdd`（红绿重构循环）、`pre-code-check`（修改前查调用点与上下文）。同名覆盖优先级由高到低：

1. `<project>/.claude/skills/<name>/SKILL.md`
2. `<project>/skills/<name>/SKILL.md`
3. `~/.claude/skills/<name>/SKILL.md`
4. 编译期内置技能

`SKILL.md` 顶部可选 YAML frontmatter 支持 `name`、`description`、`when_to_use` 与 `hide` / `disable-model-invocation`（`true` 时隐藏出索引，仅可按名读取或显式 `--skill` 选中）。索引受预算保护（有限窗口取 1%，clamp 至 2,000–8,000 字符，可由 `MINK_SKILL_INDEX_BUDGET_CHARS` 覆盖）。

索引只提供清单，不自动注入正文；推荐在项目 `AGENTS.md` 中约定触发纪律（如“遇到 bug 先 `Read skill://debugging`”），必生效技能可写入 `.minkrc` 的 `[tools].skills`。

## MISSION（自定义系统提示词）

通过 `--mission PATH`（Rust 用 `AgentOptions::with_mission_content()`，Python 用 `SandboxConfig(mission_file=...)`）加载按一级标题 `# section-id` 分段的自定义提示词：

| 分类 | section ID | 行为 |
|---|---|---|
| 可覆盖 core | `system-conventions`、`agent-identity`、`environment`、`execution-codes`、`belief-awareness`、`output-language` | 替换同名现存 core section（`MINK_SIGNAL_POLICY=off` 时 `belief-awareness` 不存在，不可凭空创建） |
| runtime-reserved | 工具定义、workflow、`runtime-capabilities`、`tool-inventory`、`rules`、`instruction-files`、`rule-index`、`skill-index`、`selected-skills`、`current-plan` 等 | 启动时 fail-fast 拒绝 |
| 自定义段 | 其他唯一 ID | 作为 `mission:<section-id>` 原样追加 |

```markdown
# agent-identity
你是代码审查助手，负责按仓库规范检查变更。

# mission-rules
- 仅基于真实读取的文件给出结论，不猜测未读代码
```

MISSION 只影响提示词文本，不改变工具 surface（仍由 `enabled_tools` 控制）。

## SubAgent（子代理）

主代理通过 `SubAgent(prompt, description?, fork?)` 委派子任务：
- **独立模式（默认 `fork=false`）**：在父会话 `subagents/<id>/` 创建空 isolated home，适合隔离调研与验证。
- **Fork 模式（`fork=true`）**：在子 runtime 初始化前递归克隆父会话（继承对话历史、压缩边界、摘要、计划与 artifact 索引，重置身份/事件/统计），适合延续上下文的专项处理。

输出格式为 `[sub-agent <id>] <status> (in=<n>, out=<n>)`，Token 汇总入父会话；默认超时 1800 秒（`sub_agent_timeout` 可调），深度上限由 `tools.sub_agent_max_depth`（默认 `1`，范围 `0..=3`）控制。

## Python PTC（`RunCode`）

Programmatic Tool Calling（PTC）允许模型在单次 `RunCode` 调用中编写支持顶层 `await` 的 Python 3 程序，批量调度并过滤多个工具结果后仅回传精简摘要，显著降低长链路上下文开销。

### 模式与开启

| 模式 | 行为 |
|---|---|
| `off`（默认） | 隐藏 `RunCode` 与 `<ptc-sdk>` |
| `tool`（别名 `hybrid`，推荐） | `RunCode` 与普通工具共存，单步直调、批量编排走 `RunCode` |
| `exclusive` | 仅保留 `RunCode` 与规划/目标/委派控制工具直调，工作区工具经 `await tools.<Name>(...)` 调用 |

```bash
./target/release/mink -m flash --ptc tool -i
MINK_PTC_MODE=tool ./target/release/mink -m flash -i
```

```toml
[ptc]
mode = "tool"                 # off | tool | exclusive
backend = "subprocess-python" # subprocess-python（Unix-only）| wasi-python（实验，需 python-sandbox feature）
```

### 编排能力、安全边界与实测收益

- **内置 API**：预注入 `tools`（`await tools.<Name>(...)`）、`await gather(*aws)`、`inspect(*values)`、`ToolCallError` 与 `Image` 句柄（兼容 `import tools`）。只读子调用按 `max_parallel_sub_calls` 滚动并发，写入/命令自动串行；超长输出落盘 `artifact://`；禁止在 `RunCode` 内递归调用 `RunCode`、`Python` 或控制类工具。
- **解释器与隔离**：默认 `subprocess-python` 后端（Unix-only）经独立 FD 3 通信且不挂载 `$HOME`，要求 **`python3` ≥ 3.10**（低于 3.10 启动即报错；macOS 15 自带 `/usr/bin/python3` 为 3.9.6，请通过 `[ptc].python_executable` 指定 Python 3.10+ 或将其置于 `PATH` 前部）。
- **云 API 实测对比**（同分析任务均值，见[PTC 模式收益实测](../development/benchmarks/ptc-modes-2026-11-27.md)）：开启 `tool` 模式后工具回传总量下降 **76.3%**（79.7KB → 18.9KB），非缓存输入下降 **63.3%**（40.4k → 14.9k），总 prompt 下降 **56.0%**（185.3k → 81.4k）。

## MCP 工具扩展（`mink-mcp`）

连接外部 MCP（Model Context Protocol）服务器，将工具、资源与 Prompt 按信任与暴露策略接入会话。

### 配置分层与信任钉扎

| 来源 | 路径 / 参数 | 默认信任 | 说明 |
|---|---|---|---|
| 用户级 | `~/.mink/mcp.json` | 信任 | 全用户工作区可用 |
| 显式文件 | `--mcp-config PATH` | 信任 | 单次运行加载 |
| 项目级 | `<cwd>/.mcp.json` | **不信任（fail-closed）** | 未经 `--trust-project-mcp` 钉扎前不展开 `${ENV}`、不启进程、不发 HTTP |
| 禁用开关 | `--no-mcp` | — | 跳过全部 MCP Server |

项目级 `.mcp.json` 按路径 + SHA-256 哈希钉扎至 `~/.mink/mcp-trust.json`（权限 `0600` + `fs2` 锁），内容变更须重新确认；损坏或未信任项目配置仅记告警，不阻断启动。

### 传输配置与暴露模式

支持 `stdio`（强制 `env_clear()` + `kill_on_drop` + 密钥脱敏）与 `streamable-http`（仅 `http://`/`https://`，禁跨站重定向）两种传输：

```json
{
  "exposure": "auto",
  "direct_tool_limit": 12,
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "${WORKSPACE_DIR}"],
      "env": { "NODE_ENV": "production" },
      "cwd": "${WORKSPACE_DIR}"
    },
    "docs": {
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer ${MCP_DOCS_TOKEN}" }
    }
  }
}
```

- **暴露模式**：`direct`（直接注册原生工具）、`meta`（仅暴露 `McpSearchTools`/`McpCallTool` 等元工具以省前缀）、`auto`（默认：工具数超过 `direct_tool_limit` 或含 `additionalProperties`/`oneOf`/`anyOf`/`allOf`/`patternProperties` 等开放/复合 Schema 时自动降级为 `meta`）。
- **二进制媒体**：图像/音频输出写入隔离临时目录 `mink-mcp-media-<uid>`（Unix `0700`/`0600`），单次上限 16 MiB、单响应最多 16 块。
- **各端入口**：终端用 `/mcp` 查看状态；`mink-server` 仅加载用户级 `~/.mink/mcp.json`（支持 `GET /api/mcp` 与 `POST /api/mcp/reload` 热重载），显式收紧 `enabled_tools` 时按严格交集裁剪（需全部放行 MCP 可在白名单加入 `"mcp:*"`）；Rust 嵌入见[Rust 集成](../integration/rust.md)。
