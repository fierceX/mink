# 会话与运行中引导

> 更新日期：2026-12-17

恢复任务，在安全边界补充要求。


## 操作起点

先用 `--session my-fix` 命名任务。恢复后核对目录和已有回复；任务运行中直接 Enter 提交补充约束。`Accepted` 仅代表持久接收，`Added to context` 才表示正式历史已接管；最终结果不等于模型已遵循每条引导。停止后的未应用输入须明确续发。

共享目录中若新会话在初始化时中断，其他健康会话仍可按 ID 恢复。若看到残留的 `.mink-initializing`，请停止相关写入并保留目录供核查。不要将标记复制到损坏的会话中。Direct 和 HomeScoped 下，同名残留目录不能直接复用，可以换名启动。

## 离线完整性检查

停止对会话的写入后运行 `mink session check my-fix`，也可直接传入会话目录。加 `--json` 输出机器报告。命令不获取写租约，不调用模型、执行工具或修复文件。并发写入期间各文件可能处于不同时间点，请停止写入后复查。

- `ok` 表示本次检查未发现异常，退出码 0。其他已生成报告的状态返回 2。
- `recoverable` 表示发现尾行中断等情况。先备份，再由兼容版本正常打开并在相关日志续写后复查。
- `needs_review` 表示有待核对的外部效果、日志引用、未完成事务或检查范围限制。对照原调用及实际工作区确认结果后再决定是否重试。
- `corrupt` 表示发现损坏或矛盾，请保留原件，在副本上排查，必要时从备份恢复。
- `unsupported` 表示有未知版本或必需特性，请使用兼容版本。

报告包含根会话的物理行数、逻辑消息数、相对文件名和问题代码。行号从 1 开始。最多展示 100 条，超出部分计入 `omitted`。检查覆盖工具配对、压缩区间、快照与部分跨文件引用，无法验证模型输出真实性、外部操作是否成功或未同步数据在掉电后是否留存。

## 会话管理

可写恢复要求 v2 会话。旧会话不会出现在列表中，按 ID 或别名恢复时会提示格式不兼容。如需升级历史目录，可先停止对该目录的写入，再使用仓库离线脚本检查和升级：

```bash
python3 scripts/migrate_sessions_v1_to_v2.py ~/.mink/projects            # dry-run 预检
python3 scripts/migrate_sessions_v1_to_v2.py ~/.mink/projects --apply --backup-dir /tmp/mink-v1-bak
```

也可另起会话并保留旧目录供 Trace 只读导出；不要手工修改 `session-format.json` 或删除标记。

多个服务访问同一目录时，只有当前写入者可以回填首条文本。遇到锁冲突时先确认占用会话的进程，在原会话继续操作或等待其关闭，保留 `session.lock`。

### Session layout

`MINK_HOME`（默认 `$HOME`）是 session 持久化根目录。不同入口使用不同 layout：

| Layout | 最终 session 目录 | 默认入口 |
|--------|-------------------|----------|
| `project` | `HOME/.mink/projects/<project_key>/<session_id>/` | CLI、裸 `mink-core` |
| `home` | `HOME/.mink/sessions/<session_id>/` | Python SDK |
| `direct` | `HOME/<session_id>/` | 显式配置 |
| `isolated` | `HOME/` | Rust `AgentOptions` |

选择建议：终端用户用 `project`（按项目隔离）；Python SDK 用 `home`；Rust API 按任务建独立目录用 `isolated`；共享 Mink 根目录用 `direct`。

### 目录结构

```
~/.mink/
├── history
└── projects/<project_key>/
    └── <session_id>/
        ├── conversation.jsonl ← 对话消息（JSONL 追加，v2 持久地址）
        ├── events.jsonl       ← 事件日志
        ├── session.json       ← 元数据：alias、title、时间戳
        ├── session-format.json ← 格式声明（当前 version=2）
        ├── turns.jsonl        ← 轮次边界与 addressed_turn 索引
        ├── summary.txt        ← 压缩上下文快照
        ├── stats.json         ← Token 统计
        ├── context-state.json ← 首次压缩后生成
        ├── plan.md            ← 确认计划
        ├── plan.draft         ← 未确认草稿
        ├── todos.json         ← 首次 Todo 变更后生成
        ├── usage.jsonl        ← 首次 LLM 请求后生成
        ├── attachments/       ← TUI Ctrl+V 粘贴图片的暂存副本（内容寻址 PNG）
        └── artifacts/
            ├── index.jsonl
            └── <tool>-0001.txt
```

### 操作

```bash
mink -m flash --session my-fix "fix the bug"   # 命名会话
mink -m flash --session my-fix -i               # 恢复命名会话
mink -m flash --continue -i                     # 恢复最近会话
mink --list-sessions                            # 列出所有 session
```

`--session my-fix` 按 alias、完整 id、id 前缀和 title 匹配已有 session；匹配不到时创建新 session 并写入 alias。
值收紧：`--session` 后必须跟非空且不以 `-` 开头的参数（`--session` 裸用或 `--session -x`
直接报 missing value，避免与后续选项混淆）。
`--continue` 选择最近修改的 session，恢复时 replay 最近 10 轮 LLM 响应。

活动目标持有会话调度权期间，普通独立输入返回 busy（运行中引导仍可用）：先在终端或工作台暂停目标再提交独立任务，目标由显式 resume 继续；被拒绝的输入不会重启旧目标。
