# 工具与能力解析

> 适用版本：`v1.0.0-rc.2`（`mink-core` `1.0.0-rc.2`）

Mink 的工具面解析、语义能力绑定、受约束前向工作流求值、执行与输出保护模型、只读 VFS 以及系统提示词所有权设计。具体工具参数见[工具参考](../reference/tools.md)。

## 设计目标与四层解析架构

通过 `enabled_tools`、审批策略、端点排除项、构建 feature、角色与文件系统后端，不同会话向模型暴露的工具集合可以自由变化。如果系统提示词仍静态描述全部工具，模型就会被不存在的能力误导；若为每对工具手写分支规则，又会导致组合爆炸。

Mink 通过四层不可变解析链将工具目录与系统提示词解耦：

```text
ToolCatalog
  │  tools.json schema + ToolExec 注册表 + ToolMetadata + feature 可用性
  ▼
ModelToolSurface
  │  当前模型唯一可见、可调用的工具集合
  ▼
ResolvedToolCapabilities
  │  显式 CapabilityOfferSpec 解析出的语义能力与 Provider 绑定
  ▼
ResolvedPromptWorkflows
  │  基于正向能力事实前向激活的跨工具规则
  ▼
PromptDocument → system prompt
```

核心原则：**Mink 生成的系统提示词与运行时引导中出现的所有工具引用，必须是 `ModelToolSurface` 的子集**；schema、执行门禁、恢复策略与提示词全部消费同一份解析结果，避免各自推导造成视图漂移。依赖方向严格单向（`prompt` / `runtime policy` / `tool runner` → `resolved tools`），工具模块不反向导入提示词工作流。

## 工具面门控与协议绑定

### 唯一解析入口与门控条件

`enabled_tools` 是唯一的工具白名单输入（`None` 用默认集、空列表全禁、显式列表精确选择；未知、重复或未编译工具启动前直接报错）。`ModelToolSurface` 在 session/prefix 构造前综合以下条件一次完成解析，并由 `ToolRunner::execute_all()` 在执行前复用同一 surface 形成纵深防线：

- **端点排除项**：在硬依赖检查与 PTC 分区前，从内置与扩展工具中移除端点排除项（子代理继承，端点切换前按同规则预检；工具集变化更新 prefix fingerprint，检索密钥不参与指纹）。
- **审批模式**：`[tools] approval_mode` 默认 `yolo`（全允许），`write` 允许 Read/Write 阻止 Exec，`always-ask` 仅允许 Read；`[tools.approval]` 支持单工具 `allow`/`deny`/`prompt`。因当前无交互式审批 prompt，需 prompt 的工具以 `ApprovalPromptUnavailable` 隐藏并 fail-closed。
- **角色、后端与特性**：
  - `sub_agent_depth` 达到 `sub_agent_max_depth` 时隐藏 `SubAgent`；scoped child 固定 `PtcMode::Off` 与 `auto_only` 上下文策略。
  - 只读 VFS 下 `Edit` 因缺少本地 editable snapshot provider 隐藏（显式白名单选中 `Edit` 启动报错）。
  - `RunCode` 仅在 `PtcMode` 为 `tool`/`exclusive` 时暴露（`off` 时显式选中报错）；`exclusive` 下 `Python`/`PythonSandbox` 迁入 `<ptc-sdk>`。
  - `SelectProjection` 仅在 `context_strategy = fork_curator` 且非 scoped child 时可用（策略不符但白名单显式选中直接启动报错）。
  - `PythonSandbox` 为 explicit-only 工具，未编译 `python-sandbox` feature 时以 `FeatureUnavailable` 隐藏；`WebSearch`/`WebFetch` 需端点开启 `web.client` 且具备有效独立检索凭据。
  - MCP 工具（`mcp__<server>__<tool>` 或 5 个元工具）由 `McpPlugin` 按 hub 就绪状态注册，宿主装配 `AgentOptions` 时重算白名单中的 MCP 名称，未就绪不致 `unknown tool`。
  - Goal 固定使用 `GoalRead`/`GoalDraft`/`GoalReview`（无默认 `GoalReport`），确认、验收与状态流转由宿主控制。

### `Edit` 协议绑定与按需编译

- **`EditMode` 单一物化**：`Edit` 不是运行时猜测的混合 schema，而是启动期根据 `edit_mode` 绑定为 `Hashline` 或 `Replace` 之一，对应互斥语义能力 `HashlineEdit` / `ContentReplaceEdit`。Hashline 维护会话级文本历史（30 路径、每路径 4 版本、全局 64 MiB）、seen-lines 与跨调用寄存器，仅在全锚点唯一映射且偏移一致时恢复 stale（不支持上游 Block locator，不引入 tree-sitter）；Replace 以 exact + 归一化行窗口 fuzzy 匹配工作，多高置信候选一律拒绝。
- **DeepSeek 联网双路径**：独立 `WebSearch`/`WebFetch` 走常规工具分发与输出保护；对话内置联网工具由 Chat Completions 服务执行，实时进度走流式事件、正式历史以终帧为准；原生开关全关时请求投影在预算估算前剔除历史签名，检索响应中的累计用量不用于提示词预算校准。
- **按需编译 `PythonSandbox`**：默认构建（`mink` 默认 `full-cli`、`mink-core` 与 `mink-server` 默认 feature）均不包含 `python-sandbox`（wasmtime）；需要 WASI CPython 沙箱时显式启用（约增加 30–40 MB）：

