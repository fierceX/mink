# HTTP 与 SSE API

> 更新日期：2026-12-15

持久输入、快照与服务生命周期。

## 会话端点

`GET /api/providers` 返回脱敏的 providers 列表，每一项另带 `aliases`（别名 → 模型），响应还带 `default`（首选端点名）。该接口与会话无关，会话尚未创建时（首次对话）也可用。目录中的 `web` 表示端点声明经全局限制和凭据检查后的能力。实际工具还受白名单、审批与排除项约束。模型和端点查询及在线会话快照通过 `capabilities.web`、`capabilities.web_commands` 与 `excluded_tools` 返回运行时实际能力、可用命令及排除项。含检索服务的配置仅允许局部编辑，响应不包含检索地址和密钥。`GET /api/sessions/{id}/provider` 提供当前 provider、model、generation、warnings 和目录。`POST` 同一路径只接受 `{provider, expected_generation, model?}`，切换任务在客户端断开后继续。运行中或过期返回 409，未注册返回 404，配置错误返回 422，无法恢复返回 503。离线会话通过 GET 返回的 `offline` 代号显式重选。切换后快照模式的 SSE 自动订阅新运行时并发送新的 `session_snapshot`。客户端应丢弃旧 generation 的迟到响应。宿主注入固定后端时目录为空。宿主显式提供命名配置和 `Registry::with_provider_factory` 后才可通过 HTTP 选择工厂创建的后端。

## Web 持久输入与快照协议

所有 session 路由接受 `?project=`。`POST /api/sessions/{id}/inputs` 接受 `{request_id, text, attachment_ids:[], target_turn_id:null|string}`，返回带 input_id、revision、turn_id、status 和 guidance 的持久回执。相同 request ID 与相同原始内容幂等，内容不同冲突；网络结果不确定时先 GET inputs?request_id=... 对账，不自动重复执行。PATCH / DELETE 使用 revision，resume 必须由用户明确触发。`/turn` 仍可用，并与 `/inputs` 共用同一执行路径。

`GET /stream?snapshot=true` 首帧是 `session_snapshot`：generation、stream_sequence、conversation（物理行号 seq）、progress、projections（已提交选择投影视图分割记录列表）、current_turn、phase、running、inputs、capabilities、resources（Plan/完整 Todo/Artifact）及 diagnostics / activity / last_final。可选 `activity:{work_state,wait_elapsed_secs:null|number,active_sub_agents:[]}` 保留可靠事件推导的工作状态和模型等待时间；diagnostics 的完整 `title_update.stats` 保留轮次/请求数和互斥的未缓存输入、缓存读取、缓存创建分区。快照与订阅在同一发布边界建立。`conversation_committed`、`inputs_updated`、`phase_updated`、`context_projection` 和既有事件携带 generation 与 stream_sequence；generation 不匹配或重复水位的帧被丢弃，gap 后重取 snapshot，无需等待运行 turn 空闲。`after_conversation_seq` 定位暂态诊断与投影分割条的历史相邻位置。

Core 的 `AgentEventKind::ConversationCommitted {conversation_seq,message}` 经可靠 runtime 流发出，不能与实时候选文本混同。Web stable key 为 `message:{seq}:{block_index}` 或 `input:{input_id}`，正式历史接管 `live:{generation}:{stream_sequence}`（无 generation 的流使用兼容 key）。兼容 SSE 模式不发送输入/提交/阶段控制事件；CLI 展示忽略 commit 通知，避免重复正文。

附件 POST 发送原始图片字节，返回内容寻址描述 `{id,mime,width,height,bytes}`，GET `/attachments/{id}` 只预览本 session 的传输文件；上传不会生成模型图片块。`/conversation?turns=true` 可按真实非 internal、非 guidance 用户轮次分页，保留完整工具交换；行分页参数与默认行为保持兼容。

