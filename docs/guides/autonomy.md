# 跨轮目标与 DAG 编排

> 适用版本：应用线 `v1.0.0-rc.1`（`mink-goal` `0.3.0` / `mink-dag` `0.1.0`）

当单轮对话不足以交付复杂任务时，Mink 提供两种互补的自主编排原语：**跨轮目标（Goal）**适合在单一会话内围绕明确验收标准多轮探索推进；**DAG 多步编排（`mink-dag`）**适合具备严格阶段依赖、确定性产物传递与批量并行展开的持久化工作流。

## 跨轮目标（Goal）

跨轮目标由独立 crate `mink-goal` 承载，在明确的范围、轮数、时间与 Token 预算内自主推进多轮任务，并由宿主编排独立只读审核或确定性检查器验收，执行者不能自行宣告完成。

### 创建草案与确认启动

在 REPL、Full/Inline TUI 或 Web 工作台输入 `/goal <请求>` 会先生成草案，不会立即执行：

```text
/goal 修复解析器并提供通过测试的证据
/goal refine 保留现有公开 API，补充边界条件测试
/goal confirm goal-ID REVISION
```

1. 模型先只读探索工作区，将需求整理为子目标、可观察验收项、约束与证据要求。
2. 审阅草案，可按需通过 `/goal refine` 调整（讨论不消耗执行轮数，但模型调用照常计费）。
3. 使用确切的 `goal-ID` 与 `REVISION` 执行 `/goal confirm`（或在 Web 目标面板确认）启动执行。草案阶段不可用 `resume` 绕过确认；已确认契约若需修改须先取消再重建。新目标默认预算为 **20 执行轮、60 分钟**（从确认起算）。

### 独立审核与三种验收门槛

执行轮自然结束后，宿主启动继承上下文的只读审核代理核查真实产物证据，再由宿主 Agent 根据报告调用 `GoalReview` 提交结论（自定义主代理工具白名单时须包含 `GoalReview`）：

- **独立审核（默认，`agent_reviewed`）**：全部验收项有充分证据时完成，否则进入下一执行轮；连续三轮指向同一剩余要求时自动触发完整证据复核；同一外部阻断需有真实读取证据且默认连续 3 轮才停止。
- **检查器验收（`/goal verified <请求>`，`verified`）**：除独立审核外，须通过环境变量 `MINK_GOAL_CHECK` 配置的固定命令（如 `MINK_GOAL_CHECK='cargo test -p my-crate'`，单次超时 60 秒，经现有 Bash surface 与审批链路执行）。未配置时工作台会标灰该选项。
- **人工批准（`/goal human <请求>`，`human_approved`）**：独立审核与检查器通过后进入等待人工验收状态，由用户在期限内执行 `/goal approve <核对说明>` 终结。

单次验收编排上限 10 分钟，受总期限与 Token 预算约束。审核失败或宿主未完成提交时，终端与 Web 均支持「重试审核 / 重试提交」，复用既有轮次与报告而不消耗新执行轮。

### 预算控制、恢复与副作用对账

```text
/goal pause
/goal budget 30 90 200000
/goal resume
/goal cancel
/goal clear
```

- **预算调整**：`/goal budget <总轮数> <从现在起的分钟数> [Token 软限额]`（省略软限额即移除限制），不会自动恢复目标。
- **暂停、重启与重试**：暂停不冻结绝对截止时钟。终端 `Ctrl+C` 暂停活跃目标；正常退出保留 `active`（终端重连自动接起，`mink-server` 与 Rust 宿主须显式恢复）。执行失败转为 `failed` 并停跑，排查后可 `/goal resume` 从已提交历史续跑（不重放已提交工具调用）。`completed` 与 `cancelled` 不可恢复，`clear` 仅隐藏已结束目标。
- **未知副作用对账**：扩展工具超时或取消留下未决外部副作用时，须先核查真实状态并执行 `/goal reconcile <调查证据>` 记录对账后方可恢复。
- **拼写保护**：`/goal` 后首词若与已知子命令仅差一处拼写（如 `confrim`、`cancal`），系统直接拒绝并提示正确写法，防止误建目标。

