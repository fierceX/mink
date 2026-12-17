# 会话、计划与多模态

> 适用版本：`v1.0.0-rc.1`

围绕日常多轮协作，本页涵盖 **SessionFormat v2** 会话管理与离线完整性检查、运行中安全边界引导、Plan/Todo 事务进度，以及多模态图片输入。

## 会话管理与恢复

可写恢复要求 **SessionFormat v2** 会话目录（含 `session-format.json` v2 与消息持久地址）。旧版 v1 会话不会出现在列表中，按 ID 或别名恢复会报格式不兼容；历史目录迁移见[升级到 1.0](../start/upgrading.md)，切勿手工编辑 `session-format.json`。

### 常用命令

```bash
mink -m flash --session my-fix "fix the bug"   # 命名会话（不存在时创建并记录 alias）
mink -m flash --session my-fix -i              # 恢复命名会话
mink -m flash --continue -i                    # 恢复最近修改的会话（重放最近 10 轮）
mink --list-sessions                           # 列出当前项目下的 v2 会话
```

- `--session NAME` 依次按 alias、完整 ID、ID 前缀与 title 匹配；参数值必须非空且不以 `-` 开头。
- 多个进程访问同一会话目录时由 `session.lock` 互斥；遇到锁冲突请确认占用进程，勿强行删除锁文件。
- 共享目录中若新会话初始化中途中断并残留 `.mink-initializing`，其他健康会话仍可正常恢复；请停止写入并保留该目录核查，勿把标记复制到损坏目录。
- 活跃 Goal 持有调度权期间，普通独立任务返回 `busy`（运行中引导仍可用），需先暂停目标再提交独立任务。

### Session Layout 与目录结构

`MINK_HOME`（默认 `$HOME`）为持久化根目录，不同入口使用不同 layout：

| Layout | 会话目录路径 | 默认入口 |
|---|---|---|
| `project` | `HOME/.mink/projects/<project_key>/<session_id>/` | CLI、`mink-server`、裸 `mink-core` |
| `home` | `HOME/.mink/sessions/<session_id>/` | Python SDK |
| `direct` | `HOME/<session_id>/` | 显式共享根配置 |
| `isolated` | `HOME/` | Rust `AgentOptions`、子代理 |

典型会话目录内容：

```text
~/.mink/projects/<project_key>/<session_id>/
├── session-format.json  ← 格式声明（version=2）
├── session.json         ← 元数据：alias、title、时间戳、可选 provider_selection
├── conversation.jsonl   ← 只追加对话消息（v2 持久地址 _mink.turn_seq / step_seq）
├── events.jsonl         ← 事件日志
├── turns.jsonl          ← 轮次边界与 addressed_turn 索引
├── usage.jsonl          ← LLM 请求级 Token 明细
├── stats.json           ← 累计统计
├── context-state.json   ← 首次压缩后生成（active_start + 滚动摘要）
├── summary.txt          ← 压缩摘要可读副本
├── plan.md / plan.draft ← 已确认计划 / 未确认草稿
├── todos.json           ← 首次 Todo 变更后生成
├── inputs.json          ← InputInbox 持久输入与 revision
├── attachments/         ← 剪贴板/Web 图片附件暂存副本
└── artifacts/           ← 超长工具输出与 index.jsonl
```

### 离线完整性检查

停止对会话的所有写入后，运行只读检查命令（不获取写租约、不调用模型、不改写磁盘）：

```bash
mink session check my-fix
mink session check ~/.mink/projects/<project_key>/<session_id> --json
```

| 状态 | 退出码 | 含义与建议处理 |
|---|---|---|
| `ok` | `0` | 本次检查未发现异常 |
| `recoverable` | `2` | 存在尾行截断等可恢复问题；先备份，再由兼容版本打开续写后复查 |
| `needs_review` | `2` | 存在未决外部副作用、未完成事务或检查范围限制；核对工作区后再决定是否重试 |
| `corrupt` | `2` | 存在损坏或矛盾；保留原件并在副本排查，必要时从备份恢复 |
| `unsupported` | `2` | 未知版本或必需特性；请使用兼容版本 |

报告列出根会话物理行数、逻辑消息数、相对文件名与问题代码（最多展示 100 条，超出计入 `omitted`）。

## 运行中引导（Guidance）

任务执行期间，TUI 与 Web 输入框保持可编辑，可直接提交补充约束或纠偏意见：

