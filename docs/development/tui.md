# TUI 实现与维护

> 更新日期：2026-12-17

仅供仓库维护，不进入官网发布产物。性能数据与统一测量入口见[性能与验证](performance.md)与 [TUI 性能记录](benchmarks/tui-2026-10-04.md)。

## 定位与数据流

TUI 是 `AgentEventStream` 结构化事件的两种终端呈现形态：

- **`--tui` / `--tui=full`（默认）**：全屏 alternate screen + 应用内完整 transcript，支持鼠标滚动、卡片点击、可逆折叠与结构化详情视图。
- **`--tui=inline`**：原生 terminal scrollback，已提交内容不可改写，面向 SSH 与长日志。

两种模式共用同一套 `TuiSignal`、transcript reducer、session replay、Markdown 渲染、语义工具卡片、自动折叠策略、输入编辑、状态栏与结构化详情数据，差异仅在终端生命周期、viewport、鼠标路由与最终输出方式。

```text
LLM / ToolRunner
  → AgentEvent → TuiSignal → shared transcript reducer
  → TranscriptItem / Plan / Todo / Artifact / SubAgent state
        ├── Full projection   → application viewport + click map
        └── Inline projection → sealed/stable output + insert_before

events.jsonl / conversation.jsonl → replay decoder → same transcript reducer
plan.draft / plan.md / todos.json → startup loader → Plan / Todo detail baseline
```

任务与运行中引导经 `TuiRuntime.handle.stream_input` 进入 session 唯一持久 `InputInbox`（引导直接准入，不等待 broker 的当前 stream 结束）。输入区回执与 transcript 分离：仅在收到正式 `ConversationCommitted` 时发出 `GuidanceApplied`，仅在匹配 turn 的权威 outcome 到达时发出 `TurnFinished`。运行中按 Enter 不封口文本流、不新建计费 turn；停止期间保留草稿，`/inputs`、`/resume ID`、`/withdraw ID` 操作公开 Inbox 接口。含引导的历史恢复经公开 `SessionReader` 读取完整正式轮次后复用同一 reducer。

## 调度、渲染与双模式布局

### 异步调度与输入编辑

- **事件循环与节流**：主循环对 Crossterm `EventStream`、runtime signal、后台结果、Inbox `watch`（初始快照与订阅同锁）与绘制期限做异步 `select`。文本增量按 33ms 合并，键盘、停止与终态立即绘制，空闲不重绘；单批 signal 最多 512 项或 4ms，Inline 每批最多插入 256 行并在批次间让出执行。
- **后台任务与陈旧丢弃**：文件选择器、历史恢复、Artifact、子代理详情与 Inbox 操作均在后台执行；查询携带 `operation generation`，准入回执捕获草稿 revision，迟到回执不清空后续新输入。撤回/续发已有 Inbox 项不影响未发送草稿与图片，编辑仅更新文本，待发送图片仅由新提交消耗。
- **编辑、快捷键与通知**：输入移动与删除按 grapheme，视觉上下保留目标列；`Home`/`End` 针对逻辑行，`Ctrl+A`/`E` 针对整份草稿；`Ctrl+Z`/`Alt+Z` 撤销/重做（整次粘贴为一项编辑）；`Esc` 关闭覆盖层或返回主界面不退出，`Ctrl+D` 仅在文字、附件、上传与准入全空闲时退出。macOS 通知优先发单条终端原生 OSC 9（Ghostty/iTerm2/WezTerm 不另发平台通知）；其他已识别 bundle 终端可选 `terminal-notifier -activate <bundle>`，禁止 AppleScript 回退。

### 共用渲染与双模式实现

- **共用渲染器**：工具调用与结果按 `tool_use_id` 合并，直接消费 `PresentedToolResultDisplay`（`ToolStatus`、`ToolResultKind`、`ToolPresentation` 与 Artifact 元数据），绝不从展示文本反解析状态；旧记录缺状态显示“状态未记录”。含 Artifact 的折叠卡片保留首个 `artifact://ID`，详情有界读取 ≤256 KiB；Plan/Todo/Artifact 详情先按扣除水平 padding 的宽度折行再计算垂直滚动范围。
- **Full 模式**：`TranscriptItem` 维护稳定 ID、revision 与宽度缓存，Fenwick 高度索引仅定位与复制可见视口行并生成可见点击区域（不保留整份展平副本）。追加/结果/折叠只标脏单条 item；宽度变更按 2048 项/4ms 分批重排。详情按资源身份/revision/宽度缓存，纯滚动只切片。阅读意图保持为跟随或「消息 ID + 内容偏移」锚点，仅提交任务、`Ctrl+L` 或 `/latest` 恢复跟随。
- **Inline 模式**：主视图不启用 mouse capture，动态 viewport 高度 8–12 行，仅提交自 `inline.committed` 起的连续 sealed 前缀（每批 ≤256 行，写入成功才推进位置，失败直接退出不重试）。已提交项释放正文、presentation 与行缓存，保留轻量 ledger，子代理详情按需经 `SessionReader` 恢复。流式 Markdown 增量扫描完整行，围栏须匹配字符、长度与完整闭合行，不确定结构保留可变尾部，不做任意截尾；空闲时保留最后一个 sealed item，新工作开始后再提交。详情视图临时切入 alternate screen，返回时恢复同一 inline terminal 对象而不重建 viewport。

