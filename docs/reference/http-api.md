# HTTP 与 SSE API

> 适用版本：`mink-server` `1.0.0-rc.3`

`mink-server` 的 REST 接口、持久输入协议、SSE 实时流、原子快照、生命周期语义与可选多端互控 API。

## 概述

1.x 保持下文公开的会话路由、输入幂等和冲突规则、终态及 SSE 快照水位语义。客户端按需读取字段，允许响应增加可选字段。断线重连使用同代快照和后续事件，停止请求必须携带当前代次与目标轮次。页面组件的本地状态和内部缓存结构不属于 HTTP 契约。

`mink-server` 将与 CLI/TUI/Python SDK 相同的核心运行时暴露为单二进制 Web 服务，与终端共享同一 `~/.mink/projects` 会话目录：

- **REST API**：会话生命周期、工作区与文件只读访问、配置与 MCP 热重载、模型与端点切换、持久输入与图片附件、Goal 控制及只读 Trace 导出。
- **SSE 实时流与原子快照**：`/api/sessions/{id}/stream` 转发带传输序号的 `AgentEvent`；`?snapshot=true` 在同一发布锁下建立首帧权威快照与订阅水位。
- **嵌入前端**：`apps/web` 构建产物按字节嵌入二进制，单文件分发（开发模式可通过 `MINK_SERVER_DEV_WEB` 从磁盘提供服务并带 SPA 回退）。

```text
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

所有 session 路由均接受可选 `?project=` 用于跨项目同名会话消歧：提供安全 `project` 时直接 $O(1)$ 定位目录（仅一次校验并排除子代理），未提供或无匹配时回退按 ID 扫描。目录扫描与 ID 查找在读取元数据前即统一排除子代理（目录名或 `metadata.id` 含 `sub_`/`replan_` 前缀，或存在 `metadata.parent`），正常用户会话的 alias 不参与过滤。

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/health` | 健康检查 |
| GET | `/api/version` | 内嵌前端 bundle 的入口资源名及本地桌面能力（`{bundle, can_reveal_files, platform}`） |
| GET | `/api/notifications` | 最近通知列表（`?since=&limit=`），聚合本机与已配对远端设备的任务/目标/配对提醒 |
| GET | `/api/notifications/stream` | 服务级 SSE 通知流（支持 `Last-Event-ID` / `?since=` 与 20s 心跳；远端 peer 订阅仅下发本机事件且新流自动顶替旧流） |
| GET | `/api/providers` | 脱敏的命名端点目录（含每项 `aliases`、可用能力与首选端点 `default`），会话未创建时亦可用 |
| GET / PUT / PATCH | `/api/config?scope=workspace\|user&cwd=` | 读取配置摘要、`PUT` 整份替换或 `PATCH` 字段级更新 `.minkrc`（≤256 KiB，服务端串行写锁） |
| GET / POST | `/api/mcp` / `/api/mcp/reload` | 查询用户级 MCP Server 状态与告警 / 串行热重载 `~/.mink/mcp.json`（旧连接在活跃会话释放前保持可用） |
| GET / POST | `/api/workspace?path=` | `GET` 仅校验目录并返回 `{cwd,project_key,name}`；`POST` 创建缺失目录并返回规范化工作区信息 |
| GET | `/api/sessions` | 会话列表（含运行 phase、未处理输入数、最近终态与 tokens/context 汇总；`first_prompt` 截断至 512 字节） |
| POST | `/api/sessions` | 创建会话；Web 传 `{cwd,draft_id,first_prompt?}`，以 `draft_id` 作为首发送幂等键 |
| GET / DELETE | `/api/sessions/{id}` | 读取会话状态 / 删除会话（先持有系统文件锁阻止并发删除） |
| POST | `/api/sessions/{id}/open` | 打开会话并建立 session lease |
| POST | `/api/sessions/{id}/close` | 关闭会话（中断当前 turn 并释放 lease） |
| GET / POST | `/api/sessions/{id}/provider` | 读取或切换会话端点与模型 |
| POST | `/api/sessions/{id}/model` | 切换会话模型，返回解析后的标签与统计快照 |
| POST | `/api/sessions/{id}/compact` | 手动压缩当前上下文 |
| POST | `/api/sessions/{id}/interrupt` | JSON 必传 `generation` 和 `target_turn_id`。仅中断匹配的轮次，已过期返回 409 |
| POST | `/api/sessions/{id}/turn` | 兼容发送消息入口，与 `/inputs` 共用执行路径；可选 `request_id` 幂等（冲突 409） |
| POST / GET | `/api/sessions/{id}/inputs` | 提交任务或引导 / 读取未应用输入与回执。HTTP 与 SSE 回执仅含 `input_id`、`revision`、`turn_id`、`status`、`guidance`、`input`，不返回编辑前的 `original` |
| PATCH / DELETE | `/api/sessions/{id}/inputs/{input_id}` | 按开始编辑时的 `revision` 编辑或撤回尚未消费的输入，冲突返回 409 |
| POST | `/api/sessions/{id}/inputs/{input_id}/resume` | 按 `revision` 显式用未应用输入启动新轮次 |
| POST | `/api/sessions/{id}/attachments` | 上传原始图片字节，返回 session 限定描述 `{id,mime,width,height,bytes}` |
| GET | `/api/sessions/{id}/attachments/{attachment_id}` | 预览本 session 的图片附件 |
| GET / POST | `/api/sessions/{id}/goal` | 读取目标快照（活运行时优先，回退 `goal.json`；默认摘要，`?full=true` 取完整契约；带 `verifier` 标记）/ 创建目标并启用驱动 |
| POST | `/api/sessions/{id}/goal/{action}` | 目标控制（`pause`/`resume`/`cancel`/`clear`/`budget`/`approve`/`reconcile`） |
| GET | `/api/sessions/{id}/events` | `events.jsonl` 分页（`from_seq`/`limit`/`tail`/`before_seq`） |
| GET | `/api/sessions/{id}/conversation` | `conversation.jsonl` 历史分页（支持 `turns=true&max_bytes=` 按完整用户轮次分页） |
| GET | `/api/sessions/{id}/plan` / `todo` / `artifacts` | 读取 Plan、Todo 与 Artifact 列表 |
| GET | `/api/sessions/{id}/artifacts/{name}` | 读取单个 artifact 正文（2 MiB 上限；超 1 MiB 部分路径按策略返回 413） |
| GET | `/api/sessions/{id}/trace` | 只读会话树 Trace（`format=json` 默认前端映射层；`format=html` 自包含报告附件） |
| GET / POST | `/api/sessions/{id}/files` | `GET ?path=...&raw=true` 读取文件树或原始字节；`POST ?name=...` 在工作目录发布普通文件（≤16 MiB，重名或链接 409） |
| POST | `/api/sessions/{id}/files/reveal` | 仅本机回环桌面端可用（不暴露给远端 peer）：在系统文件管理器（Finder / Explorer / FileManager1 / xdg-open）中定位工作区文件或目录；校验存在性、禁软链/私密配置、禁反向代理头并带 500ms 节流 |
| GET | `/api/sessions/{id}/stream` | SSE 实时事件流（支持 `?snapshot=true` 原子快照模式） |