- 提交后先进入 `InputInbox` 显示 `Accepted; waiting for safe boundary`（仅表示持久接收），在工具批次完成持久化、进入下一安全边界后写入正式历史并回显 `[Added to context]`（不保证模型已遵循）。
- 停止、失败或重启时尚未消费的输入转为 `unapplied`，可通过 TUI `/inputs`（或 Web 输入队列）查看、编辑、撤回或显式续发，运行时绝不自动执行。
- 引导属于当前父 turn，不打断在途 LLM 请求或已接受工具批，也不重置轮次上限、格式恢复窗口或账单 turn。

## 计划与待办（Plan & Todo）

Plan 管理已确认的总体方案，Todo 管理逐项执行进度；两者各自拥有独立磁盘权威文件与事务边界，请交由模型内置工具维护，不要手工编辑状态文件。

### 计划生命周期

当 `PlanDraft`、`PlanConfirm`、`PlanClear` 三个内置工具同时处于当前已解析工具面时，运行时自动加载计划工作流：

```text
PlanDraft（写入 plan.draft）→ 用户审阅 → PlanConfirm（原子发布 plan.md + confirmed transition）
  → TodoRead / TodoWrite / TodoAdvance 推进 → PlanClear（清理 plan.md + cleared transition）
```

- `PlanDraft(content)`：保存草稿，传入空字符串表示取消草稿；若已有已确认的 `plan.md` 则拒绝新建草稿。
- `PlanConfirm()`：将 `plan.draft` 原子重命名为 `plan.md`，并在成功工具结果后追加 `confirmed` 转换记录。
- `PlanClear()`：清理 `plan.md` 与残留 `plan.draft`，追加 `cleared` 转换记录。

### 待办与 Revision 乐观锁

- 模型先调用 `TodoRead` 获取当前最高可见 `revision` 与稳定条目 ID，再通过 `TodoWrite` 增删改条目、通过 `TodoAdvance` 推进状态（单个 batch 允许多个 `in_progress`）。
- 写操作携带 `revision` 做乐观并发校验；过期时先重读再重试。磁盘 `todos.json` 为权威快照，对话中的 `<current-todos>` 为模型可见投影。
- **与压缩和选择投影协同**：`PlanConfirm`/`PlanClear` 不强制压缩；已确认计划转换、未确认草稿与最高 `todo_revision` 均受选择投影保护不被误折；大段计划正文滑出窗口后自动挂载 `<active-plan-checkpoint>`。派生展示按输入预算 1/8 有损截短，权威文件与 `TodoRead` 始终完整。工具 schema 见[工具参考](../reference/tools.md#todoread)。

## 多模态图片输入

前置条件：当前模型支持图片输入且已开启能力（开关与限额见[配置参考](../reference/configuration.md#多模态图片输入)）。无论通过本地路径、剪贴板粘贴还是 Web 上传，附件文件都只是传输副本——**只有模型调用 `Read` 捕获后，图片才会进入模型图片上下文**。

### 本地路径读取

在消息中提供图片绝对路径并要求读取。`Read` 校验魔数、MIME 白名单与字节/边长/像素限额后写入内容寻址缓存；后续轮次该图片自动投影为文本占位，需再次查看时可让模型执行 `Read image://sha256:<hex64>`。当前不支持远程 URL 直通。

### macOS 剪贴板粘贴（TUI `Ctrl+V`）

- 在 Full/Inline TUI 中按 `Ctrl+V` 读取剪贴板 `PNGf` 数据，校验通过后内容寻址存入 `<session>/attachments/<sha256>.png`（权限 `0700`，重复粘贴复用文件）。
- 输入框上方展示已暂存列表（如 `[image #1 1440x900 220KB]`），空输入按 `Backspace` 移除末张；提交时自动追加 `[Attached image: "<绝对路径>" - Read it to view.]`。斜杠命令不消耗待发图片；文本会话按 `Ctrl+V` 仅提示不可用，不读剪贴板。
- 默认使用 `Ctrl+V` 是因为 macOS 终端会拦截 `Cmd+V`；可在终端将 `Cmd+V` 映射为发送 `0x16`（支持 Kitty keyboard protocol `Super+V` 的终端亦会自动识别）。

验证真实剪贴板链路（需剪贴板已有图片）：

```bash
cargo test -p mink-cli --features tui -- --ignored --nocapture clipboard_smoke
```

### Web 工作台上传

Web 支持选择、粘贴或拖放 PNG / JPEG / GIF / WebP（最多 8 张，受会话能力交集与 16 MiB 上限约束）。已创建会话可单独发图；空白新对话首条消息必须包含文字，未发送附件仅存内存。接口与底层单次消费设计见[HTTP 与 SSE API](../reference/http-api.md#持久输入与附件)与[状态、投影与多模态](../concepts/context.md)。
