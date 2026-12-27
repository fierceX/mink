# 状态、投影与多模态

> 适用版本：`v1.0.0-rc.2`

本页深入说明 Mink 的持久化会话格式、内存分层、崩溃恢复与 `InputInbox` 协议、非破坏式压缩与**选择投影（`fork_curator`）**、多模态读图单次消费机制，以及事件日志与关闭预算设计。

## 持久化布局与原子发布

会话目录由 `home`、`cwd`、`session_id` 与四种 `SessionLayout`（`project` / `home` / `direct` / `isolated`）确定，具体目录结构见[会话、计划与多模态](../guides/collaboration.md#session-layout-与目录结构)。

- **SessionFormat v2 边界**：新会话写入 `session-format.json`（`version: 2`, `required_features: []`），`conversation.jsonl` 每条记录携带持久逻辑地址 `_mink.turn_seq` / `step_seq`。未标记或 v1 目录不进入可恢复列表，不在线迁移（升级步骤见[升级到 1.0](../start/upgrading.md)）。
- **原子初始化发布**：共享布局在同级 `..mink-reserve-` 临时目录创建并同步空哨兵，排他重命名后正式目录即带有 `.mink-initializing`，按 `session-format.json` → `session.json` 顺序写入（失败回滚前者），全部成功后删除哨兵。目录扫描自动忽略带空哨兵、无元数据、无正式历史且尚未写入格式声明或已写入合法 v2 声明的初始化目录，但已发布目录元数据损坏仍报错。
- **端点绑定持久化**：`session.json` 可记录 `"provider_selection": {"version": 1, "provider": "local", "revision": 3}`（临时模型覆盖、URL 与密钥不落盘），在租约与元数据锁下原子替换。

### 内存五层模型

1. **`ImmutablePrefix`**：承载 `system_prompt`、`tools_json`、`dependency_fingerprint` 与联合 `fingerprint`，会话期间保持稳定以命中前缀缓存；漂移即丢弃重建。
2. **`ConversationStore`** 只追加 JSONL 日志。写入前检查尾行换行，短写时在原文件对象上回滚到追加前的长度并同步。无法确认回滚或同步结果时，运行时报告持久化故障并阻止后续写入。内存仅缓存 `active_start` 之后的活跃后缀，压缩提交后同步裁剪。
3. **可变会话状态**：`context-state.json`、`plan.md`/`plan.draft`、`todos.json`、`goal.json` 均以同目录临时文件 + `rename` 原子发布（落盘成功后才更新内存）。
4. **`VolatileScratch`**：每次新用户输入重置的状态（`StormBreaker`、`TurnCompactor`、`ToolSignalProcessor`、`DecisionEngine`、中断标志）。
5. **Session Artifacts**：超长输出独占写入 `artifacts/<id>.txt` 并追加 `index.jsonl`，工具结果仅保留摘要与 `artifact://<id>` 引用。

## 崩溃恢复与持久输入协议

- **启动扫描与未闭合调用**：可写会话全程持有跨进程 `fs2` 独占租约（`SessionLease`）。启动单次扫描历史：截去崩溃残留的半截尾部（已换行损坏直接 fail-closed），核对逻辑地址与工具调用/结果配对，结算未完成 Plan 事务；未闭合工具调用生成合成结果并标记 `_mink.execution_outcome = "unknown"`，绝不自动重放工具。
- **`InputInbox` 原子交接**：Web 与 TUI 共用同一持久输入状态机：`pending → applying → applied`；停止、失败或重启时尚未消费的输入转为 `unapplied`（仅允许显式 `resume`，绝不自动执行）；撤回为 `withdrawn`。`request_id` 绑定原始内容幂等去重，编辑/撤回校验 `revision`（单条限 128 KiB，未消费上限 32 条）。重启时比对完整正式历史自动对账，重复或不一致 fail-closed。
- **引导边界**：运行中引导在工具交换持久化后、下一轮请求与压缩检查前顺序消费；正常 `Stop` 与引导准入共享 Inbox mutex，确保不会竞态丢消息。

## 非破坏压缩与选择投影（`fork_curator`）

### 事实层、视图层与资源层分离

传统长对话压缩往往直接改写历史，既不可逆又打碎前缀缓存。Mink 将「记录发生了什么」与「这一轮给模型看什么」彻底拆开：

```text
  事实层（conversation.jsonl 只追加） ──只读派生──▶ 视图层（可逆投影）
        │                                                 │
        └──────────────────按需拉取────────────────────────┴──▶ 模型工作窗口
                        资源层（session:// 只读回查）
```

### 选择投影（`fork_curator`）的硬约束

选择投影把“何时折叠、何时恢复”交给隔离的只读 Fork Curator 子流程，并用硬规则锁死边界：

1. **只选择，不生成**：Curator 只能提交省略区间 `[#s, #e)` 或恢复区间 `restore`，不能改写或编造替代正文。
2. **视图自描述与可回读**：frozen header 标注估算规模，每段省略区在原位留下语义时间线墓碑（共享 `label_entries_for_range`，保留最早 1 条 + 最新 23 条），原文随时可通过 `session://current/message/<idx>` 或 `session://current/turns` 读回。
3. **不可遗忘集合与配对完整**：当前轮次开场 user prompt、同轮 human guidance、最新 `todo_revision`、最新未取消 `PlanDraft`、已确认 Plan 最新 transition 与证据尾部（最近 3 条 `tool_result`，估算封顶 8000 tokens，最新一条必留）永不折叠；已完成历史轮次可整轮折叠；工具调用与结果必须成对保留或省略。
4. **严格收敛与冷却**：同一用户输入内硬上限 8 次（`MAX_VIEW_RESELECTIONS_PER_TURN`）；距上次成功提交增量不足输入限额 10% 时跳过；主动纯省略要求净降 ≥30%（存在未解析省略区间时提高至 50%），自动触发要求 ≥10%；Curator 最多 5 轮，只能用 `Read`/`Grep` 访问 `session://current*` 并复用主会话缓存前缀，其用量以 `UsageKind::SubAgent` 计入父会话。
5. **Plan 投影保护**：`plan.md` 存在时以最新 `confirmed` transition 与 `<active-plan-checkpoint>` 为权威；仅当确认草稿正文已离开活跃窗口时才挂载 checkpoint，避免重复。

### 与滚动摘要及应急 Checkpoint 的协同

选择投影负责**消息级整段剥离**，滚动摘要负责**单条大输出内部提纯**。两者按固定管线协同：**先由选择投影摘除已完成阶段，当活跃内容仍逼近硬预算时再由摘要压缩接管**（摘要器同样基于已投影前缀工作，延续缓存命中）。

- **同轮可重复与净降门控**：auto、preflight、overflow 共用同一引擎入口，auto 要求净降 ≥10%，强制路径要求严格下降（`saved > 0`）；`context_compact_tail_tokens` 与 `context_compact_max_output_tokens` 为软目标，空间紧张时自动收紧。
- **退化切点与应急 Checkpoint**：超预算且摘要侧不可用时，不调用 LLM 构造确定性有损投影（`trigger=emergency`），按「有损标记 → 当前请求头尾 → 上份摘要 → 最近已完成工具事实与 `artifact://`」优先级裁剪；连最小工作空间都装不下时返回 `context_unavailable` fail-closed。

## 多模态读图与单次消费

多模态读图（v7 协议）采用**「`Read` 捕获 → 内容寻址缓存 → `image://` 引用 → 请求期单次物化」**四段式设计：

1. **能力协商**：每次启动与模型切换按「显式配置 `image_input` > backend 声明 > `Unsupported`」计算能力并生成指纹（写入 `model-capabilities.json`）；文本会话中 `image://` 为未知 scheme，fail-closed 且与纯文本行为逐字节一致。
2. **捕获与缓存**：`Read` 对本地文件做魔数嗅探（PNG/JPEG/GIF/WebP）、MIME 交集与字节/边长/像素校验，原字节两阶段原子写入 `<home>/.mink/cache/images/v1/<sha256>`（无索引文件、天然去重、不解码重编码）；对话历史仅存 opaque `image://sha256:<hex64>` 引用，不存 base64 与仓库路径。
3. **单次消费生命周期**：以最后一条 assistant 消息为界——其后的引用为**未消费批**，本次请求物化为 OpenAI `image_url` data-URL；其前的引用投影为确定性文本 `[Previously attached image: image://...]`，需要再看时可由模型调用 `Read image://...` 幂等重注。崩溃时宁可多发一次也不静默丢失画面。
4. **三层配额与降级矩阵**：单图捕获超限直接失败；单请求批上限默认 600 张 / 16 MiB（每批从 0 计数且批次间重置，历史旧图不锁死本轮新图）；请求体硬上限 32 MiB。**本轮新图物化失败必须诚实失败**，历史引用缓存缺失则降级为 `[image unavailable]` 文本；子代理不继承父图片缓存，fork 进来的父引用按 unavailable 降级。
5. **TUI/Web 附件通道**：TUI `Ctrl+V` 与 Web 上传仅将图片暂存到 `<session>/attachments/` 并生成路径提示，图片进入上下文的唯一契约入口仍是 `Read` 捕获链。

## 事件日志、反压与关闭预算

- **专用 writer 与丢失水位**：`events.jsonl` 由单线程 writer 串行追加，`EventLogWriter::flush` 返回累计 `send_lost + processed_lost` 水位（仅成功屏障才推进水位，确保丢失必被报告一次）。关键事件（`PrefixSnapshot`、`SignalRollback`、`SignalReplan`、`SignalHandover`、`PolicyEffect`）走异步 `log_critical_event` 并在 5 秒期限内等待真实落盘结果；诊断事件非阻塞投递。
- **进度字节预算**：`Text`/`Thinking` 在生产者侧受 1 MiB pending 预算约束，避免只取 `outcome()` 的消费者死锁；工具调用/结果等可靠事件不进进度预算且不丢弃；丢弃未完成 stream 触发当前 turn 取消。
- **分阶段关闭预算与 `UsageGuard`**：`AgentRuntime::shutdown()` 对各子系统分别施加 5 秒关闭超时并将阻塞刷盘移至 `spawn_blocking`。每个已发出的 LLM 请求由不可克隆的 `UsageGuard` 守护，若在收到 usage 前因取消或超时被丢弃，Drop 自动写入一条 `Unreported` 记录，确保请求不会从 `usage.jsonl` 消失。