### 请求限制、安全与错误语义

- **配置编辑**：`scope=user` 操作 `$MINK_HOME/.minkrc` 并热重载新会话配置；`scope=workspace` 操作 `<cwd>/.minkrc`。读写与 `load_user_layer`/`load_project_layer` 统一拒绝符号链接、非普通文件与超限文件（返回 400）；摘要仅展示掩码密钥且 TOML 解析错误省略源行。摘要包含 `mode`（`named`/`legacy`）、`provider_default` 与 `providers[]`（不含密钥明文与 `[web.retrieval]`）。`PATCH` 接受 `providers`（按名合并，`null` 删除）与 `provider_default`（仅限 `scope=user`），写入前校验名称、地址、模型与凭据三选一且默认端点不得悬空。含命名端点或检索配置的文件拒绝 `PUT` 整份替换（409 / 422），仅允许局部编辑。
- **会话创建与标题**：Web 首次发送前不创建服务端会话；首次发送使用稳定 `draft_id` 幂等创建，`first_prompt` 上限 128 KiB（超出 400）。无文本创建标记 `untitled=true`，后续首个非空文本用户消息回填标题；空名称生成唯一内部 alias，不复用 `unnamed`。
- **Goal 控制语义**：控制请求必须同时携带 `goal_id` 与 `revision`（缺 `goal_id` 返回 400，ID 不匹配返回 409）。`budget.soft_token_limit` 为三态补丁（省略保持、数字设置、`null` 清除；`0`/负数/溢出/错类型拒绝且不改快照）。`resume` 用于继续 `paused`/`blocked`/`budget_exhausted` 或重启后恢复出的 `active` 目标：先预约容量许可再 arm 驱动，由 core 携带租约启动唯一 run；被拒绝的 `resume` 不启动 run、不发模型请求，也不释放不属于本次尝试的容量。
- **分页与体积上限**：`limit` 范围为 `1..=2000`（超出 400）；`tail`/`before_seq` 取最接近目标的末尾段，`from_seq` 前向保留开头；响应注入物理行号 `seq`。`turns=true` 时 `max_bytes`（默认 512 KiB，上限 16 MiB）按完整真实用户轮次截断并保证最新一轮完整。标准 `/api/*` 请求体上限 2 MiB，图片附件与普通文件上传为 16 MiB，`inputs`/`edit_input` 文字上限 128 KiB，`create_goal` 草案上限 1 MiB。未匹配的 `/api` 与 `/api/*` 返回统一 404 JSON 信封而非 SPA HTML。
- **文件树与只读安全**：`GET /api/sessions/{id}/files` 单次解析 `session_dir`，目录最多返回 `MAX_DIR_ENTRIES = 2000` 项并附带 `truncated` 标记。配置文件及其临时文件返回 403。读取使用 `O_NONBLOCK | O_NOFOLLOW` 并拒绝符号链接/FIFO/设备文件；体积上限分两档：内联文本预览（`.md`/`.rs`/`.json`/`.html`/`.csv` 及 `Makefile`/`Dockerfile`/`LICENSE`/`.gitignore` 等无扩展名文本）与 artifact 为 2 MiB，图片/PDF/音视频/未知二进制及显式附件下载（`?download=true`）为 20 MiB。文本类一律 `text/plain; charset=utf-8`，未知二进制以 `attachment` 下发，`?download=true` 强制 `attachment`；响应固定 `X-Content-Type-Options: nosniff`、`Cache-Control: no-store`，内联 SVG 附加 `Content-Security-Policy: sandbox`。`POST /api/sessions/{id}/files/reveal` 仅在回环监听且无远程放行名单、检测到本机桌面环境（Linux/FreeBSD 要求 `DISPLAY` 或 `WAYLAND_DISPLAY` 非空且具备文件管理器命令）时开启，不加入远端 `peer_business` 白名单。
- **存在性与可读性区分**：`plan`/`todo`/`goal`/`artifacts` 读取区分“不存在”与“不可读”：仅 `NotFound` 返回空表示（`null`、空集合或 artifact 404）；权限拒绝、无效 UTF-8、目录误作文件或读取中断返回 500 并在 `message` 中指明资源，前端保留既有可信状态并提示错误。`artifacts/index.jsonl` 保持逐行容错（坏行跳过，整份不可读才报错）。
- **Host / Origin 防护**：中间件校验 `Host`（反向代理通过 `MINK_SERVER_ALLOWED_HOSTS` 白名单放行）、非安全/变更路由的 `Origin` 与 `Sec-Fetch-Site`，并为 API 响应附加 `Cache-Control: no-store` 与安全头。
- **错误映射**：typed `RegistryError` 映射为 `404 NotFound`、`409 Ambiguous / Locked / Busy`、`429 Capacity`、`500 Internal`（对外返回受限描述）。

