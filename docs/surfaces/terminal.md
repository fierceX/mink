# 终端与 TUI

> 适用版本：`v1.0.0-rc.1`

`mink` 提供非交互 CLI、REPL、Full TUI 与 Inline TUI 四种终端形态，共享同一套会话存储、斜杠命令契约与工具状态展示。完成[快速开始](../start/quickstart.md)后，在项目目录直接运行 `mink -i`、`mink --tui` 或 `mink --tui=inline` 即可进入交互会话。

## 四种运行模式

### 非交互 CLI

适合脚本调用、单次问答与流水线集成：

```bash
# 单次查询
./target/release/mink -m flash "explain this"

# 管道输入
cat main.rs | ./target/release/mink -m flash "review"

# Stream-JSON 结构化输出
./target/release/mink --print "list files"
```

prompt 为空且 stdin 为终端时自动进入交互模式；stdin 为管道或文件时自动读取作为 prompt。完整机器协议见[机器协议](../reference/protocols.md)。

### REPL（`-i`）

基于 rustyline 的轻量行编辑器：支持命令历史（持久化至 `~/.mink/history`）、Tab 补全与 `Ctrl+W`/`Del` 编辑；stderr 分色渲染 thinking、tool call 与正文，并通过终端标题栏实时显示模型、信念度与用量统计。

### Full TUI（`--tui` / `--tui=full`）

运行于 alternate screen 的全屏应用内工作台，支持鼠标滚动、点击展开/折叠工具卡片与右侧 Inspector 边栏（`Ctrl+B` 切换 `Turns | Todos | Plan | Status`），适合长时间编码与审阅。

### Inline TUI（`--tui=inline`）

将已封口的结构化轮次与工具卡片渐进写入终端原生 scrollback，仅在底部保留流式输出尾部、状态栏与多行输入区。不接管鼠标，适合 SSH、tmux 与偏好终端原生滚动的场景；查看详情面板时临时切入 alternate screen 并在退出时完整恢复原终端状态。

## 状态栏与信念度

TUI 状态栏与 REPL 窗口标题共用同一统计口径：

```text
flash B:0.73 T:12 R:45 I:200K(50%) O:20K C:400K(40%) [idle]
```

| 字段 | 含义 |
|------|------|
| `flash` | 当前活动模型名或别名 |
| `B:0.73` | 信念度（`0.0~1.0`）：初始 `0.75`；`>0.7` 顺利、`0.5~0.7` 偶有小错、`0.3~0.5` 频繁出错、`<0.3` 严重 |
| `T:12` / `R:45` | 真实用户对话轮次 / 累计已结算 LLM 请求数 |
| `I:200K(50%)` / `O:20K` | 输入 Token（未缓存 + 缓存读取，括号为缓存命中率）/ 输出 Token |
| `C:400K(40%)` | 当前上下文 Token 与窗口占比 |
| `goal:active 18/20` | 存在活跃或已结束目标时显示，点击或输入 `/goals` 打开只读详情 |
| `[idle]` / `·30s` | 工作状态（`idle` / `waiting` / `thinking` / `generating` / `tool` / `sub-agent` / `compacting` / `error`）与等待心跳 |

窄终端下状态栏优先保留工作状态，完整模型名与统计请用 `/status` 查看。

## 端点与模型切换