## 核心不变式

- 实时流与历史重放必须经过同一个 reducer，工具调用与结果仅按稳定 `tool_use_id` 合并（不得按工具名猜测）。
- Full 与 Inline 共用同一套工具卡片与 Markdown 渲染器；Full 的 `collapse_overridden` 仅影响交互投影，Inline 只输出自动折叠终态且不重复写入 scrollback。
- Todo mutation presentation 归并到权威 Todo 状态；缺失结果的 replay 工具调用与终止前的未完成项必须封口。
- 输入光标始终落在 grapheme/UTF-8 字符边界；Artifact 详情上限 256 KiB；目标标记与目标卡片只能源自结构化载荷（`GoalUpdated`/`GoalSnapshot` 与 `_mink.goal_message`）。

## 消息类型 × TUI 呈现矩阵

每类消息在 **live**（`TuiSignal`）、**restore**（`conversation.jsonl`）与 **events**（`events.jsonl`）下的呈现结论（“隐藏”为有意设计，字段一律取自结构化载荷）：

| 消息家族 | 结构化来源 | live | restore | events |
|----------|------------|------|---------|--------|
| 用户正文 | `role=user` 字符串行 | `> 预览` | `> 预览` | `user_input` → `> 预览` |
| 引导输入 | `_mink.guidance` + `input_id` | 等 `ConversationCommitted` 后 `[Added to context]` | 同 live | 同 live |
| assistant thinking/text | `thinking`/`text` 块 | 流式 item | 流式 item | `thinking`/`text` 事件 |
| 工具 call/result | `tool_use`/`tool_result` + `_mink` | 按 `tool_use_id` 合并为工具卡 | 同 live | `tool_call`/`tool_result` 事件 |
| plan / todo 内部行 | `_mink.plan_transaction_id` / `_mink.todo_state_kind` | 隐藏 | 隐藏（详情读 `plan.md`/`todos.json`） | 无 |
| 压缩 checkpoint | `internal: true` + `<compacted-summary>` | 隐藏（仅显示 `Context compacted` 提示） | 隐藏 | `compact`/`retry` → Info |
| goal 契约 / adjudication | `_mink.goal_state_kind=contract` / `source=goal_adjudication` | 隐藏（详情走 `/goals`） | 隐藏 | 无 |
| goal 边界卡 | `_mink.goal_message`（draft/start/continuation） | **goal 卡** | **goal 卡** | 无 |
| `<current-goal>` round prompt | `_mink.internal` + 同 `goal_message` | 不渲染正文 | 由 goal 卡替代 | 无 |
| goal ended 事实行 | `_mink.goal_state_kind=ended` | `announce_goal` 提示行 | `Goal <id> ended (revision N)` 事实行 | 无 |
| goal 生命周期事件 | `goal_updated` | `GoalUpdated` → 状态标记/详情 | — | `ReplayEventKind::GoalLifecycle`（不渲染） |
| 子代理 | `SubAgentStatus`/`Output`/`Stream` | 卡片 + 详情入口 | 卡片（ledger 恢复） | `sub_agent_*` 事件 |
| 错误/信号/retry/compact | Error/Info/Signal | 类型化行（清洗后） | events 路径重建 | `error`/`retry`/`stop` |
| artifact 引用 | `ToolResult.artifacts`/`_mink.artifacts` | 卡片尾部 `artifact://ID`，点击或 `/artifact` 进详情 | 同 live | `tool_result` 事件 |

## 测试与性能验证范围

```bash
cargo test -p mink-cli --features tui
cargo test -p mink-core
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
make feature-matrix
python3 scripts/bench-tui.py
cargo build -p mink-cli --no-default-features --features tui
python3 scripts/verify-tui-pty.py target/debug/mink
python3 scripts/verify-tui-pty.py target/debug/mink --tmux
```

- **单元测试覆盖**：参数解析（`--tui`/`full`/`inline`）、工具 call/result 合并与 v2 replay、`ToolResultKind` 语义色、Full 点击与可逆折叠、Inline sealed boundary 与无重复提交、Markdown 尾行处理、UTF-8/grapheme 输入、三类 Goal 边界卡与 ended 事实行恢复（含 `session_fixture_restores_goal_cards_and_never_echoes_internal_rows`）、内部行绝不作为用户正文回显、子代理详情跟踪与 Artifact 卡片保留。
- **PTY 端到端验证**：`verify-tui-pty.py` 本地车道（Full + Inline）除基础场景外完整驱动一次 Goal 生命周期（草案讨论 → 确认 → 执行 → 审核 → 结束），校验父子 system prompt 公共前缀越过 `<environment>` 及重启后卡片恢复；`--tmux` 与 `--ssh` 车道覆盖基础场景。
- **性能基线与已知边界**：基准覆盖 1k/10k 消息、40/80/120/200 列、长 Markdown、256 KiB 详情、多子代理与 32 项输入，断言暖缓存输入帧不扫描历史、详情滚动不重解析。本地与实际 SSH 样本满足暖缓存输入帧 p95 ≤16ms、输入到绘制 p95 ≤50ms（SSH 24.75–42.29ms）；1 MiB 连续段落/增长表格更新绘制 p95 为 21.924/28.671ms（未同时测重输出下输入延迟），Artifact 详情当前上限 256 KiB 且无后续分页。