### 会话端点与模型切换

- `GET /api/providers` 返回脱敏端点列表、各端点 `aliases`（别名 → 模型）与 `default`。目录中的 `web` 表示端点声明经全局限制和凭据检查后的能力；实际可用工具仍受白名单、审批与排除项约束。模型/端点查询及在线快照通过 `capabilities.web`、`capabilities.web_commands` 与 `excluded_tools` 返回运行时实际能力。
- `GET /api/sessions/{id}/provider` 返回当前 `provider`、`model`、`generation`、`warnings` 与可用目录。
- `POST /api/sessions/{id}/provider` 仅接受 `{provider, expected_generation, model?}`，切换任务在客户端断开后继续。运行中或 generation 过期返回 409，未注册返回 404，配置错误返回 422，无法恢复返回 503。离线会话通过 `GET` 返回的 `offline` 代号显式重选。
- 切换成功后，快照模式 SSE 自动订阅新运行时并下发新的 `session_snapshot`；客户端应丢弃旧 generation 的迟到响应。宿主注入固定后端时目录为空；显式提供命名配置与 `Registry::with_provider_factory` 后方可通过 HTTP 切换工厂创建的后端。

### 持久输入与附件

`POST /api/sessions/{id}/inputs` 接收 `{request_id, text, attachment_ids:[], target_turn_id:null|string}`，返回含 `input_id`、`revision`、`turn_id`、`status` 与 `guidance` 的持久回执：