plan/todo/goal/artifacts 的读取区分“不存在”与“存在但不可读”：只有 `NotFound` 返回缺失表示（`null` 或空集合，artifact 正文为 404）；权限拒绝、无效 UTF-8、把目录当文件、读取中断等返回 500 并在 `message` 中命名资源，不降级为空状态。artifact 超过 1 MiB 仍为 413；`artifacts/index.jsonl` 的既有逐行容错不变（坏行跳过，整份不可读才是错误）。前端读取失败时保留已展示的可信状态并给出错误。

## 概述

`mink-server` 延续 Mink 的轻量定位：单二进制、低运行时依赖，把同一个 runtime 暴露为 Web 服务——与 CLI/TUI/Python SDK 共享内核，多端行为一致：

- **REST API**：会话管理（列表/创建/删除/打开/关闭/中断）、conversation/plan/todo/goal/artifacts/files 读取，goal 的创建与控制，以及工作台的模型切换与手动压缩（`POST /api/sessions/{id}/model`、`POST /api/sessions/{id}/compact`）。控制请求**同时要求 `goal_id` 与 `revision`**：替换目标的 revision 从 1 重启，只有 id 能区分二者，缺 `goal_id` 返回 400、id 不匹配返回 409。`budget` 的 `soft_token_limit` 是三态补丁：省略字段保持当前上限、JSON 数字设置、显式 `null` 清除；`0`、负数、溢出与错误类型均被拒绝且不改变快照。`resume` 可继续 paused/blocked/budget_exhausted，也用于接起服务重启后恢复出的 active goal：先按容量账本预约许可、再 arm 驱动，由 core 携带租约启动唯一 run；被拒绝的 resume 不启动 run、不发出 provider 请求、也不释放不属于本次尝试的容量。读取响应带 `verifier` 表示该部署是否配置检查器。
- **SSE 实时流**：`/api/sessions/{id}/stream` 转发 core `AgentEvent` envelope（带 `stream_sequence` 传输序号、心跳与 gap 对账）
- **嵌入前端**：`apps/web` 工作台构建产物按字节直接嵌入二进制，单文件分发（开发时可通过 `MINK_SERVER_DEV_WEB` 从磁盘提供服务并带 SPA 回退）
- **共享会话布局**：与 TUI/CLI 使用同一 `~/.mink/projects` 目录，终端与浏览器无缝交接

```
┌──────────────────────────────────────────────┐
│ mink-server（单二进制）                        │
│  ├─ REST 路由（axum）                         │
│  ├─ SSE stream（SessionRuntime 广播转发）      │
│  ├─ Session registry（fs2 文件锁 lease）       │
│  ├─ Session runtime（阶段机 + 超时保护）       │
│  └─ 静态资源（嵌入 web dist / 磁盘 ServeDir）  │
└──────────────────────────────────────────────┘
```

## REST API

