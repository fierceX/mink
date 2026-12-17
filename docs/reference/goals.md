# Goal 契约

> 适用版本：`mink-goal` `0.3.0`（应用线 `v1.0.0-rc.1`）

跨轮目标（Goal）由独立 crate `mink-goal` 提供，是会话内版本化、有边界的多轮任务原语：目标形成、执行与独立审核三者分离；`GoalStore` 是唯一权威状态，通过 `goal.json` 与 `goal-transaction.json` 原子发布保持一致。纯 `mink-core` 宿主不挂载 `GoalPlugin` 时零开销；日常用法见[跨轮目标与 DAG 编排](../guides/autonomy.md)。

## 契约结构与草案形成

- **`GoalSpec` 字段**：`GoalSpec::new(objective)` 保留 `original_request`，默认生成一条 `subgoals`（稳定 `id`、`objective`）与一条 `criteria`（`id`、`subgoal_id`、`outcome`、`required_evidence`），默认验收模式为 `AgentReviewed`。`scope`、`constraints`、`suggested_actions` 分别记录范围、约束与建议动作（建议动作不构成完成条件或 Todo 权威状态）。
- **草案两段式创建**：
  - `goals().draft(spec, duration_secs)` 直接保存宿主构造的完整草案。
  - `goals().request_draft(spec, duration_secs)` 先保存 `draft_ready=false` 占位，再由 `goals().generate_draft(feedback)`（或带 CAS 校验的 `generate_draft_at`）开启冻结为只读探索权限（仅 `Read`/`Glob`/`Grep`/`GoalRead`/`GoalDraft`）的普通 turn，由模型调用 `GoalDraft { draft_id, revision, spec }` 提交 proposal。未保存有效 proposal 时不可确认。
- **确认启动**：`goals().confirm(id, revision)`（或带容量租约的 `confirm_and_start`）是宿主专有 CAS 操作，不向模型暴露。默认预算 **20 执行轮、60 分钟**（从确认时刻起算，草案讨论不计执行轮）。已确认契约不可由执行模型修改，需变更须取消并重建。
- **子命令与拼写保护**：`/goal` 子命令集为 `confirm`、`refine`、`pause`、`resume`、`cancel`、`clear`、`approve`、`reconcile`、`human`、`verified`、`budget`（终端与 Web 共用 `crates/mink-cli/src/tui/slash_commands.json` 契约）。首词与任一子命令编辑距离为 1（含相邻换位，如 `confrim`、`cancal`、`refne`）时直接拒绝并给出建议，避免误建目标。

## 状态机、操作权限与恢复

每个会话最多存在一个未结束目标。状态分为 `draft`、`active`、`paused`、`blocked`、`budget_exhausted`、`completed`、`cancelled`、`failed`（后三者为终态），执行阶段另存 `idle`、`executing`、`verifying`。

| 状态 | `resume` | 调整预算 | `pause` | `cancel` | `clear` |
|---|---|---|---|---|---|
| `draft` | 拒绝（须先 `confirm`） | 允许 | 拒绝 | 允许 | 拒绝 |
| `active` | 执行权空闲时允许 | 允许 | 允许 | 允许 | 拒绝 |
| `paused` / `blocked` / `budget_exhausted` | 满足恢复门槛时允许 | 允许 | 允许 | 允许 | 拒绝 |
| `failed` | 满足恢复门槛时显式重试 | 允许 | 拒绝 | 拒绝 | 允许 |
| `completed` / `cancelled` | 拒绝 | 拒绝 | 拒绝 | 拒绝 | 允许 |

- **失败与显式重试**：执行失败与 `finished`/billing/usage 同次原子发布为 `failed`，停止自动调度且不进入完成审核。宿主显式 `resume` 开启新 run，完整保留既有 iteration、用量、已提交工具交换与原绝对期限（不重放已提交调用；若已超时或耗尽额度须先调整预算）。暂停不冻结绝对期限；调整预算不自动恢复；`clear` 仅隐藏终态记录（API 与快照归一为 `null`）。
- **恢复门槛**：恢复前核对 `goal_id`/`revision`、运行时故障闩锁（`Faulted` 或持久化闩锁须重开会话）、工具面与工作目录一致性、宿主容量、未决副作用及预算。恢复位置由 `phase` 决定：`verifying` 或存有审核失败原因时复核同一候选（最后一轮亦可续审），其余阶段回 `idle` 开启下一执行轮。
- **启动策略**：`core SessionLease` 在恢复前获取；正常 shutdown 保留 `active` 意图。终端在 UI 接入后自动接起 `active`；Rust 宿主与 `mink-server` 须显式调用 `resume` 才启动带容量的 run。

## 独立审核与两阶段验收

执行轮正常结束后，正式历史 sync 与 `settle_iteration` 原子结算并进入 `verifying`（取消、中断、永久错误、恢复耗尽、信号终止与持久化故障绝不被审核覆盖为成功）。

### 候选绑定与角色隔离