- **准入与幂等**：`target_turn_id: null` 启动新任务；字符串值必须匹配当前接受引导的 turn。单条文字（含图片路径）上限 128 KiB，未消费项最多 32 条。相同 `request_id` 与相同原始内容幂等返回既有回执，不同内容返回 409。网络结果不确定时先调用 `GET /api/sessions/{id}/inputs?request_id=...` 对账，不自动重试执行。`GET /inputs` 默认只返回未消费/未应用项，`?request_id=` 可查任意回执（含 `applied`/`withdrawn`）。
- **状态机与编辑撤回**：回执状态流转为 `pending → applying → applied`；失败、停止或重启未消费转 `unapplied`；撤回转 `withdrawn`。`PATCH`（`{revision, text}`）、`DELETE`（`{revision}`）与 `resume`（`{revision}`）校验版本，stale revision 或已进入 `applying`/`applied` 返回 409。未应用输入仅由用户显式 `resume` 触发，不自动运行。
- **安全边界**：应用前先发布 `applying`，正式 user 消息携带 `_mink.input_id`，持久追加后发布 `applied`；不确定追加或发布失败闩锁 session。重启按完整预期消息对账，禁止重复历史。引导在工具交换完整提交后的下一请求安全边界生效，不改变当前请求、重试或子代理；终态准入共享锁，迟到引导明确拒绝。
- **图片附件**：`POST /api/sessions/{id}/attachments` 上传原始字节（无浏览器重新编码），校验能力、格式、完整解码、尺寸、字节数、校验和、路径与权限，返回 `{id, mime, width, height, bytes}`。格式取 PNG/JPEG/GIF/WebP 与会话能力的交集，数量最多 8 张，单图与总量取 core 上限与 16 MiB 的较小值。服务端仅保存 session 传输副本并在输入中附带无歧义绝对路径，模型读图仍经 `Read` 捕获；仅图片输入生成明确查看请求，移除前端卡片不删已存文件，`GET /attachments/{id}` 仅限本 session 预览且不扩大工作区文件权限。
- **按轮分页**：`GET /conversation` 默认按物理行分页；`?turns=true` 按真实非 internal、非 guidance 用户轮次分页并保留完整工具交换与引导归属（Web 默认每次 20 轮）。

### 只读会话 Trace

`GET /api/sessions/{id}/trace` 由 `mink-trace` 从落盘会话目录只读装配（`include_subagents=true`，`include_tool_io=false`，工具输入输出永不下发浏览器），无历史会话返回空 `turns` 与零计数，未知会话返回 404，未知 `format` 返回 400：

- **`format=json`（默认）**：返回服务端映射层，含 `session_id`、`summary`（`duration_ms`/`sessions`/`turns`/`llm_calls`/`tool_calls`/`ptc_calls`/`compactions`/`subagents`/`errors`/`estimated_spans`、四类 token 及 `cache_hit_rate`，分母为 0 时为 `null`）、`session_spans[]`（归属会话本身的压缩等 span）与 `turns[]`（`turn_index` 从 1 起、`prompt_preview`、`duration_ms`、`status`、`internal`、`tool_calls`、`tool_errors`、`cache_hit_rate`、`projection_generation`、`projection_delta_pct` 与瀑布序 `spans[]`）。每个 span 含 `id`/`parent_id`/`kind`/`label`/`start_pct`/`width_pct`（夹紧在 `0..=100`）/`duration_ms`/`status`/`depth`/`timing_source`（原样透出 `observed` 或 `estimated`）/`meta`（仅白名单属性：模型、工具名、退出码、token、投影与子代理字段）。
- **`format=html`**：返回 `text/html; charset=utf-8`、`Content-Security-Policy` 隔离头与 `Content-Disposition: attachment`，内嵌的 `TraceGraph` 同样按属性白名单脱敏。

## SSE 事件与原子快照

`/api/sessions/{id}/stream` 订阅 `SessionRuntime` 的广播通道（容量 1024），转发 core `AgentEvent` 的 `{turn_id, sequence, kind}` 信封并附加 `stream_sequence` 传输序号。事件名与 `AgentEventKind` 的 serde 命名一致（core 的 `final` 在 SSE 层改写为 `turn_final`）。30s 无事件时发送 `: ping` 心跳注释帧；广播落后时发送 `stream_gap {missed}` 并关闭连接，客户端应触发权威恢复。