使用 `/goals` 查看完整契约与证据；权威状态机与字段契约见[Goal 契约](../reference/goals.md)。

## DAG 多步编排（`mink-dag`）

`mink-dag` 是可嵌入的单机持久化 DAG 调度库（crates.io `0.1.0`），可将多步 Agent 推理、白名单命令、条件分支、逐项并行展开（`map`）与汇合（`join`）组织为可缓存、可断点续跑、可观测的工作流。不需要 `mink-core` 或命令驱动时可设 `default-features = false` 并注入自定义 `Driver`。

### 工作流模块结构

工作流文件为声明 `schema = "mink-dag/v1"` 的 TOML 模块，`imports` 按相对路径加载子模块：

| 节点类型 | 职责 |
|---|---|
| `action` | 调用具体 `Driver` 执行单个任务（LLM 推理或白名单命令） |
| `graph` | 引用子图；配合 `map` 按条目摘要展开单层逐项并行子图 |
| `switch` | 按布尔条件或字段比较路由到不同分支 |
| `join` | 汇总多个上游节点的 `results` 与 `summary` |

- 输入引用支持 `input.name`、`node.port`、`node.outcome` 与 `map` 内的 `item`（末尾加 `?` 允许缺失并返回 `null`）。
- `when` 引用布尔端口；`after` 指定上游可接受终止状态。节点 `title` 仅用于展示，不计入 `Plan::fingerprint()`，改名不导致缓存失效。

为单个 `action = "mink"` 节点限制工具白名单、提示词与最大轮次示例：

```toml
schema = "mink-dag/v1"
inputs = { topic = "string" }
outputs = { answer = "review.text" }

[nodes.review]
action = "mink"
inputs = { topic = "input.topic" }
outputs = { text = "string" }

[nodes.review.spec]
prompts = ["inline:分析输入 {{inputs}}", "inline:复核并给出结论"]
tools = ["Read"]
max_turns = 8
```

### 嵌入运行、驱动与恢复语义

```toml
[dependencies]
mink-dag = "0.1"
```

通过 `Run::new(root, id, driver)` 链式配置：`with_concurrency(n)`（默认 `4`）、`with_deadline_ms(Some(ms))`（超时前已完成节点仍落盘检查点）、`with_observer(bus)`（`BroadcastObserver` 扇出 `run_started`/`attempt_started`/`attempt_finished`/`instance_settled`/`run_finished`，不含凭据与产物正文）、`with_reset(...)` 强制重跑指定路径、`with_retry_confirmed(...)` 放行已对账的 `external` 副作用节点。

运行返回 `Report`（`status` 为 `succeeded`/`partial`/`failed`/`timed_out`），`report.to_trace_json()` 输出自包含的 `mink-dag-trace/v1` JSON 拓扑报告。

- **`MinkDriver`（`mink` feature）**：在隔离 runtime 中执行 `file:`/`.md`/`.txt`/`inline:` 提示词与 `{{inputs}}` 插值，输出 `text`、`usage` 与文件端口；每次尝试默认独立 `cwd`/`home`，重试将旧文件归档至 `attempt.dir/previous/`；`extra_read_dirs` 仅允许受信宿主注入。
- **`CommandDriver`（`command` feature）**：执行宿主显式注册的 `programs` 白名单可执行文件，**不经过 shell**，`env_clear()` 后按 `inherit_env` 注入环境，Unix 独立进程组取消回收，stdout/stderr 各受 16 MiB 内存上限保护。
- **内容寻址缓存与部分成功**：`file`/`directory` 输出按 SHA-256 存入 `artifacts/`，下游 `mounts = ["port"]` 校验摘要后只读挂载至 `inputs/<port>`。`reused` 不写入持久化 `Outcome`，避免断点续跑引发下游雪崩重算。`map` 支持 `min_success`、`min_ratio`、`on_failure = "partial"` 与 `on_timeout = "partial"`。