- 宿主创建 `GoalReviewCandidate`（含 `goal_id`、`contract_revision`、`iteration`、`conversation_seq`、`reviewer_id` 与单调 `generation`）。
- **只读审核子代理**：fork 已提交的会话投影与历史，使用当前活动模型与共享 backend，工具面固定为 `Read`/`Glob`/`Grep`/`GoalRead`（**不含 `GoalReview`**，无写入、命令、自定义工具或递归委派权限）。
- **宿主提交轮**：运行时将审核报告存为父会话 artifact 并导入实际读取证据及 SHA-256 字节版本；随后宿主 Agent 在原会话内部提交轮调用 `GoalReview` 提交 `decision`（`continue`/`complete`/`blocked`）、`summary`、未完成时的 `next_step`（以及 `blocked` 时的 `blocker`、可选 `remaining_requirements`）。候选身份、报告与证据版本由 runtime 绑定校验（显式主代理工具白名单须包含 `GoalReview`）。

### 轻量继续、升级与阻断规则

- **轻量分流与三轮升级**：审核子代理读取末条正式 assistant 文本，若明确仅完成部分工作且下一步在契约内，可返回轻量描述性报告记入 `continuations`（不修改完整 `reviews`）。连续三轮 `remaining_requirements` 集合指纹（`contract_revision` + 排序要求 ID）相同时，强制升级为完整证据审核（标志先持久化，重启不清零）。
- **完成与阻断校验**：`complete` 必须具备独立审核报告与非空实际读取证据（执行者自述、Todo 完成、单项测试或 `Glob` 均不构成充分证据）。`blocked` 绑定外部类别、契约版本、受影响验收 ID 与依赖文件字节版本指纹，默认连续 **3 轮** 相同依赖事实才停止。
- **预算与失败恢复**：独立审核与宿主提交不消耗 Goal 执行轮数，但共用一次验收编排的 **600 秒上限**、绝对期限与 Goal Token 预算；宿主提交以 `goal_adjudication` 内部消息追加历史，不消费人类引导（新引导使完成提交失效）。审核或提交失败时持久化 `review_failure_reason` 与 `review_failure_stage`（`screening`/`inspecting`/`adjudicating`）；若有效报告仍匹配，恢复仅重试宿主提交，不重跑执行轮。

## 验收门槛与副作用对账

| 验收模式 | `completion_basis` | 触发条件与约束 |
|---|---|---|
| 独立审核（默认） | `agent_reviewed` | 独立审核满足契约且证据校验通过即完成 |
| 检查器验收 | `verified` | 通过 `Verifier { id }` / `checker_id` 对应检查器且证据未变；检查器修改证据时在同轮新建候选重审 |
| 人工批准 | `human_approved` | 独立审核与已配置检查器通过后进入 `blocked/verifying`，由宿主 `approve` / `approve_async` 带非空说明在期限内确认 |

检查器执行前持久写入 pending marker，已知结果与 `checker_records` 同次发布后关闭 marker；异常、超时或放弃等待扩展工具时保留未知副作用 marker，恢复后须人工核查并通过 `reconcile_effects`（CLI `/goal reconcile <证据>`）对账后方可继续，运行时绝不自动重放未知副作用或合成成功。

## 宿主接口汇总

- **Rust（`mink-goal`）**：启动前 `GoalPlugin::new().install_into(&mut options)`，启动后 `GoalEngine::attach(runtime.handle(), plugin)` 获取 `Arc<GoalEngine>`，提供 `draft`、`request_draft`、`generate_draft`/`generate_draft_at`、`confirm`/`confirm_and_start`、`cancel_draft`、`snapshot`、`subscribe`、`pause`/`resume`/`cancel`、`update_limits`、`approve`/`approve_async`、`reconcile_effects`、`clear`。带容量账本的宿主通过 `GoalRunLease` 在执行与退出期间占容量（等待人工验收时释放）。
- **Web（`mink-server`）**：
  - `GET /api/sessions/{id}/goal`（`?full=true` 拉取完整契约；优先活运行时，否则读盘；`hidden` 归一为 `null`）。
  - `POST /api/sessions/{id}/goal` 要求 `protocol_version: 2`，默认模型生成草案（提供 `draft_spec` 时可设 `generate: false`）。
  - `POST /api/sessions/{id}/goal/{action}` 必带 `goal_id`/`revision`（`confirm`/`refine`/`pause`/`resume`/`cancel`/`clear`/`budget`/`approve`/`reconcile`）；`budget.soft_token_limit` 为三态（省略保留、数字设置、`null` 清除，`0` 拒绝）。SSE `goal_updated` 与快照严格对齐发布边界。
- **缓存与 `GoalRead`**：`GoalRead` 无必填参数，返回 `{ goal, draft }`；稳定契约与动态轮次状态均在尾部或压缩 checkpoint 挂载，不进入 `ImmutablePrefix`，压缩后若契约被有损省略会明确提示调用 `GoalRead`。