| 事件类型 | 字段 | 说明 |
|------|------|------|
| `turn_started` | — | turn 开始 |
| `thinking` / `text` | `content` | 流式增量输出 |
| `tool_call` | `id`/`name`/`summary`/`input` | 工具调用（含完整参数） |
| `tool_result` | `tool_use_id`/`tool_name`/`content`/`status`/`exit_code`/`result_kind`/`presentation`/`artifacts` | 工具结果（`status` 为 `ToolStatus`，`presentation` 携带 Plan/Todo 结构化状态；不重复发送未使用的 `content_preview`） |
| `signal` | `signal_kind`/`severity`/`message` | 信念信号 |
| `stop` / `retry` / `error` / `info` / `prompt` / `clear_line` | `reason`/`message` | 生命周期与提示事件 |
| `title_update` | `model`/`stats` | 轮结束权威统计（`StatsSnapshot`） |
| `sub_agent_status` / `sub_agent_output` | `session_id`/`status`/`thinking`/`text`/`in_tokens`/`out_tokens` | 子代理状态与有界实时输出（`text`/`thinking` 上限 32 KiB） |
| `turn_final` | `outcome` | 权威终态：完整 `TurnOutcome`（含 `status`/`error`/`usage`） |
| `turn_error` | `error` | 超时或取消后的强制错误终态 |
| `stream_gap` | `missed` | 广播落后 N 条，随后断开连接 |

`turn_started`/`turn_final` 与 `stop` 职责分离：`stop` 仅记录结束原因，`turn_final` 持有权威运行态（含 outcome error）。`crates/mink-server/protocol-fixtures/agent-events.json` 是 core 与 server 共享的协议 fixture，确保两端序列化口径一致。

### 原子快照订阅

`GET /api/sessions/{id}/stream?snapshot=true` 在同一 mirror 发布锁下建立订阅位置与首帧 `session_snapshot`，包含 `generation`、`stream_sequence`、`conversation`、`has_older`、`progress`、`projections`、`current_turn`、`phase`、`running`、`inputs`、`capabilities`、`resources`（Plan、完整 Todo、Artifact）、`goal`、`diagnostics`、`activity` 与 `last_final`：