```bash
cargo build -p mink-cli --release --features python-sandbox
cargo build -p mink-server --release --features python-sandbox
cargo build -p mink-core --release --no-default-features --features sdk-bin --bin mink-core
cargo build -p mink-core --release --no-default-features --features "sdk-bin python-sandbox" --bin mink-core
```

## 执行模型、输出保护与只读 VFS

### 调度与结果双通道

所有工具实现 `ToolExec` 并声明 `ToolMetadata`（approval tier、结果类型、`mutating`、`storm_exempt`、`spawns_sub_agent`）。只读工具按连续批次并发执行，写入、执行、控制与 `SubAgent` 按调用顺序串行执行，避免读写竞态：

```text
ToolCallEvent
  → ModelToolSurface 执行门禁 → StormBreaker
  → 已知 parse_error / ModelFormat 直接返回 Failed(ArgumentInvalid)
  → ToolExec::execute()（内置工具走共享 decode helper，失败标 ModelFormat）
  → format_dispatched_result()（大小保护、noise filter、摘要、Edit diff）
  → PlanCommand 原地交接 / SubAgentCoordinator 收集延迟结果
  → finalize_deferred_results() 统一大小保护 → SignalCollector
```

- **结果双通道与 Artifact 落盘**：`content` 用于 UI 与默认结果，`conv_content` 非空时优先写入 `conversation.jsonl`。超过 `tool_result_max_bytes`（默认 `100000`，`TOOL_RESULT_MAX_BYTES` 可覆盖）的完整输出独占落盘至 `artifacts/<id>.txt`，结果保留摘要并附 `artifact://<id>`。
- **执行期可插拔接缝（fail-closed）**：`ToolExecutionGate`（异步门控，覆盖直调、PTC 嵌套与子代理）、`ToolOutputFilter`（落盘前脱敏/改写，改写 `Read` 自动失效 `FileSnapshotStore` 与 `ReadMemo`）与 `ModelRequestHook`（请求前单次 ephemeral block 注入），详见[扩展契约](../integration/extensions.md)。

### 轻量资源路由（`ResourceRouter`）

`Read` 作为内置资源读取入口，`ResourceRouter` 按 scheme 分发至各 handler（未知 URL-like scheme 直接 fail-closed）：

- `artifact://<id>`：读取被截断的工具完整输出（支持行 selector）。
- `skill://list`、`skill://list/all`（别名 `skill://all`）、`skill://<name>`、`skill://<name>/<relative-path>`：从当前 `CapabilitySnapshot` 列出或读取技能（仅文件系统技能支持子资源；列表描述经模型面硬化与 1,536 截断，`/list/all` 保留完整描述）。
- `rule://list`、`rule://<name>`：列出或读取可用规则。
- `session://current` 及 `/turns`（过滤内部轮次与工具噪音的干净逐轮投影，源自 `turns.jsonl`）、`/stats`、`/messages`（最近 40 条）、`/messages/all`、`/history`（有损 transcript）、`/artifacts`、`/todo`、`/plan`。

### 嵌入式只读 VFS

宿主可通过 `AgentOptions::with_read_only_file_system()` 注入同步 `ReadOnlyFileSystem`，替换普通路径上的 `Read`/`Glob`/`Grep` 后端，不新增工具或改动 schema：

- 未注入时严格走本地文件实现；`artifact://`/`skill://`/`rule://`/`session://` 始终优先走 `ResourceRouter`。
- 每次调用携带 `VfsScope { resource_session_id, agent_session_id }`（子代理继承 `resource_session_id` 以共享知识库分区，保留自身 `agent_session_id`）。虚拟路径按 POSIX 词法规范化，拒绝越过虚拟根目录与 NUL 字节。
- 工具层负责校验 glob/regex 并维护 100 KB 输出保护；后端须自行实现 `glob`/`grep` 并遵守 `max_files`/`max_results`。数据库适配示例见 [`crates/mink-core/examples/redb_vfs.rs`](../../crates/mink-core/examples/redb_vfs.rs)。

## 语义能力与受约束前向求值

### Capability Offer 与 Provider 决胜

工具名是实现细节，**语义能力**（如 `PathRead`、`EditableSnapshotRead`、`ResourceRead`、`ContentSearch`、`FileOverwrite`、`HashlineEdit`、`ContentReplaceEdit`、`ShellExec`、`FocusedVerificationExec`、`DataCompute`、`TodoInspect`、`TodoStructureMutation`、`TodoProgressTransition`、`PlanDraft`/`Confirm`/`Clear`、`Delegation`）是稳定的产品合同。每个工具通过 `CapabilityOfferSpec` 显式声明能力，不做“Bash 理论上能干一切”的隐式推导：