会话目录扫描与 ID 查找统一排除子代理：目录名或 metadata.id 带 `sub_`/`replan_` 前缀，或 metadata.parent 存在。目录判断在读取元数据之前执行，子代理元数据缺失、损坏或继承时也不会出现在列表；正常用户会话的 alias 不参与过滤。

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/sessions` | 会话列表（含运行 phase、未处理输入数、最近活跃终态及 tokens/context 汇总） |
| POST | `/api/sessions` | 创建会话；Web 传 `{cwd,draft_id,first_prompt?}`，`draft_id` 是首发送幂等键；无名称时生成唯一内部 alias，不复用 `unnamed` |
| GET / PUT / PATCH | `/api/config?scope=workspace\|user&cwd=` | 读取配置摘要、`PUT` 整份替换或 `PATCH` 字段级更新 `.minkrc`（≤256 KiB，服务端串行写锁）。`scope=user` 操作 `$MINK_HOME/.minkrc` 并热重载新会话配置；`scope=workspace` 操作 `<cwd>/.minkrc`。读写与 `load_user_layer`/`load_project_layer` 统一拒绝符号链接、非普通文件与超限文件（`GET`/`PUT`/`PATCH` 返回 400）；摘要只展示掩码密钥，TOML 解析错误省略源行。摘要另含 `mode`（`named` / `legacy`）、`provider_default` 与 `providers[]`（名称、模型、通过校验的地址、凭据形态、读图、思考等级、联网声明、排除工具、可用性与原因；不含密钥明文与 `[web.retrieval]`）。`PATCH` 另接受 `providers`（按名合并，`null` 删除）与 `provider_default`，仅限 `scope=user`；被改动的端点写盘前校验名称、地址、模型与凭据三选一，默认端点不得悬空。含命名端点或检索配置的文件拒绝 `PUT` 整份替换（409 / 422）。 |
| GET / POST | `/api/mcp` / `/api/mcp/reload` | 查询用户级 MCP Server 状态与告警 / 串行热重载用户级 `~/.mink/mcp.json`（旧连接在活跃会话释放前保持可用） |
| POST | `/api/workspace?path=` | 创建缺失目录并返回规范化工作区信息，已有目录可重复打开 |
| GET | `/api/workspace?path=` | 仅校验工作目录并返回 `{cwd,project_key,name}`，不创建项目或会话 |
| GET | `/api/sessions/{id}` | 会话状态（open/running、runtime generation、当前 turn、能力、阶段与最近终态） |
| DELETE | `/api/sessions/{id}` | 删除会话（先持有系统文件锁，阻止并发删除） |
| POST | `/api/sessions/{id}/open` | 打开（建立 session lease） |
| POST | `/api/sessions/{id}/close` | 关闭（中断当前 turn、释放 lease；关闭后由 idle reaper 兜底） |
| POST | `/api/sessions/{id}/turn` | 兼容发送消息；可选 `request_id`，相同 ID+内容幂等返回既有回执，不同内容 409；未提供时服务端生成 legacy ID |
| POST / GET | `/api/sessions/{id}/inputs` | 提交任务/引导 / 读取回执与未应用输入 |
| PATCH / DELETE | `/api/sessions/{id}/inputs/{input_id}` | revision 编辑 / 撤回尚未消费输入 |
| POST | `/api/sessions/{id}/inputs/{input_id}/resume` | revision 明确用于新轮次 |
| POST | `/api/sessions/{id}/attachments` | 原始图片字节上传，返回 session 限定描述 |
| GET | `/api/sessions/{id}/attachments/{attachment_id}` | session 限定的图片预览 |
| POST | `/api/sessions/{id}/interrupt` | 中断当前 turn |
| GET / POST | `/api/sessions/{id}/goal` | 读取目标快照（活运行时优先，回退 `goal.json` 的 `current`；默认摘要，`?full=true` 取完整契约）/ 创建目标并启用驱动 |
| POST | `/api/sessions/{id}/goal/{action}` | 目标控制（pause/resume/cancel/clear/budget/approve/reconcile），必须带 `goal_id` + `revision`；响应为流摘要 |
| POST | `/api/sessions/{id}/model` | 切换会话模型，返回解析后的标签与统计快照 |
| POST | `/api/sessions/{id}/compact` | 手动压缩当前上下文 |
| GET | `/api/sessions/{id}/events` | events.jsonl 分页（`from_seq`/`limit`/`tail`/`before_seq`） |
| GET | `/api/sessions/{id}/conversation` | conversation.jsonl 轮次历史（同分页参数；`turns=true&max_bytes=` 限制单批体积） |
| GET | `/api/sessions/{id}/plan` / `todo` / `artifacts` | 计划/Todo/Artifacts 读取 |
| GET | `/api/sessions/{id}/trace` | 会话树只读 trace：`format=json`（默认）为前端映射层，`format=html` 为自包含报告附件；未知 format 返回 400 |
| GET | `/api/sessions/{id}/artifacts/{name}` | 单个 artifact 正文（2 MiB 读取上限） |
| POST | `/api/sessions/{id}/files?name=...&project=...` | 在已打开会话的工作目录发布一个普通文件（原始字节，≤16 MiB）。同名文件或链接返回 409，成功返回 `{path,bytes}`。 |
| GET | `/api/sessions/{id}/files?path=...&raw=true` | 文件树 / 文件字节（`raw=true` 原始字节流；配置文件与其临时文件返回 403） |
| GET | `/api/sessions/{id}/stream` | **SSE 实时事件流** |
| GET | `/health` | 健康检查 |
| GET | `/api/version` | 内嵌前端 bundle 的入口资源名（`{bundle}`，进程内只解析一次并缓存） |

- **project 消歧**：所有 session 路由接受可选 `?project=`（用于跨项目同名 session）；提供安全的 `project` 时直接 O(1) 定位目录（仅一次校验并排除子代理），不传或无匹配时回退按 id 扫描。
- **会话 trace（只读）**：`GET /api/sessions/{id}/trace` 由 `mink-trace` 从落盘会话目录装配（`include_subagents=true`、**`include_tool_io=false`**，工具输入输出永不到浏览器），不写会话目录。JSON 响应是服务端映射层而非 crate 模型：`session_id`、`summary`（`duration_ms`/`sessions`/`turns`/`llm_calls`/`tool_calls`/`ptc_calls`/`compactions`/`subagents`/`errors`/`estimated_spans`、四类 token 与 `cache_hit_rate`（分母为 0 时为 `null`））、`session_spans[]`（归属会话本身而不属于单个 Turn 的压缩等 span）与 `turns[]`（`turn_index` 从 1 起、`prompt_preview`、`duration_ms`、`status`、`internal`、`tool_calls`、`tool_errors`、`cache_hit_rate`、`projection_generation`、`projection_delta_pct` 与瀑布序 `spans[]`）。每个 span 带 `id`/`parent_id`/`kind`/`label`/`start_pct`/`width_pct`/`duration_ms`/`status`/`depth`/`timing_source`/`meta`；`timing_source` 必须原样透出（`observed` 为实测、`estimated` 为估算），`meta` 只含白名单属性（模型、工具名、退出码、token、投影与子代理字段）。`format=html` 返回 `text/html; charset=utf-8`、`Content-Security-Policy` 隔离头与 `Content-Disposition: attachment`，嵌入的 `TraceGraph` 同样按属性白名单脱敏，不泄露工具输入输出或原始参数；`span` 的 `start_pct`/`width_pct` 夹紧在 `0..=100` 且不越出轨道。无历史的会话返回空 `turns` 与零计数而非错误；未知会话 404、未知 `format` 400。
- **请求体上限与 JSON 兜底**：标准 `/api/*` 路由限制请求体不超过 2 MiB，图片附件和普通文件上传为 16 MiB；未匹配的 `/api` 与 `/api/*` 返回统一 404 JSON 信封而非 SPA HTML；`create_session`（`first_prompt`）与 `inputs`/`edit_input` 文字上限 128 KiB，`create_goal` 草案输入上限 1 MiB。
- **文件树与只读安全**：`GET /api/sessions/{id}/files` 使用单次 `session_dir` 解析，目录列表最多返回 `MAX_DIR_ENTRIES = 2000` 项并附带 `truncated` 布尔标记，文件项附带 `size`（目录或无法取元数据时为 `null`）。不带 `raw` 时返回 `ApiResponse` JSON；`raw=true` 直接返回原始字节流（不包信封），失败仍用标准状态码 + `{code,message}` JSON 体。读取使用 `O_NONBLOCK | O_NOFOLLOW` 并校验普通文件类型，拒绝符号链接/FIFO/设备文件；上限按类别分层：文本类（`.md`/`.rs`/`.json`/`.html`/`.csv` 等一律 `text/plain; charset=utf-8`，以文件名为类型的 `Makefile`/`Dockerfile`/`LICENSE`/`.gitignore` 等同样算文本）与 artifact 为 2 MiB，图片/PDF/音视频/未知二进制为 20 MiB；无扩展名且不在该名单内的文件（如 `target/debug/mink`）属于未知二进制，以 `attachment` 下发。响应头固定 `X-Content-Type-Options: nosniff` 与 `Cache-Control: no-store`，`Content-Disposition` 默认 `inline`（未知二进制为 `attachment`），`?download=true` 强制 `attachment`；内联 SVG 额外加 `Content-Security-Policy: sandbox`，工作区文件因此永不获得可执行 MIME 或同源脚本权限。
- **Host / Origin 防护**：服务端中间件校验证明来源的 `Host`（反向代理可通过 `MINK_SERVER_ALLOWED_HOSTS` 白名单放行）、非安全/变更路由的 `Origin` 与 `Sec-Fetch-Site`，并为 API 响应附加 `Cache-Control: no-store` 与安全响应头。
- **新对话创建**：Web 在首次发送前不创建服务端会话。点击项目/新建项目只进入 composing 视图；首次发送用稳定 `draft_id` 创建会话，`first_prompt` 生成 `title`/`first_prompt`（最多 128 KiB，超出直接 400）。同一 draft id 的网络重试返回同一会话；无文本创建标记 `untitled=true`，后续首个非空文本用户消息回填标题。空名称生成唯一内部 alias，不共享 `unnamed` 会话。列表摘要把 `first_prompt` 截到 512 字节并加省略号，避免大首条输入放大会话目录。
- **分页约束**：`limit` 必须在 `1..=2000`，超出返回 400；`tail`/`before_seq` 取“最接近目标”的末尾段，`from_seq` 前向读取保留开头；响应注入真实行号 `seq` 作为稳定 key。`turns=true` 时 `max_bytes`（默认 512 KiB，上限 16 MiB）限制一批完整轮次的序列化体积：`tail`/`before_seq` 丢最旧轮并保证最新一轮完整，`from_seq` 则从请求起点向后截断。
- **错误映射**（typed `RegistryError`）：404 NotFound；409 Ambiguous / Locked / Busy；429 Capacity；500 Internal（对外返回受限错误描述）。

### 持久输入与附件

`inputs` POST 正文为 `{request_id,text,attachment_ids:[],target_turn_id:null|string}`。null 启动新任务；字符串必须匹配当前接受引导的 turn。每条文字（含图片路径）最多 128 KiB，未消费项最多 32 条。重复 request ID / 相同原始内容返回既有回执，不重启任务；相同 ID 不同内容返回 409。GET inputs 默认只返回未消费/未应用项，`?request_id=` 可查询任意既有回执（含 applied/withdrawn）。编辑正文为 `{revision,text}`，撤回与 resume 正文为 `{revision}`，stale revision 或 applying/applied 返回冲突。

回执状态 `pending → applying → applied`，失败/停止/重启未消费转 `unapplied`，撤回为 `withdrawn`。应用前发布 applying，正式 user 消息携带 `_mink.input_id`，持久追加后发布 applied；不确定追加或发布失败闩锁 session。重启对账完整预期消息，禁止重复历史。引导在工具交换完整提交后的下一请求安全边界生效，不能改变当前请求/重试/子代理；终态准入共享锁，迟到引导明确拒绝。未应用输入只由用户明确 resume，不自动运行。

附件 POST 是原始文件字节，无浏览器重新编码；能力/格式/完整解码/尺寸/字节/校验和/路径/权限均校验，返回 `{id,mime,width,height,bytes}`。PNG/JPEG/GIF/WebP 与会话能力取交集，数量最多 8，单图及总量各取 core 上限与 16 MiB 的较小值。仅保存 session attachments 传输副本，输入加入无歧义绝对路径，图片上下文仍由 Read 捕获。仅图片输入生成明确查看请求；移除 UI 卡片不删除已存文件。预览不扩大工作目录 files 权限。

默认 conversation 仍按物理行分页。`turns=true` 使用完整真实用户轮次分页（internal 与 guidance 不建立新轮次），保留工具调用/result 与引导归属；Web 每次 20 轮。

## SSE 事件

`/stream` 订阅 SessionRuntime 的广播通道（容量 1024），原样转发 core `AgentEvent` 的
`{turn_id, sequence, kind}` envelope，并附加 `stream_sequence` 传输序号。事件名与
`AgentEventKind` 的 serde 命名一致（core 的 `final` 在 SSE 层改写为 `turn_final`）。
30s 无事件时发送 `: ping` 心跳注释帧防止中间代理断开；广播落后时收到
`stream_gap {missed}` 后连接结束，客户端应走权威恢复（见下）。

| type | 字段 | 说明 |
|------|------|------|
| `turn_started` | — | turn 开始 |
| `thinking` / `text` | content | 流式输出 |
| `tool_call` | id/name/summary/input | 工具调用（含完整参数，前端结构化渲染） |
| `tool_result` | tool_use_id/tool_name/content/status/exit_code/result_kind/presentation/artifacts | 工具结果（status 为 ToolStatus，presentation 携带 Plan/Todo 结构化状态；实时帧不重复发送前端未使用的 `content_preview`） |
| `signal` | signal_kind/severity/message | 信念信号 |
| `stop` / `retry` / `error` / `info` / `prompt` / `clear_line` | reason/message | 生命周期事件 |
| `title_update` | model/stats | 轮结束权威统计（`StatsSnapshot` 快照） |
| `sub_agent_status` / `sub_agent_output` | session_id/status/thinking/text/in_tokens/out_tokens | 子代理状态与输出；`text`/`thinking` 在实时帧中有界（32 KiB） |
| `turn_final` | outcome | 权威终态：完整 `TurnOutcome`（含 status/error/usage） |
| `turn_error` | error | 超时/取消后的强制错误终态 |
| `stream_gap` | missed | 广播落后 N 条；随后连接结束 |

- **语义分工**：`turn_started` / `turn_final` 与 `stop` 职责分离——stop 只记录结束原因，
  final 持有权威运行态（含 outcome error）；外部 shutdown 竞争下先发布 Closed 相关终态，
  再补 timeout stop/final，且每个终态最多发布一次。
- **协议一致性**：`crates/mink-server/protocol-fixtures/agent-events.json` 是 core 与
  server 共享的协议 fixture，mink-core 测试对其做反序列化 round-trip，保证两端口径一致。
- 前端 reducer 以 `turn_final` 为权威状态；历史展示来自 `/conversation` 与 `/events`
  （注入 `seq`），实时事件与历史通过 `seq` / `live:{generation}:{stream_sequence}`（无 generation 的流使用兼容 key） 区分 key。

### 原子快照订阅

`GET /stream?snapshot=true` 首帧 `session_snapshot` 与订阅位置在同一 mirror 发布锁下建立，包含 generation、stream_sequence、conversation、has_older、progress、projections、current_turn、phase、running、inputs、capabilities、resources（Plan、完整 Todo、Artifact）、diagnostics、activity 与 last_final。conversation 只带**最近 4 个真实用户轮次且不超过 256 KiB**（最新一轮始终完整保留；超出时丢更早的整轮），has_older 表示还有可用 `/conversation?before_seq=` 加载的历史。`projections` 保存去重后的最近 128 条已提交 `context_projection` 视图分割记录及精确 `after_conversation_seq`，用于刷新与重连后回放分割条。`goal` 是流摘要：保留 bar 与状态判断所需字段（含 `iterations_count`、最新 review/continuation、budget 来源），不带 `usage_records`、完整 `reviews`/`iterations`/候选与报告；详情页用 `GET /goal?full=true` 取完整契约。`goal` 与 `stream_sequence` 在同一临界区更新，渲染快照不获取会话状态锁（锁序固定为 state → projection），`hidden` 目标归一为 `null`。activity 为 `{work_state,wait_elapsed_secs:null|number,active_sub_agents:[]}`，由可靠事件更新并与快照同时发布；active_sub_agents 是未结束子代理 ID 列表，单个子任务结束不抹掉其他活动任务，主动中断后工作状态回到 idle。客户端可忽略未知字段。diagnostics 保留完整 `title_update.stats`，包括轮次、请求数和独立缓存读取/创建计数。打开时镜像经公开 SessionReader 重建，运行中消费可靠 runtime 事件；best-effort EventSink 不用于权威恢复。

快照在锁内只复制字段与建立订阅，JSON 序列化在锁外完成；大 session 不长时间阻塞 live 发布。REST JSON 与嵌入静态资源经 `CompressionLayer` 压缩；SSE 由默认 predicate 排除，避免压缩缓冲给每一帧增加延迟。

`conversation_committed {conversation_seq,message}`、`inputs_updated {inputs}`、`phase_updated {phase}` 与既有 AgentEvent 均携带 generation、stream_sequence 和 after_conversation_seq。正式历史接管暂态 text/thinking，稳定身份为物理 `(seq,block_index)` 或 input_id；诊断保持相邻时序。generation 不匹配或重复水位的帧被丢弃，gap 后立即重取 snapshot，无需等待 turn 空闲。兼容 SSE 模式过滤输入/commit/phase 控制事件，仍转发 AgentEvent。运行态、成功与失败由 turn_final/outcome 决定，stop 与 HTTP 成功均不提前完成任务。

Web diagnostics 的统计定义见[用量与统计](usage.md#状态栏统计口径)。


## 生命周期与并发语义

- **SessionRuntime 阶段机**：`Idle → Running → Cancelling → Closing → Closed`；
  interrupt 只作用于 Running/Cancelling，随后等待 turn 有界退出并复位。
- **forced terminal**：turn 超时或外部 shutdown 竞争时，先登记强制终态（saw_stop/saw_final
  对账），发布缺失的 `stop`/`turn_final`/`turn_error`，保证客户端一定看到终态且不重复。
- **graceful shutdown**：Ctrl+C → axum serve 停止 → idle reaper 终止 →
  `registry.shutdown_all()`（逐会话 interrupt + 有界 join + runtime shutdown）。
- **idle reaper**：每 30s 扫描，自动关闭超过 `idle_close_secs` 未活动的会话。
- **session lease**：fs2 advisory file lock——锁文件永久保留，独占打开的文件句柄持有
  lease；删除会话前先获取并持有同一把系统文件锁，阻止其他 Registry 或进程删除使用中的
  会话（Locked/409）。TUI/CLI 不持锁，同一会话避免多端并发写。

## 可选 LAN 与跨网中继互控

启用互控时，连接策略须有对应的传输支持。在线切换到不满足条件的策略会保留原配置。保存和测试中继时，省略 `spki_pin_sha256` 沿用已保存的指纹，传 `null` 或空字符串清空，非空值须为 64 位十六进制。测试只对本次连接生效。邀请串配对的确认成功表示邀请端已保存设备及授权；附近配对仍需双方分别确认。

默认构建包含 `peer-lan` 与 `peer-relay`（共用基础 feature `peer`）。桌面仅在回环绑定且未扩展允许主机列表时挂载 `/api/peers`。使用 `--no-default-features --features web-api,mcp` 可构建不含互控的工作台，也可分别单独启用 `peer-lan` 或 `peer-relay`。远程业务前缀为 `/api/peers/{peer_id}/proxy`，仅允许 sessions 列表和创建、会话状态、open、inputs 提交和回执、interrupt、conversation、stream 和图片 attachments，以及下列会话操作。GET `/api/model-options` 提供模型目录。会话内 `model` 和 `provider` 允许 GET/POST，端点切换沿用 expected_generation，目录项只返回 provider、model、aliases 和 available。会话内 files、plan、todo、goal、artifacts 和 artifacts/{name} 只允许 GET。文件响应保留下载处置和 SVG 沙箱。配置、端点管理、普通文件上传及 Goal 写入未开放。会话必须带 project。写请求携带目标探测得到的 X-Mink-Boot，停止正文包含 boot_id、generation、target_turn_id，过期返回 409。

本机 GET `/api/peers` 列出脱敏设置（`relay.token` 绝不回显，仅返回 `relay.has_token`）、`backends` 运行状态、按优先级排序的内网接口列表、已配对设备、发现提示和待确认请求；存储采用 schema v3，加载旧版设置时会自动将历史固定非回环 `ip` 迁移为 `null`（自动多网卡管理）。PATCH `/api/peers/local` 接受 `enabled`、`allow_incoming`、`discovery`、可选可空 `ip`（默认 `null` 为自动内网模式，无需配置）、`route_policy`（`auto`/`lan_only`/`relay_only`）与 `relay` 补丁（`url` 生产强制 `wss://`；`token` 省略保持不变、空串清空、非空更新）。POST `/api/peers/relay/test` 检验自建中继连通性与签名认证并返回 `latency_ms`。POST / DELETE `/api/peers/invite` 创建或取消 `mink-pair-v2` 邀请（携带可选多网卡 `lan_addrs` 与 `lan`，支持同/跨子网 RFC1918 或中继，无需预设本机 IP）。POST `/api/peers/pair` 接收 code（兼容 v1/v2）与可选 addr。GET `/api/peers/pairing` 查看待确认请求，POST `/api/peers/pairing/decision` 提交 id 与 approve。PATCH / DELETE `/api/peers/{peer_id}` 更新 `alias`、`allow_control`、`allow_relay` 或解除配对。GET `/api/peers/{peer_id}/status` 返回 `boot_id`、默认 `cwd`、对端当前内网可达 `lan_addrs` 提示（仅在端到端 TLS 通道内返回，控制端记录后可自动从中继切回 LAN）与当前实际连接路径 `route`（`lan_direct` / `relay` / `direct_p2p`）。

发现开启后，`GET /api/peers` 的 `nearby` 按公钥列出候选配对地址，`nearby_names` 列出可选设备名，`near` 提供业务地址。`POST /api/peers/{peer_id}/request` 只能向当前发现的设备申请，最长等待 60 秒，成功返回 200，拒绝、过期或连接失败返回 409。等待期间 `pending` 包含申请 `id`、`peer`（64 位主机指纹）、`peer_name`（可选清洗后设备名）、`fingerprint`（分组大写指纹）、`addr`（中继模式为 `null`）、`route`（`lan`/`relay`）、`role`（`inviter`/`joiner`）与 `digits`（8 位 EKM 比较值）。确认接口接受邀请方确认 `id`、`approve` 与可选 `grant_control`（默认 `false`；为 `true` 且 `approve` 时原子授予该设备控制权并同步开启对应入站开关），重复或过期返回 409；`PATCH /api/peers/{peer_id}` 对 `alias` 做控制字符清洗与非空校验（空白返回 400）。

远程创建要求 draft_id（1 至 256 字节、规范化后不变的会话别名，非法返回 400）、目标已知 cwd 和可选 first_prompt。流必须使用 snapshot=true。远端授权取消返回 403，实例不符返回 409；建流前失败返回 `delivery: "not_sent"`（只有 `Unreachable` 允许从 LAN 回退到中继，身份或协议失败绝不降级），写出请求后断线或超时返回 502/504 与 `delivery: "unknown"`。写入遇到连接异常时先查 inputs 回执，不能推断操作未发生。管理仅支持可信同机环境，无同机进程隔离。