- **有界历史与投影回放**：`conversation` 仅含最近 4 个真实用户轮次且总计 ≤256 KiB（最新一轮始终完整保留），更早历史通过 `has_older` 指示并由 `/conversation?before_seq=` 分页拉取。`projections` 保存去重后的最近 128 条已提交 `context_projection` 分割记录及精确 `after_conversation_seq`。
- **Goal 与 Activity 摘要**：`goal` 为流摘要（含 `iterations_count`、最新 review/continuation 与 budget 来源，不含完整 `usage_records`/`reviews`/`iterations`/报告；详情走 `GET /goal?full=true`），与 `stream_sequence` 在同一临界区更新，`hidden` 目标归一为 `null`，锁序固定为 `state → projection`。可选 `activity` 为 `{work_state, wait_elapsed_secs, active_sub_agents}`，由可靠事件维护，单个子代理结束不抹除其他活动子代理，主动中断后回到 `idle`。`diagnostics` 保留完整 `title_update.stats`（含轮次、请求数与互斥的未缓存输入/缓存读取/缓存创建计数，定义见[上下文与用量](../guides/context-and-usage.md#用量采集与统计口径)）。
- **权威交接与去重**：Core 的 `AgentEventKind::ConversationCommitted {conversation_seq, message}` 经可靠 runtime 流发出，与 `inputs_updated`、`phase_updated`、`context_projection` 及既有事件统一携带 `generation`、`stream_sequence` 与 `after_conversation_seq`。Web 正式历史使用稳定 key `message:{seq}:{block_index}` 或 `input:{input_id}` 接管暂态 `live:{generation}:{stream_sequence}`；generation 不匹配或重复水位的帧直接丢弃，遇到 gap 立即重取快照，无需等待当前 turn 空闲。兼容 SSE 模式过滤输入/提交/阶段控制事件；CLI 展示忽略 commit 通知避免重复正文。运行态、成功与失败一律由 `turn_final`/`outcome` 决定。
- **锁外序列化与压缩**：快照在锁内仅复制字段与注册订阅，JSON 序列化在锁外完成。REST JSON 与嵌入静态资源经 `CompressionLayer` 压缩，SSE 排除在压缩之外避免帧缓冲延迟。打开会话时镜像经公开 `SessionReader` 重建，运行中仅消费可靠 runtime 事件，不依赖 best-effort `EventSink`。

## 生命周期与并发语义

- **阶段机**：`SessionRuntime` 按 `Idle → Running → Cancelling → Closing → Closed` 演进；`interrupt` 仅作用于 `Running`/`Cancelling`，随后有界等待 turn 退出并复位。
- **强制终态**：turn 超时或外部 shutdown 竞争时，先登记强制终态（`saw_stop`/`saw_final` 对账），优先发布 `Closed` 相关终态并补齐缺失的 `stop`/`turn_final`/`turn_error`，确保客户端必见终态且每个终态至多发布一次。
- **优雅关闭与空闲回收**：收到 Ctrl+C 后依次停止 axum serve、终止 idle reaper（每 30s 扫描并关闭超过 `idle_close_secs` 未活动的会话）并调用 `registry.shutdown_all()`（逐会话 interrupt + 有界 join + runtime shutdown）。
- **Session Lease**：基于 `fs2` 建议性文件锁，锁文件永久保留，独占句柄持有 lease；删除会话前先持锁阻止并发删除（冲突返回 409）。TUI/CLI 不持锁，同一会话应避免多端并发写入。

## 多端互控与中继 API

默认构建同时启用 `peer-lan` 与 `peer-relay`（共用基础 feature `peer`），仅在桌面回环绑定且未扩展允许主机列表时挂载 `/api/peers`。使用 `--no-default-features --features web-api,mcp` 可构建不含互控的纯工作台，也可单独启用 `peer-lan` 或 `peer-relay`。

### 本机管理端点（`/api/peers*`）

| 方法 | 路径 | 说明 |
|------|------|------|
| GET | `/api/peers` | 脱敏配置（`relay.endpoints[*].token` 与 `relay.token` 仅返回 `has_token`）、`shared_workspaces`（本机远程执行共享目录列表）、`backends` 状态、`relay_statuses`（逐中继在线状态、RTT 与活跃隧道数）、优先级排序的内网接口、已配对设备、发现提示（`nearby`/`nearby_names`/`near`）与待确认请求 `pending`；存储为 schema v5（自动迁移 v1–v4，新字段 `shared_workspaces`/`allow_remote_exec`/`allowed_share_ids` 默认 fail-closed） |
| GET / POST | `/api/peers/local/workspaces` | 列出或新增本机远程执行共享目录（上限 32 个；校验目录存在并规范化绝对路径，自动生成 `ws_*` 句柄；`read_only=true` 强制 `allow_shell=false`） |
| PATCH / DELETE | `/api/peers/local/workspaces/{id}` | 更新共享目录的 `label`/`read_only`/`allow_shell` 或移除共享目录；策略变更或移除立即驱逐并中止执行器池中受影响的在途任务 |
| PATCH | `/api/peers/local` | 更新 `enabled`、`allow_incoming`、`discovery`、可选 `ip`（默认 `null` 自动多网卡）、`route_policy`（`auto`/`lan_only`/`relay_only`，在线切换须有对应传输支持否则保留原配置）与 `relay`（兼容旧版单中继字段并映射到首选中继；生产强制 `wss://`；`token` 省略不变、空串清空、非空更新；`spki_pin_sha256` 省略沿用、`null`/空串清空、非空须为 64 位十六进制） |
| GET / POST | `/api/peers/relays` | 读取多组中继策略与逐节点实时状态（`relay_statuses`）；`POST` 新增中继（单机最多保存 16 组、同时启用最多 4 组，按规范化 URL 去重） |
| PATCH | `/api/peers/relays/policy` | 更新中继总开关、`allow_incoming`（两层入站开关：全局被控 + 中继总入站）、`route_policy`、`mode`（`auto`/`preferred`）、`preferred_id` 及回退顺序 `order` |
| PATCH / DELETE | `/api/peers/relays/{id}` | 修改单组中继名称/地址/启用状态/令牌/SPKI 指纹，或删除中继（增量生效，不中断未改动中继的会话） |
| POST | `/api/peers/relays/test` | 测试单组草稿/已存中继（`id`/`url`），或传 `{"all": true}` 并发测速全部已配置中继 |
| POST | `/api/peers/relays/upsert` | 按规范化 URL 增量合并一组或多组中继，不删除未提及的既有节点 |
| POST | `/api/peers/relays/sync` | 服务端读取本机选中中继（含令牌）经端到端 RPK TLS 1.3 加密通道推送到目标已授权设备的 `/api/peer-relays/upsert`（浏览器永不接触明文令牌） |
| POST | `/api/peers/relay/test` | 兼容旧版单中继连通性探测，返回 `latency_ms` |
| POST / DELETE | `/api/peers/invite` | 创建或取消 `mink-pair-v2` 邀请（携带可选多网卡 `lan_addrs` 与 `lan`，支持同/跨子网或中继） |
| POST | `/api/peers/pair` | 提交配对码（兼容 v1/v2）与可选 `addr` |
| GET | `/api/peers/pairing` | 查看待确认配对请求（`pending` 含 `id`/`peer`/`peer_name`/`fingerprint`/`addr`/`route`/`role`/`digits` 8 位 EKM 比较值） |
| POST | `/api/peers/pairing/decision` | 确认或拒绝配对（`id`、`approve`、可选 `grant_control`，为 `true` 且同意时原子授控并开启入站开关；重复或过期返回 409）。邀请串配对确认成功即代表邀请方已保存设备与授权；附近配对需双方确认 |
| POST | `/api/peers/{peer_id}/request` | 向当前发现的附近设备发起配对申请，最长等待 60s（成功 200，拒绝/过期/失败 409） |
| PATCH / DELETE | `/api/peers/{peer_id}` | 更新 `alias`（清洗控制字符，空白返回 400）、`allow_control`、`allow_remote_exec`、`allowed_share_ids`（`null` 表示全部共享目录，`[]` 表示拒绝全部）、`allow_relay` 或解除配对 |
| GET | `/api/peers/{peer_id}/exec/workspaces` | 拉取目标已配对设备授权给本机的共享目录列表，并附带控制端派生的确定性 `virtual_cwd` 与 `project_key` |
| GET | `/api/peers/{peer_id}/status` | 返回 `boot_id`、默认 `cwd`、端到端 TLS 通道内返回的对端内网 `lan_addrs` 提示（用于自动从中继切回 LAN）及实际路径 `route`（`lan_direct`/`relay`/`direct_p2p`） |

### 远程代理白名单（`/api/peers/{peer_id}/proxy`）

远程代理仅开放会话使用必需的只读与任务接口，**不开放**配置编辑、端点管理、普通文件上传及 Goal 写入：

- **允许端点**：`GET /api/model-options`、会话列表与创建（要求 `draft_id` 为 1–256 字节且规范化不变，非法 400；需目标已知 `cwd` 与可选 `first_prompt`）、会话状态、`open`、`inputs` 提交与回执、`interrupt`、`conversation`、`stream`（强制 `snapshot=true`）、图片 `attachments`，会话内 `model`/`provider` 的 `GET`/`POST`（目录仅返回 `provider`/`model`/`aliases`/`available`，切换沿用 `expected_generation`），`files`/`plan`/`todo`/`goal`/`artifacts`/`artifacts/{name}` 的只读 `GET`（保留下载处置与 SVG 沙箱），以及显式白名单的远程中继管理端点 `/api/peer-relays`（`GET`/`POST`）、`/api/peer-relays/policy`（`PATCH`）、`/api/peer-relays/{id}`（`PATCH`/`DELETE`）、`/api/peer-relays/test`（`POST`）、`/api/peer-relays/upsert`（`POST`）与 `/api/peer-relays/commit`（`POST`）。会话请求必须携带 `project`；`/api/peer-relays*` 永不回显明文令牌，且所有写操作均受 `allow_control` 与 `X-Mink-Boot` 约束，破坏性变更须通过双端连通中继交集预检并经 15 秒两阶段确认（未确认自动回滚）。
- **防重放与投递语义**：写请求携带探测所得 `X-Mink-Boot`，停止请求正文含 `boot_id`、`generation`、`target_turn_id`，实例不符返回 409，授权取消返回 403。建流前失败返回 `delivery: "not_sent"`（仅 `Unreachable` 允许从 LAN 回退至中继，身份或协议错误绝不降级）；写出请求后断线或超时返回 502/504 与 `delivery: "unknown"`，客户端必须先查询 `inputs` 回执对账，不得假定操作未发生。管理接口仅面向可信同机环境，不提供同机进程隔离。

### 云端会话 + 远端目录执行（Mode B，`/api/exec/*`）

与整机切换（`?peer=<id>`）并存，会话持久化与 LLM 推理留在控制端（Server A），执行面工具通过 `mink-core` 的 `ToolDispatcher`（`PeerToolDispatcher`）发往执行端（Server B）的 `LocalToolExecutor`：

- **权限隔离**：入站中间件注入 `RemotePeerId` 并按路径拆分鉴权——`/api/exec/*` 仅校验 `allow_remote_exec`（经中继时同时校验 `relay.allow_incoming && peer.allow_relay`）与 `allowed_share_ids` 白名单；`/status` 允许 `allow_control || allow_remote_exec`（仅授权远程执行时不暴露本机 `cwd`）；其余整机控制路由仍严格要求 `allow_control`。
- **执行端入站端点（Server B）**：`GET /api/exec/workspaces` 列出授权共享目录及各目录实际可用工具清单 `available_tools`（按 `read_only` / `allow_shell` 与编译期 `python-sandbox` feature 派生）；`POST /api/exec/tools`（请求体上限 8 MiB，需 `X-Mink-Boot`，独立并发配额 32/12，客户端单设备并发 8 有界排队 + 单飞 `boot_id` 探测）按 `(peer, session, share, policy_hash, config_gen)` 池化 `LocalToolExecutor`（30 min 空闲 TTL、64 条目 LRU 上限、`strict_cwd_boundary=true`、`read_only`/`allow_shell` 双层校验、`CancelOnDrop` 与撤权/改策即时 cancel 在途任务），统一经 `Registry::build_local_executor_options` 继承宿主注入的 `ShellBackend`/`PythonBackend`/`PtcRuntime`/`ImageInputCapability` 与宿主级工具/沙箱配置（严格跳过共享目录项目 `.minkrc`，清空交互审批并强制覆写共享目录权限上限，配置热更新按 `agent_layer_generation` 平滑重建且不中断在途任务；未编译 `python-sandbox` feature 时对已授权 `PythonSandbox` 调用返回 HTTP 200 参数级错误提示改用 `Python`）；`GET/POST /api/exec/files`（上传上限 16 MiB，复用 `resolve_within`/`.minkrc` 隔离/SVG 沙箱，只读模式拒绝上传）。
- **控制端会话集成（Server A）**：`POST /api/sessions` 支持可选 `execution_target: { peer_id, share_id, ptc_strategy? }`，使用不落盘的受管虚拟路径 `<MINK_HOME>/.mink/remote-targets/<peer_id前16位>/<share_id>` 派生 `project_key`，在打开运行时前原子写入 `<session_dir>/execution_target.json` 并启用 `with_local_workspace_discovery(false)`；`PeerToolDispatcher` 对 `<session_dir>/attachments/` 内的合法图片走双侧 `canonicalize` + 禁软链本地直通，对严格命中的 `409 stale boot` 刷新 `boot_id` 自动重试 1 次（断连/超时/5xx 严格 fail-closed）；`GET/POST /api/sessions/{id}/files` 透明转发至远端 `/api/exec/files`，`POST /api/sessions/{id}/files/reveal` 与工作区级 `/api/config?scope=workspace` 对远端执行会话返回 403。

### 会话级多端动态挂载（Session Mounts，`/api/sessions/{id}/mounts*`）

在不修改 `mink-core` 的前提下，单个本机会话除主工作区（`local`）外可动态热挂载 0–8 个远端共享目录（持久化于 `<session_dir>/mounts.json`，排除在子代理 fork 之外）：

- **挂载管理与文件代理端点（同时注册在本机与 `peer_business` / Mode A 代理）**：
  - `GET /api/sessions/{id}/mounts`：列出当前会话的活跃挂载点；`GET /api/sessions` 与 `GET /api/sessions/{id}` 亦携带非空的 `mounts` 摘要数组。
  - `POST /api/sessions/{id}/mounts`（传 `{ peer_id, share_id, alias? }`；Mode A 代理需 `?project=` 与 `X-Mink-Boot`）：校验对端已配对并主动拉取 `/api/exec/workspaces` 确认授权与快照后写入 `mounts.json` 并热更新内存态（同 `(peer_id, share_id)` 幂等刷新，别名禁止 `"local"`）。
  - `DELETE /api/sessions/{id}/mounts/{mount_id}`（Mode A 代理需 `?project=` 与 `X-Mink-Boot`）：热卸载指定挂载点，下一轮模型请求立即生效。
  - `GET/POST /api/sessions/{id}/mounts/{mount_id}/files`（`POST` 上限 16 MiB，Mode A 代理超时 180s）：透明转发至对应 peer 的 `/api/exec/files`（支持 `?path=&overwrite=` 安全相对子路径写入，只读挂载拒绝写入，双向拦截 `.minkrc*` 与软链）。
- **模型侧扩展**：启用 `peer` 且非 Mode B 的会话启动即固定注册 4 个 `AgentTool`（`MountList`、`MountRead`、`MountExec`、`MountTransfer`，支持 `enabled_tools` 的 `mount:*` 展开；`MountExec` 引导优先使用 `Python`，仅在目标端启用 WASI 沙箱时使用 `PythonSandbox`）与动态 `ModelRequestHook`（无挂载 0 字节注入；有挂载时尾部追加 `<session-mounts>` `EphemeralContextBlock`，保活 Prompt KV Cache）；`MountRead`/`MountExec` 将远端超时收紧为 `ctx.timeout() - 5s` 防止触发 `unknown_effect_bail`；`MountTransfer` 支持 16 MiB 零 Token 字节直传（默认 `overwrite=false`，`true` 时校验非软链/非配置文件后原子替换）。