- **`available_if`（静态）**：在 prefix 构建期判定（如 feature 已编译、本地文件系统后端）。
- **`use_scope`（参数级）**：在实际调用点复用 executor 结构化解析逻辑复核（例如 `Bash` 满足 `ShellExec` 不等价于满足恢复守卫的 `FocusedVerificationExec`）。
- **确定性决胜**：同一能力有多个可用 provider 时按 `Specialized > Fallback` → `priority` 降序 → `catalog order` → 工具名字典序选出唯一 `primary`，其余作为诊断/路由用的 `alternatives`（不会在执行失败后自动切换代码路径）。

能力模型将规则规模从工具对的乘法增长降为 offer 的加法增长（$M$ 个读工具 + $N$ 个搜索工具只需 $M + N$ 条 offer 与 1 个 workflow）。

### 单调正向 Workflow 求值

跨工具规则不写具体工具名，只声明对正向 `PromptFact`（`ToolCapability(c)`、`SpecializedWithFallback(c)`）的 `All` / `Any` / `AllWithAny` 需求（不支持“没有某工具才启用”的否定前提，fallback 统一由 provider tier 表达）。

解析按七步单调推进至不动点：

1. 解析 `ModelToolSurface`。
2. 收集 surface 内且 `available_if = true` 的 offers。
3. 按决胜顺序生成 `CapabilityBinding`。
4. 校验**硬依赖**（如 `HashlineEdit` 依赖 `EditableSnapshotRead`、`ContentReplaceEdit` 依赖 `PathRead`、`TodoStructureMutation`/`TodoProgressTransition` 依赖 `TodoInspect`；不完整即隐藏或报错）。
5. 生成初始 `PromptFact` 集合。
6. 单次扫描激活满足正向事实的 workflows；互斥组先按 priority 与声明顺序选出唯一 winner 再提交，禁止环与自依赖，最多提交 $W$ 个 workflow 必然终止。
7. 从 bindings 渲染 workflow packs，并携带 `referenced_tools` 与 `consumed_facts` 接受结构化校验。

常见内建 workflow 包括 `search-then-inspect`、`hashline-edit`/`replace-edit`（互斥）、`specialized-provider-routing`、`specialized-mutation-routing`、`python-execution-routing`、`todo-inspection`/`todo-structure`/`todo-progress`、`plan-lifecycle` 与 `memory-recall`。

## 系统提示词所有权与缓存确定性

### Section 所有权与结构化校验

`PromptDocument` 将系统提示词划分为明确所有权层级：

| Origin | 加载与校验规则 |
|--------|----------------|
| `Core` | 工具无关的基础规范，不得硬编码可选工具名（`belief-awareness` 仅在 `SignalPolicy != off` 时生成） |
| `ExternalOverride` | MISSION 仅可覆盖当前存在的 allowlist core（`system-conventions`/`agent-identity`/`environment`/`execution-codes`/`belief-awareness`/`output-language`），覆盖 runtime-reserved section 直接 fail-fast |
| `Tool` | 仅在所属工具位于 surface 时加载，只引用该工具 |
| `Workflow` | 仅在正向事实满足时加载，工具名由 binding 注入；装配时校验 `referenced_tools ⊆ surface`、`consumed_facts ⊆ facts` 且 section ID 全局唯一 |
| `External` | AGENTS.md、rules、MISSION 自定义一级标题与 selected skills（独立于 `ResourceRead` 直接进入 `<selected-skills>`），不做静默工具名清洗 |

- **规范强度与精炼约束**：`system-conventions` 声明适用指令均须遵守，全大写 RFC2119 关键字仅标注规范强度，runtime section tag 仅划定边界且嵌套文本不建新作用域；workflow 的 `<critical>` 复盘保持 3–6 条，每条战术 bullet 不超 12 个英文词且单一主张。
- **有损技能索引**：skill index 解析 frontmatter（`name`/`description`/`when_to_use`/`hide`/`disable-model-invocation`）并清洗转义后，在有限窗口字符预算内（默认窗口 1%，夹紧 2,000–8,000 字符，`MINK_SKILL_INDEX_BUDGET_CHARS` 可覆盖）按来源降级裁剪描述，始终保留技能名；`skill://list/all` 与 CLI/TUI 保留完整描述。
- **动态状态隔离**：Plan（`<active-plan-checkpoint>`）、Todo（尾部 `<todo-event>`/`<current-todos>`）与压缩摘要（`<compacted-summary>`）均位于动态消息投影，不进入 `ImmutablePrefix`。

### 确定性与核心不变式

`ModelToolSurface`、`ResolvedToolCapabilities`、`ResolvedPromptWorkflows` 与 `CapabilitySnapshot` 均按稳定顺序与显式版本前缀生成 fingerprint，并汇总进入 `ImmutablePrefix` 的依赖指纹——相同输入必然产出字节级一致的 bindings 与 prompt，任何影响可见能力的变更必使前缀失效并重建。

核心验证原则要求同时断言“应出现”与“应消失”：工具移出 surface 后，其 schema、tool fragment 与依赖它的 workflow 必须一并消失；空 surface 不得输出任何工具建议；MISSION 不得覆写 runtime-owned section；capability 系统永不绕过审批、安全策略、沙箱或 `ToolRunner` 执行门禁。