在 `~/.minkrc` 声明[命名 Provider](../reference/configuration.md#命名-provider)后，可用 `mink --list-providers` 查看端点，或用 `mink --continue --provider local` 显式指定续接会话的端点。

在 REPL 或 TUI 的轮次间隙：
- `/provider list` 查看端点目录；TUI 中直接输入 `/provider` 打开选择菜单。
- `/provider hosted pro` 切换端点并临时指定模型；`/model flash` 仅切换当前端点的模型。
- `/provider reload` 重读当前命名端点配置并重建运行时（保留宿主权限）。

运行中与活跃 Goal 期间锁定端点、模型切换与手动压缩；切换后请核对新端点的图片能力与预算，下一轮将把当前活跃上下文发往新端点。

## 快捷键与斜杠命令

以下操作未特别标注则在 REPL 与两种 TUI 中通用；标注 `TUI` 的仅适用于 Full/Inline TUI：

| 操作 | 行为 |
|------|------|
| `Enter`（TUI） | 空闲发送新任务；运行中提交运行中引导；停止期间保留草稿 |
| `Shift+Enter` / `Ctrl+J` / `Alt+Enter` | 输入框换行（`Shift+Enter` 依赖终端支持 Kitty keyboard protocol；`MINK_KEYBOARD_ENHANCEMENT=off` 可关闭探测） |
| `Ctrl+C` | TUI 运行中发起停止并等待权威终态（2 秒内再按强制退出），空闲退出；REPL 按原中断逻辑 |
| `Ctrl+D` | REPL 退出；TUI 仅在草稿、附件、上传与准入全为空闲时退出 |
| `Ctrl+V`（TUI，macOS） | 粘贴剪贴板 PNG 到 `<session>/attachments/` 并随下条消息附带绝对路径 |
| `Esc`（TUI） | 关闭补全、面板或返回主视图（主视图不退出） |
| `↑↓` / `Home` `End` / `Ctrl+A` `Ctrl+E`（TUI） | 视觉行与历史导航 / 行首尾 / 草稿首尾；`Ctrl+Z` / `Alt+Z` 撤销重做 |
| `PgUp` / `PgDn` / `Ctrl+L`（TUI） | 视口翻页 / 恢复正文跟随最新（`/latest` 同效） |
| `Ctrl+B`（Full TUI） / `Ctrl+P`（TUI） | 切换右侧 Inspector 边栏 / 打开轮次清单跳转（`/turns` 同效） |
| `/inputs` / `/resume ID` / `/withdraw ID`（TUI） | 打开持久输入面板（↑↓ 选择、`e` 编辑、`w` 撤回、`r` 续发或恢复失败草稿；`applying` 只读） |
| `/model NAME` / `/compact` | 切换模型 / 手动触发上下文压缩 |
| `/help` / `/status` / `/details`（TUI） | 打开本地帮助、完整统计或卡片/Plan/Todo/Artifact/子代理详情面板 |
| `/plan` / `/todos` / `/goals` | 查看计划、待办或跨轮目标详情 |
| `/skills` / `/mcp` | 列出已加载技能或 MCP Server 状态与告警 |
| `/artifact ID` / `/sub-agent ID` | 查看最多 256 KiB 的 Artifact 预览或子代理详情 |
| `/trace [open]`（TUI） | 只读导出当前会话自包含 HTML trace 报告（可选直接用浏览器打开） |
| `/theme [auto\|light\|dark]`（TUI） | 查看或切换配色主题（也可由 `MINK_TUI_THEME` 或 `[tui].theme` 配置） |
| `/web-search <词>` / `/web-fetch <URL>` | 发起独立联网搜索或网页读取轮次（需配置[网页搜索与读取](../reference/configuration.md#网页搜索与读取)） |
| `/goal <请求>` | 创建并管理有边界的跨轮目标，详见[跨轮目标与 DAG 编排](../guides/autonomy.md) |
| `/exit` / `/quit` / `/q` | 退出终端 |

未知 `/xxx` 命令会在本地拒绝而不发给模型；行首加空格（` /xxx`）可作为普通文本发送。

## 运行中引导、状态保真与桌面通知

- **运行中引导**：运行期间输入框持续可编辑，支持携带图片提交。输入上方先显示 `Accepted; waiting for safe boundary`，写入正式历史后回显 `[Added to context]`（不代表模型已遵循）。停止或重启后的未应用输入保留在 `/inputs` 中，需明确续发或撤回，不会自动执行。
- **阅读位与草稿隔离**：翻看历史时新输出、工具边界与窗口 resize 均保持当前阅读位置；撤回或续发已有输入不消耗未发送草稿与待发图片，编辑已有输入仅修改文本。
- **完整工具状态**：Full/Inline TUI 与历史重放保留结构化 `ToolStatus`（`Succeeded` / `Failed` / `Blocked` / `Interrupted`），缺少状态的旧事件标注「状态未记录」。
- **macOS 桌面通知**：Ghostty / iTerm2 / WezTerm 使用终端原生 OSC 通知；Terminal.app 在安装了 `terminal-notifier` 时点击可激活终端应用（不执行脚本、不使用 AppleScript 回退），未安装时保留终端通知与铃声。

会话恢复、计划/待办与剪贴板图片细则见[会话、计划与多模态](../guides/collaboration.md)。
