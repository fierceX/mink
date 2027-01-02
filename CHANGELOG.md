# Changelog

## Unreleased

### 可分离式工具执行与无盘兼容模式（`mink-core`）

- 新增宿主级异步工具委托抽象 `ToolDispatcher`（`AgentOptions::with_tool_dispatcher`），支持按 Tool Call 粒度将执行面内置工具（`Read`/`Write`/`Edit`/`Glob`/`Grep`/`Bash`/`Python`/`PythonSandbox`/`RunCode` 等）委托给远端/本机执行器，子代理自动继承；强制保留控制面工具（`Todo*`/`Plan*`/`SelectProjection`/`SubAgent`）及 `Read`/`Grep` 显式命中的云端会话资源 URI（`artifact://`/`skill://`/`rule://`/`session://`/`image://` 与未知 scheme）在内核内执行（`Grep` 缺省 `path` 正常走委托），采用单边格式化契约并完整保留治理门控、图片 v7 §4 校验与按序 `ImageBatchBudget` 准入。
- 补齐 `ToolExecutionContext`（保留 `new` 兼容，新增 `call_id()`、逐调用隔离的 `cancel_token()`、`timeout()`、`memo_epoch()` 与 `RunCode` 经 `ToolExecutionMask` 收窄后的 `allowed_ptc_tools()`）、`ToolOutput`（标记 `#[non_exhaustive]`，新增 `ToolImageOutput`、`images`、`no_mutation`、`edited_paths`、`termination` 及 builders）与公开 `ToolError::is_argument()` / `message()`。
- 新增无盘工作区与临时会话兼容模式：`SessionPolicy` 与 `SessionInfo` 标记 `#[non_exhaustive]`，新增 `SessionPolicy::Ephemeral`（进程独占受管临时目录，在 `shutdown()`、`Drop` 及启动失败回滚路径可靠清理，并拒绝 `shutdown_for_restart`）；新增 `AgentOptions::with_local_workspace_discovery(bool)` 跳过对逻辑 `cwd` 的本地 `AGENTS.md`/项目 skills 扫描；`ToolDispatcher` 接管 `RunCode` 时放行无本地 Python 的 PTC 启动校验。
- 新增无 LLM、无会话文件的本地工具执行入口 `LocalToolExecutor`（`mink::runtime::tools`），直接复用 `mink-core` 原生内置工具实现（含 hashline `Edit`、`FileSnapshotStore`、图片回传与 PTC `RunCode`），支持 `memo_epoch` 同步、`reset_state()` 与 `strict_cwd_boundary` 路径边界防护。

### 多端远程目录执行（`mink-peer` / `mink-server` / `apps/web`）

- **`mink-peer`（schema v5）**：新增 `SharedWorkspace`（上限 32 个，`read_only` 强制 `allow_shell=false`）与按设备细粒度授权字段 `allow_remote_exec` / `allowed_share_ids`（独立于 `allow_control`，`v4→v5` 默认 fail-closed）；新增 `PeerHub::authorized_remote_exec`、`authorized_any`、`exec_workspaces_for`、`can_exec_share` 与 `subscribe_settings` 变更订阅，撤权同步断开入站流。
- **`mink-server` 执行面（Server B）**：入站按路径硬隔离权限并注入 `RemotePeerId`（`/api/exec/*` 仅认 `allow_remote_exec` 与中继开关，`/status` 仅授权远程执行时隐藏本机 `cwd`，其余整机控制路由仍严格要求 `allow_control`）；`TieredPool` 为 `/api/exec/tools` 分配独立并发配额（32/12，客户端单设备并发 8 有界排队与单飞 `boot_id` 探测，`PeerHub` 入站队列 64）与 8 MiB 请求体上限；`RoutePolicy::Auto` 下存在存活 0-RTT 中继 mux 且局域网无新直连提示时直走中继复用，且重复 `/status` 上报同一不可达 LAN 地址不再清空冷却；新增 `ExecExecutorPool` 按 `(peer, session, share, policy_hash, config_gen)` 池化 `LocalToolExecutor`（30 min 空闲 TTL、64 条目 LRU 上限、`strict_cwd_boundary=true`），支持 `CancelOnDrop` 断连取消与撤权/改策即时 cancel 在途任务；`ExecExecutorPool` 经 `Registry::build_local_executor_options` 统一继承宿主注入的 `ShellBackend`、`PythonBackend`、`PtcRuntime`、`ImageInputCapability` 及宿主级工具/沙箱配置（严格跳过共享目录项目 `.minkrc`，清空交互审批并强制覆写共享目录权限上限，配置热更新按 `agent_layer_generation` 平滑重建而不中断在途调用）；新增默认关闭的 `python-sandbox` feature、`GET /api/exec/workspaces` 返回每目录 `available_tools`、未编译 WASI 沙箱时对已授权 `PythonSandbox` 调用返回明确改用 `Python` 的参数级错误提示；新增 `POST /api/exec/tools`（无损透传 `exit_code`/`no_mutation`/`termination`/`is_argument_error`/`structured_value`/`images`/`edited_paths`）与 `GET/POST /api/exec/files`（复用工作区边界、`.minkrc` 隔离与只读上传拦截）。
- **`mink-server` 控制面（Server A）**：新增会话 sidecar `execution_target.json` 与不落盘受管虚拟路径 `<MINK_HOME>/.mink/remote-targets/<peer>/<share>`；实现 `PeerToolDispatcher` 直连 `PeerHub::open_stream`（超时 `timeout + 10s`、取消即断流、仅对严格 `409 stale boot` 刷新 `boot_id` 重试 1 次，并对 `<session_dir>/attachments/` Web 粘贴图片做双侧 `canonicalize` + 禁软链本地直通）；打通 `create_session`/`open_provider`/`switch_provider`/`SessionSummary`、`GET/POST /api/sessions/{id}/files` 透明代理、`reveal_file` 与工作区级 `.minkrc` 配置 403 拦截，以及本机管理接口 `/api/peers/local/workspaces*`、`GET /api/peers/{peer}/exec/workspaces`。
- **Web 工作台（`apps/web`）**：`PeerBar` 新增本机共享目录 CRUD 与逐设备 `allow_remote_exec` / 可访问目录范围授权；`NewProjectDialog` 支持切换「本机目录 / 远端设备」（Mode A `?peer=` 下自动隐藏远端 Tab 防多跳），`ComposeDraft` 持久化 `executionTarget`；侧栏分组显示远端设备徽标，对话顶栏展示执行目标状态胶囊与离线重检横幅，只读远端目录禁用文件上传并隐藏本机 `revealFile`。

### 会话级多端动态挂载（Session Mounts）

- **零改动 `mink-core` 的多目录挂载架构**：单个本机会话可同时保留主工作区（`local`）并动态热挂载最多 8 个远端共享目录（持久化于 `<session_dir>/mounts.json`，排除在子代理 fork 之外；`Registry` 按 `SessionLocator` 以 `Weak<RwLock<SessionMountTable>>` + 独立写锁热同步，零泄漏且不阻塞运行中 turn）。
- **模型工具面与 Prompt KV Cache 保活**：启用 `peer` 的非 Mode B 会话固定注册 `MountList`、`MountRead`、`MountExec`、`MountTransfer` 四个 `AgentTool`（兼容 `enabled_tools` 的 `mount:*` 展开；`MountRead`/`MountExec` 对远端超时预留 5s 余量防 `unknown_effect_bail`；`MountTransfer` 支持 16 MiB 零 Token 字节直传、可选 `overwrite` 默认 `false`、双向拦截 `.minkrc*` 与软链）及动态 `MountContextHook`（无挂载 0 字节注入，有挂载追加 `<session-mounts>` `EphemeralContextBlock` 不破坏前缀缓存）；`POST /api/exec/files` 同步支持安全相对子路径 `?path=&overwrite=`。
- **会话挂载 API 与 Mode A 双端桥接 UI**：新增 `GET/POST /api/sessions/{id}/mounts`、`DELETE /api/sessions/{id}/mounts/{mount_id}`、`GET/POST /api/sessions/{id}/mounts/{mount_id}/files`（同步暴露到本机与 Mode A 代理，含 16 MiB 上传上限与 180s 超时；修复 `target.ts` 为 `PATCH`/`DELETE` 附带 `X-Mink-Boot`）。Web 工作台新增会话顶栏 Mount Chips、`+ 挂载目录` 弹窗（Mode A 下双端桥接一键添加/最小权限放行当前电脑目录并挂到远端会话，绝不自动授控，支持临时共享卸载一键收回）与右侧文件树多根切换（`useDetails` 按挂载根隔离缓存，卸载自动回退 `'local'`）。

## v1.0.0-rc.3 (2026-12-29)

本版为 Mink 1.0 第三个候选版本，**仅推进应用线**：`mink-cli`（`mink`）、`mink-server`（含内嵌 `apps/web`）、`mink-peer` 与 `mink-relay` 同步推进至 `1.0.0-rc.3`；核心运行时 `mink-core`、Python SDK `mink-agent` 与其余扩展库保持原版本号不变。主线为多组中继与独立中继管理页、跨设备通知广播与一键跳转，以及 Web 文件面板定位/下载增强。

### Web 通知、跨设备广播与文件面板增强

- `mink-server` 新增进程级 `NotificationHub`（不依赖 `web-api` feature，嵌入式移动端宿主可通过 `Registry::notifications().subscribe()` 在 Rust 侧直接订阅本机与远端聚合通知）以及 `GET /api/notifications`、`GET /api/notifications/stream` 服务级 SSE 接口，覆盖对话完成（捕获真实 `text` 正文摘要并清空工具调用前过渡句）、对话失败、Goal 需人工介入/终态与新设备配对请求四类事件（主动取消不打扰）。
- 多端互控新增服务端聚合通知广播：本机 `mink-server` 后台复用 `PeerHub`（LAN 与多中继 mux）单连接订阅已配对设备的只读 `/api/notifications/stream`（远端仅流式输出本机事件以防循环广播，并在重连时按 `remote_id` 顶替关闭旧僵尸流，避免 429 竞态；为读流增加 60 秒空闲超时保护，并对 403/404 未授权或旧版设备执行 30s→300s 指数退避；单向控制端关闭 `allow_incoming` 也可正常接收通知）。
- Web 工作台新增通知中心（顶栏/侧栏通知铃铛与未读角标、全部已读/清空、接入返回栈）、前台 Toast 快捷跳转与浏览器原生 `Notification` 支持（串行完成首屏拉取后再带 `?since=` 打开 SSE 游标，携带 `tag: event.id` 去重，通过 `BroadcastChannel` 同步多标签页聚焦会话与弹窗认领，ArkWeb 内对本机事件静默以防与原生通知栏重复），点击通知可直接跳转至对应设备与对话；「设置」面板新增通知偏好与浏览器权限引导。
- Web 文件面板区分本机与远端交互：本机回环桌面端提供「在 Finder / 文件管理器中显示」（`POST /api/sessions/{id}/files/reveal`，仅本机回环可用，校验文件存在性、禁软链与反向代理头、带 500ms 节流，Linux/FreeBSD 自动检测桌面会话与命令，并在 `⋯` 菜单保留次级下载）；远端设备隐藏定位入口并开放全类型文件（含文本/代码/Markdown）及目录列表行的直接下载，同时将 `download=true` 附件下载上限放宽至 20 MiB（内联文本预览保持 2 MiB 上限）。

### 多组中继与独立中继管理页

- `mink-peer` 新增多组中继连接池（schema v4，自动迁移 v1–v3）：单机支持保存最多 16 组、并发启用最多 4 组自建 `mink-relay`，通过 WebSocket Ping/Pong 被动采集 RTT，提供 **自动择优（`auto`）**（低延迟优先 + 活跃隧道防抖 + 故障转移）与 **指定优先（`preferred`）**（指定优先 + 按序回退 + 恢复回切 + 离线冷却防白耗 RTT）两种模式，支持按节点增量热更新与 `mink-pair-v2` 多中继指纹交集配对（`relay_fps` 兼容旧 `relay_fp`）。
- `mink-server` 新增本地 `/api/peers/relays*` 与受控远端白名单 `/api/peer-relays/*` 管理 API（受 `allow_control` 与 `X-Mink-Boot` 约束，永不回显明文令牌）：支持按规范化 URL 的端到端加密并发增量 Upsert 推送同步（`POST /api/peers/relays/sync`，绝不隐式删除远端既有节点）；对经中继发起的破坏性变更强制执行「双端连通中继交集预检 + 15 秒两阶段确认自动回滚」防自锁保护（`/commit` 校验 `applied` 状态与存活路由，失败立即回滚并报 409）。
- Web 工作台（桌面与移动端 ArkWeb）新增独立全列「中继管理页」（`?view=relays`，接入硬件返回栈），支持多组中继增删改查、排序、单节点/一键全量测速、模式切换、切换管理已授权远端设备及多设备增量推送同步，自动勾选新增节点并禁用过期 WebView 缓存，在设备切换器中展示当前所走的具体中继名称。

### 版本范围

- 推进至 `1.0.0-rc.3`：应用线 `mink-cli`（`mink`）、`mink-server`（含内嵌 `apps/web`）、`mink-peer`、`mink-relay`
- 保持原版本号不变：`mink-core`（`1.0.0-rc.2`）、`mink-agent`（`1.0.0-rc.2`）、`mink-config`（`0.1.2`）、`mink-rim` / `mink-goal`（`0.4.0`）、`mink-mcp`（`0.4.1`）、`mink-trace`（`0.1.3`）、`mink-dag`（`0.2.1`）、`mink-jail-exec`（`0.1.0`）

## v1.0.0-rc.2 (2026-12-27)

本版为 Mink 1.0 第二个候选版本：`mink-core`（库名 `mink`）、Python SDK `mink-agent`、`mink-cli` 与 `mink-server`（含内嵌 Web 工作台）同步推进至 `1.0.0-rc.2`，配套升级 `mink-config` 至 `0.1.2`；其余扩展库与内部包保持原版本号。主线是全平台无网沙箱 **Host LLM Bridge**、FreeBSD 临时 Jail 监工 `mink-jail-exec`、Python SDK 三端沙箱贯通与发布链路加固。

### 沙箱与 Host LLM Bridge

- 新增全平台无网沙箱 **Host LLM Bridge** 与 FreeBSD 临时 Jail 监工 `mink-jail-exec`：`allow_network = false` 时工具彻底断网且无法获取真实 API Key，Agent LLM 请求经外层私有 UDS（`0700`/`0600` token 文件读后即删、白名单路由、禁重定向、SSE 零缓冲透传）转发；Linux（`bwrap`/`nsjail`）、macOS（`sandbox-exec`）与 FreeBSD（`backend = "jail"` + `doas`）共用同一模型。
- 修复 `--agent-jsonl` 模式（`mink-core` 与 `mink --agent-jsonl`）仅靠 `DEEPSEEK_API_KEY` / `DEEPSEEK_BASE_URL` 环境变量启动时未拉起 Host LLM Bridge 的问题：`build_llm_bridge_spec` 回退读取未命名 `ProviderCatalog` 默认条目的凭据与地址。
- 修复 FreeBSD `mink-jail-exec` 的 rctl 内存规则格式：`rctl_add_rule(2)` 只接受原始字节数，`max_memory_mb` 不再传入会被内核以 `EINVAL` 拒绝的 `M` 后缀；补充 rctl 集成断言与单元测试。注意 FreeBSD 15.2 的 `memoryuse:deny` 对匿名内存仍受上游 Bug 284815 影响，`max_pids` 正常生效。

### Python SDK 与发布

- 完善 Python SDK（`mink-agent`）沙箱支持与发布校验：支持 `sandbox_backend="jail"` 与 `sandbox_jail_exec`（`MINK_JAIL_EXEC`）、严格校验沙箱参数并统一大小写归一化、`sandbox_backend="off"` 时清除继承的 `MINK_LIMITS`、`--config` 透传 `provider.http_timeout_secs` 供外层 Host LLM Bridge 生效、`api_key` repr 脱敏、运行结束清理临时 `_mission-*.md`、`close()`/`terminate` 兼容 FreeBSD `doas` `PermissionError`；发布流水线同步构建 FreeBSD `mink-jail-exec` 并纳入 `check-release.py`，CI `macos-test` 新增 `sandbox_macos` 集成测试。
- `mink-config` 升级至 `0.1.2`：新增 `ProviderCatalog::available_providers` 与 `ProviderCatalog::provider_key_env_names`，以及 `is_symlink_open_error`（统一处理 Linux/macOS `ELOOP` 与 FreeBSD `EMLINK`），支撑 Host LLM Bridge 端点路由与环境变量剥离。
- `mink-mcp` 升级至 `0.4.1`（对齐 `mink-config` `0.1.2` 依赖下限以调用 `is_symlink_open_error`）；`mink-dag` 升级至 `0.2.1`（包含 FreeBSD 目录 `fsync` 容错修复并对齐 `mink-config` `0.1.2`）。
- 扩展 CI 与发布矩阵：CI 新增 FreeBSD 15 VM 实机测试（含 `mink-jail-exec`、`sandbox_freebsd` 与 Python SDK E2E）、Linux ARM64（`ubuntu-24.04-arm`）与 macOS Intel（`macos-15-intel`）测试与 E2E；应用发布与 Python SDK wheel 同步新增 Linux ARM64（GNU/musl）与 macOS Intel（`x86_64`）产物，并为原生 runner 增加 `--version` 冒烟校验。

### 构建与平台兼容

- 默认构建移除 `python-sandbox` feature：`mink-cli` 的 `full-cli` 不再透传启用 wasmtime/CPython WASI 沙箱，默认 `mink` 二进制不再包含 `PythonSandbox` 与 `wasi-python` PTC 后端；需要时通过 `--features python-sandbox` 显式启用。
- 缩短本地与 CI release 构建时间：默认 `[profile.release]` 改为 `lto = "thin"`（并行 CGU），CI 发布工作流同步复用 `lto = "thin"`；`mink-server/build.rs` 新增 `MINK_SERVER_PREBUILT_WEB_DIR` 支持跨节点复用单次构建的前端产物，`release-app.yml` 将 `verify` 与多架构构建并行化、单次多包编译共享 `mink-core` 产物（仍为 `mink-cli` 保留 `python-sandbox`），并在 `macos-latest` 上原生交叉编译 `darwin-amd64`；Linux x86_64/FreeBSD 迁移至 `ubuntu-24.04`，Python SDK 保持最小 `sdk-bin` 包。
- 修复 Windows 会话 JSONL 短写后追加句柄无法截断的问题，避免失败记录在下次写入时被当作完整消息保留。
- 修复 FreeBSD 运行时兼容：`O_NOFOLLOW` 同时识别 `ELOOP`/`EMLINK`，独占会话目录发布改用 `dlsym` 动态解析 `renameat2`（FreeBSD < 15.1 缺失 `renameat2` 时回退父目录独占锁保护的排他重命名），TUI 剪贴板与 `/trace open` 复用 Linux 分支，Bash 工具兜底探测 `/usr/local/bin/bash`，`mink-peer`/`mink-dag` 容忍目录 `fsync` 的 `EINVAL`/`ENOTSUP`。

### 版本范围

- 升级至 `1.0.0-rc.2`：`mink-core`（库名 `mink`）、`mink-cli`（`mink`）、`mink-server` 及内嵌 `apps/web`（`mink-web`）、`mink-agent`（PyPI，预发布安装需 `pip install --pre mink-agent`）
- 配套升级：`mink-config` `0.1.2`、`mink-mcp` `0.4.1`、`mink-dag` `0.2.1`
- 保持原版本号不变：`mink-rim` / `mink-goal` `0.4.0`、`mink-trace` `0.1.3`、`mink-peer` `0.15.0`、`mink-relay` `0.15.0`、`mink-jail-exec` `0.1.0`（内部包）

## v1.0.0-rc.1 (2026-12-18)

本版为 Mink 1.0 首个候选版本：`mink-core`（库名 `mink`）、Python SDK `mink-agent` 与 `mink-cli`、`mink-server`（含内嵌 Web 工作台）同步推进至 `1.0.0-rc.1`，Rust 扩展库按独立 SemVer 配套升级，内部互控包保持原版本号。主线是会话格式 v2 切换、公开 API 收敛，以及启动、关闭、持久化与输入回执边界的收口。

### 升级须知

- **会话格式 v2**：新会话默认使用 v2 持久地址；旧 v1 会话不再支持在线可写恢复，但仍可按会话引用离线检查与导出（`mink session check`、`mink trace export`）。批量升级请用离线脚本 `scripts/migrate_sessions_v1_to_v2.py`（默认 dry-run，`--apply` 写入，可 `--backup-dir` 备份）。
- **Rust 公开 API**：移除 `ImageFormat::extension()`、`mink::runtime::ResourceHandler` 与 `AgentOptions::with_resource_handler()`，`web-api` 移出 `mink-core` 公开 feature；`TurnRecord` 新增必填字段 `addressed_turn`，`UsageRecord` 移除 `cost_nano_cny`；`shutdown_for_restart()` 改返回 `RestartError`，准入被拒时从 `Rejected` 取回仍可继续工作的运行时。
- **工具契约**：`Grep` 实现 `head_limit`；`Read`、`Grep`、`Python` 与 `PythonSandbox` 拒绝此前被静默忽略的兼容参数；选择投影只接受轮次或步骤地址。

### 运行时可靠性

- **启动与关闭**：启动被取消时回滚运行时生命周期（写入关闭、日志退出、扩展逆序清理），并消除启动返回前的取消窗口；关闭开始后，克隆句柄的压缩与模型切换与新输入一致返回 `Closed`，不再抢占执行许可或误暂停外部 Goal。
- **会话目录**：新建会话先在临时命名空间写入初始化标记再排他发布，发布中断留下的空目录在扫描时被隔离，不再影响健康会话；Server 打开或切换服务商前校验工作区与会话目录身份。
- **输出脱敏**：结构化工具输出的文本与结构化值保持同步，脱敏后的原文不再经检查文本或事件日志外泄。
- **macOS 沙箱写入**：`sandbox-exec` 策略放行对 `/dev/null` 的写入，修复 `2>/dev/null` 等 shell 重定向报 `Operation not permitted`。

### 上下文投影

- 修正投影的收益预判、跨轮省略区间与用量结算：碎片墓碑不再误拒可行子集，越界区间不再整段跳过，低收益省略保留当前视图并可显式恢复，策划器收口轮的用量计入统计。

### 工作台与多端互控

- **输入回执**：Web 在任务与引导之间切换前先对账未确认的输入，回执异常时保留请求身份，编辑冲突时保留草稿；HTTP 与 SSE 回执不再包含编辑前原文。
- **停止请求**：本地与远端 `POST /interrupt` 统一要求运行时代次与目标轮次，过期请求返回 409。
- **配对与连接**：修复配对写盘失败残留授权、取消配对后仍显示待确认、停服后分发任务未退出；拒绝启用没有可用传输的连接策略，远端查询被限流时自动退避重连。

### 文档与发布

- 文档体系按 1.0 重建：38 篇收敛为 25 篇、7 个分组，重写核心指南与升级说明，清理失效旧页；官网补齐「多端互控」章节并优化首屏与章节交互。
- CI 增加 rustdoc 零警告门禁与迁移脚本端到端测试；发布校验区分应用线与内部互控包，并校验内部路径依赖及 README/文档版本与安装示例的一致性；根 README 与各子包 README 同步至 1.0 RC1。

### 版本范围

- 升级至 `1.0.0-rc.1`：`mink-core`（库名 `mink`）、`mink-cli`（`mink`）、`mink-server` 及内嵌 `apps/web`（`mink-web`）、`mink-agent`（PyPI，预发布安装需 `pip install --pre mink-agent`）
- 扩展库同步升级并统一依赖 `mink-core` `1.0.0-rc.1`：`mink-config` `0.1.1`、`mink-rim` / `mink-goal` / `mink-mcp` `0.4.0`、`mink-trace` `0.1.3`、`mink-dag` `0.2.0`
- 保持原版本号不变：`mink-peer` `0.15.0`、`mink-relay` `0.15.0`

## v0.15.0 (2026-12-16)

本版为应用线版本（`mink`、`mink-server`、`mink-peer` 与新增 `mink-relay`；Rust 库与 Python SDK 版本号保持不变），主线为个人设备之间的局域网与自建跨网互控，以及无感知多网卡发现与交互体验重构。旧版 `peers.json` 会在加载时自动迁移到 schema v3（清除非回环固定本机 IP），无需手动修改配置。

### 多端互控：零 IP 局域网与自动回切

- **零 IP 自动多网卡管理**：移除工作台「选择本机 IP」下拉框，启用互控即可自动监听全部有效私网网卡；自动过滤 Docker/veth/CNI/podman/awdl 等虚拟接口并按物理网卡优先排序（`peers.json` schema v3 自动将旧版非回环 `ip` 迁移为 `null`）；手机仅开 5G、暂无局域网接口时也可直接开启互控，连入 Wi-Fi / 内网后自动上线并重启 mDNS。
- **同子网发现 vs 跨子网直连**：mDNS 附近发现限定同子网 RFC1918 私网地址；`Api` 直连与 `mink-pair-v2` 邀请（携带多地址 `lan_addrs` 并兼容旧版单 `lan`）放行跨子网 RFC1918 私网互通。无同网段时不会暴露附近配对端口，开启发现且已配对时仍保留已配对设备内网互见；首次通过邀请/附近配对写入首个设备时立即激活已配对 mDNS，无需重启服务。
- **Relay → LAN 自动升级与 Happy-Eyeballs 竞速**：中继模式下同时通过已配对 mDNS 互见与端到端 `/status` 交换的 `lan_addrs` 提示，回到同一内网后自动切回 `LAN 直连`，平滑迁移实时 SSE 订阅并回收空闲中继通道。多候选 IP 并发竞速同时覆盖 TCP 与 TLS 握手（在 `Auto` 模式 1200ms 预算内跳过非 Mink 服务与过期地址、写入短冷却负缓存），同时始终保持 `IdentityMismatch` 致命不降级。

### 自建跨网中继（mink-relay）与传输架构

- **可插拔传输与多路复用（`mink-peer`）**：抽出 `TransportBackend` 抽象、`CompositeRouter`（支持 `auto` / `lan_only` / `relay_only`）与端到端 `mink-mux/1` 信用流控多路复用，同时维持低延迟控制通道与大流量 SSE 并发传输。
- **零内核依赖自建中继（`mink-relay`）**：独立二进制，仅盲转发端到端 Ed25519 RPK TLS 1.3 加密流（不接触明文会话）；默认 fail-closed（未配 `--token` 或 `--allow-peer` 拒绝启动），支持 `--token-secondary` 无停机令牌轮换、`-V/--version`、WebSocket 控制面心跳、配对窗口 `gate_token` 门禁与单节点/全局桥接限额；桌面内置 SPKI SHA-256 指纹钉扎（保存及测试前同步校验 64 位 hex，非法返回 400）、三态令牌更新与 `POST /api/peers/relay/test` 连通性实测。

### 配对、授权与 Web 工作台体验

- **紧凑设备切换器**：用侧栏底部（PC 展开行 / 折叠图标按钮）与手机标题行 / 空态顶栏 / 抽屉底部的紧凑切换器替代全局 36px 互控顶栏；菜单统一标出当前路径（`LAN 直连` / `中继已连接`），并为局域网在线的候选设备标注「局域网可达」。
- **扫码配对、设备名与一步授权**：`mink-pair-v2` 邀请码同时以纯本地 SVG 二维码展示（无外部请求），并支持宿主注入 `window.minkNative.scanQrCode`（如鸿蒙 Scan Kit）一键扫码填入；配对与 mDNS 广播自动交换清洗后的默认设备名；邀请方确认配对时提供默认不勾选的「同时允许它控制本机」一步授权选项；已配对设备卡片支持内联改名，移除 `window.prompt()`。
- **断连清晰承接与移动端优化**：远端不可达或被拒绝时在流内展示 `PeerDisconnectNotice`（「重试连接 / 刷新恢复」+「切回本机」双按钮，并在窄屏锁定阅读 chrome）；后台标签页暂停互控轮询，切回前台立即刷新；早期关闭配对弹窗可立即发送取消并清理孤儿监听端口。

### 安全边界与可靠性

- **隔离边界与准入保护**：`/api/peers/**` 仅在回环监听且未放开额外主机时挂载，叠加 `local_guard` 校验 `Host`、`Origin`、`Sec-Fetch-Site` 并拒绝转发头与 `HEAD`；远端代理沿用显式路由白名单、响应 MIME 过滤、SVG 沙箱与 90s 流式超时；入站采用分层并发池（高并发 SSE 占用业务槽位时仍为 `/status` 与 `/interrupt` 预留控制通道）。
- **状态语义与非破坏更新**：建流前拒绝返回 `delivery: "not_sent"`，写出后断线或超时返回 502/504 与 `delivery: "unknown"`；改名、开关发现、撤权或关闭被控仅终止对应入站控制权，不再切断己方正在观察对方设备的出站流。

### 构建与发布

- 将 `mink-peer` 的 `mdns-sd` 升级至 `0.23`（`if-addrs` 升至 `0.15`，`socket-pktinfo` 0.4.3 原生支持 FreeBSD `IP_RECVDSTADDR` / `IP_RECVIF`），打通 `x86_64-unknown-freebsd` 全特性交叉编译。
- `release-app.yml` 一并构建、校验并发布四平台 `mink-relay-*` 二进制；`scripts/check-release.py` 将 `mink-peer` 与 `mink-relay` 纳入应用线版本与 `publish = false` 校验。

## v0.14.0 (2026-12-14)

本版支持按会话选择模型端点，增加离线完整性检查，并改进长会话读取与中断恢复。升级时请检查命名端点和联网配置。既有会话无需批量迁移。

### 配置与命名端点

- 新增独立库 `mink-config`：`.minkrc` 的严格解析、分层来源与端点目录从内核拆出；`mink-core` 默认构建不再加载 TOML，启用 `config-file` 后可继续通过 `mink::config_file` 解析配置。
- 命名端点须在用户配置或显式配置中定义，项目配置不能声明或选择端点。每个端点独立声明模型、URL 与凭据（`api_key` / `api_key_env` / `auth = "none"` 三选一）。CLI、REPL、TUI 与 Web 可在空闲时重建运行时并保留历史；Server 对切换执行代际检查，固定后端拒绝 HTTP 替换。
- 原生联网由端点声明。独立检索必须显式配置 `[web.retrieval]` 与端点 `web.client`，不再自动复用聊天密钥；端点支持 `tools.exclude_tools`，依赖冲突在切换前拒绝。`/flash`、`/pro` 快捷命令移除，改用 `/model <别名>`。
- Web 工作台与设置页：首次对话即可选择端点与模型（随草稿持久化，首条消息前应用，失败不提交正文）；`GET/PATCH /api/config` 支持命名模式的增删改与默认端点，密钥只写不回显。

### 会话写入、恢复与完整性

- 写入改为单次 `SessionLease` 交接：运行期独占，关闭后旧 Handle、Artifact 管理器、附件对象与 TUI 剪贴板任务一律拒绝写入；取消等待关闭不会取消后台清理。
- 会话声明格式版本，可写恢复前校验格式、Todo 与 Plan 日志版本；中断的工具结果使用结构化状态，恢复按原始工具交换顺序逐行扫描，跨轮工具 ID 复用、UTF-8 尾行与事件续写不再是恢复例外。
- 长会话读取改为逐行流式：`turns.jsonl`、`events.jsonl`、`usage.jsonl` 与 `conversation.jsonl` 的缺口回填只保留 16 MiB 单行上限；启动时的历史校验、序号与工具配对合并为单次扫描，并统一不完整 UTF-8 尾部的处理。
- 新增只读 `SessionReader::integrity_check()` 与离线 `mink session check <会话或目录> [--json]`；中途 I/O 故障的错误包含文件与物理行号；离线 `ensure_metadata` 要求目录已存在并自行取锁，在线回填标题请改用 `AgentRuntimeHandle::backfill_session_title`。
- 共享会话目录会隔离带初始化标记且尚未发布的空会话，保证其他会话可恢复；旧写入者不能删除新会话所有者的 Plan 草稿或 Goal 事务日志。

### 上下文与模型能力

- 分层投影补齐语义时间线：墓碑与 Catalog 共用标签时间线（单处至多 24 条），Compact Catalog 始终拆分 `[omitted]`/`[protected]`，连续段按原子块参与预算并给出 dropped range；取消或清除草稿立即退休旧草稿，Plan 状态不因投影丢失。
- 图片能力在会话恢复与切换模型时重新解析：前缀或能力变化产生警告，已消费的历史图片保持文本引用；能力的权威来源是当前配置，而不是创建时的快照。
- 修复同名工具调用在投影、压缩缓存边界与离线检查中的交叉配对。

### 可靠性与资源边界

- Goal 在同轮复用工具 ID 时不再错误结算未决副作用，对已阻塞项的重复检查避免多余写入。
- 内置 SSE 客户端对单次响应正文、工具调用数量与累计参数设上限，超限丢弃候选并停止自动重试。
- 拒绝超出平台时钟或信号量范围的 HTTP、沙箱与 PTC 配置；输入回执版本耗尽后拒绝修改，而不是回绕。
- 模型超限恢复优先识别结构化状态与错误码，认证失败不再误触发压缩。

### 新库与扩展

- 实验性库 `mink-dag` 首发：可独立使用的持久化 DAG 调度库，支持模块化工作流、子图 map、条件路由、join 与检查点增量恢复；内置可选 Mink 驱动与显式白名单 `CommandDriver`，默认 CLI 不加载。

### Rust 依赖升级

- `mink-core` 升至 0.14.0，配置解析拆分为 `mink-config` 0.1.0。仅嵌入运行时的宿主可继续单独启用 `runtime`。
- 同时使用扩展库时，请配套升级到 `mink-rim`、`mink-goal`、`mink-mcp` 0.3.0 和 `mink-trace` 0.1.2，避免混用来自不同版本 Core 的公开类型。
- `mink-dag` 0.1.0 可独立使用。启用 Mink 驱动时使用上述 Core 和 Trace 版本。

### 工作台、终端与官网

- Web 工作台：会话级端点切换保留草稿与待处理附件；主题原始偏好交给宿主，支持分享文本、防熄屏与快捷方式动作；断线后可从离线状态恢复。
- 官网重构：首页改为真实截图的首屏与分章证据，手机端按五步流程组织；文档链接统一在本页阅读器打开，带分组导航与本文目录。
- 根 README 重写：按“一个内核多端复用”重组，示例代码纳入 CI 校验（CLI 参数、TOML 配置与 Rust/Python 片段）。

### 构建与发布

- SDK wheel 支持交叉编译（`CARGO_TARGET` + `cargo zigbuild`），可在 macOS/Linux 产出 `musllinux_1_2_aarch64`。
- 发布分轨：`core-v*` / `mink-*-v*` 发布 crates.io 库线，`v*` 发布二进制与 GitHub Release，`py-v*` 发布 PyPI；应用线（cli+server）与库线版本相互独立。

## v0.13.0 (2026-12-09)

本版在 v0.12.0 的基础上做了第二次结构性升级，四条主线：

- **上下文**：选择投影从「整轮省略」升级为可寻址（`T<n>.<step>`）、可加语义标签、可恢复的层级折叠——这是本版语义变更最大的一处，寻址协议、持久化状态与工具契约都随之改变。
- **外环**：微内核改为原生异步两段式生命周期，装配、回滚与销毁都成为可等待的确定过程；清理严格 LIFO，座位可在进程内共享。
- **工作台**：Web 文件页签支持图片、音视频与 PDF 预览，并在侧栏重新可见或本轮写过文件时自动刷新；服务端 `files` 接口改为原始字节直出。
- **收敛**：配置分层、事件与 trace 契约常量、公开 API 形状、SDK 协议入口统一；独立审核确认的 MCP 连接、配置读取与文件分类问题一并修复。

### 上下文：选择投影

- **寻址：整轮 → 层级 span**：新增 `T<n>.<step>`，可以只折叠一条工具交换，而不是整轮。`TurnAddressTracker` 随消息一同落盘，`tool_use_id` 复用时按发出顺序配对，重启后编号与配对不对漂移。
- **标签：墓碑带语义**：被折叠的 span 携带一句语义标签进入墓碑，替代此前只有行号范围的占位；标签经结构字符消毒，总数上限 64，重叠时新标签覆盖旧标签。
- **恢复：只增不减 → 可读回**：`restore` 能把已折叠的历史重新读回。自动阈值路径仍要求严格变小；只有显式 restore 才允许在输入上限内增长，且豁免按最终省略集判定——同一 span 又 restore 又 omit 不再放行净增裁剪。
- **边界与一致性**：活跃轮次的开场 user 输入与同轮 human guidance 不再被中途折叠，已完成轮次仍可整轮折叠；`opens_addressed_turn` 接受不含 `tool_result` 的多模态数组（`is_real_user_message` 的 compaction 安全边界不变）；`session://current/turns` 的 `T<n>` 改按记录自身物理行区间推导；摘要输入统一用 `build_conversation_index`；curator 无法解析的 span 只丢该条，不废掉整份提案；`ConversationStore` 落盘失败不再提前推进地址 tracker。
- **工具契约**：`SelectProjection` 的说明与参数语义同步为「整轮折叠 + restore」，不再只描述省略。

### 外环：微内核与扩展

- **异步生命周期（`mink-rim` / `mink-mcp`）**：`RimBundle` 升级为原生 `async` 两段式（`install` + `post_start`）；`Disposer` 与 `Scope::dispose_async` 支持严格 LIFO 的异步优雅清理，错误与超时记入 `DisposeReport` 而不短路后续清理；`RuntimeAssembler::assemble_options` / `start_runtime_with_seats` 消费 `AgentOptions` 所有权实现原子异步回滚，并支持进程共享 `SeatHub`；新增 `RimSession::shutdown` 统一编排。`McpRimBundle` 重写为直接 `await McpHub::connect_loaded` 与异步关闭，解除多线程运行时限制，并新增离线示例 `crates/mink-rim/examples/rim_demo.rs`。
- **插件统一（`mink-goal`）**：`GoalPlugin` 实现 `mink::runtime::tools::RuntimePlugin`，可直接经 `AgentOptions::with_plugin` / `apply_plugin` 装配，同时保留固有 `install_into`。
- **配置分层与 SDK 入口**：`mink-core::config_file::layers` 新增统一的 `EnvConfigLayer`（`Strict` / `Lenient` 两种模式，覆盖 `MODEL`、`MINK_ENABLED_TOOLS`、`MINK_LIMITS`、`MINK_PTC_BACKEND`、`MINK_SANDBOX_PYTHON_*`、`FILE_WRITE_MAX_BYTES` 等全部环境变量），`mink-server` 的环境变量解析收口为其薄适配层；抽出共享的 `mink::sdk_protocol::run_agent_jsonl` 供 `sdk-bin` 与 `mink-cli --agent-jsonl` 共用，`apply_provider_defaults` 与 `AgentRuntime::start` 失败时统一输出标准 JSONL `final` 事件。
- **事件与 trace 契约常量**：`mink::runtime::session` 暴露计费前缀（`BILLING_*_ID_PREFIX`）与事件枚举常量（`compaction_trigger`、`projection_outcome`、`subagent_status`）；新增 `mink_trace::schema` 统一管理全部 `mink.*` / `gen_ai.*` 属性键与 `HTML_CSP`，各导出器与 Server Trace API 统一引用，`"emergency"` 压缩一致识别为会话级 Span。

### 公开 API 与内部清理

- **API 收敛（`mink::runtime`）**：移除根模块的分组重复平铺重导出，统一从 `mink::runtime::{llm, tools, vfs, ptc, ui, session}`（或 `mink::prelude`）引入；高频核心入口（`AgentOptions`、`AgentRuntime`、`AgentRuntimeHandle`、`AgentEvent`、`AgentEventStream` 等）仍保留在根模块。
- **压缩状态清理**：移除永不写入的 `CompactionState::pinned_ranges`，旧版 `context-state.json` 的未知字段仍可向后兼容反序列化；移除未使用的 Cargo 依赖并修复 `mink-trace` README 链接。

### Web 工作台与服务端

- **服务端：`files` 原始字节直出**：`GET /api/sessions/{id}/files?raw=true` 从「UTF-8 文本包在 JSON 里」改为直接返回字节，文本上限 2 MiB、图片/PDF/音视频 20 MiB；按扩展名给出 `Content-Type`，固定 `nosniff` + `no-store`，未知二进制用 `attachment`，`&download=true` 强制下载，内联 SVG 附加 `Content-Security-Policy: sandbox`；`.minkrc` 拦截与路径穿越防护不变，目录项新增 `size`。
- **Web：自动刷新与多类型预览**：文件页签的文本缓存改为 stale-while-revalidate（命中先画、请求照发）；过期信号只有两个——侧栏从隐藏变为可见（手机保活不再需要重启 App）与本轮内容签名推进（行数/已完成工具数/轮次数），两者 300ms 防抖后静默重拉，`refresh`（顶栏与 `⋯` 各一个入口）是唯一清缓存的动作，侧栏隐藏时不发请求。图片（SVG 也走 `<img>`）、音视频（`playsInline`）、PDF（EmbedPDF/PDFium WebAssembly，`React.lazy` + 独立 chunk，`readOnly` 阅读模式，主题跟随偏好，引擎起不来则降级为下载卡片）与未知二进制的下载/原生预览兜底都在这一轮接入；`web_assets` 补齐 `.wasm` MIME，并把 CSP 扩到 `'wasm-unsafe-eval'`、`worker-src`/`media-src`/`connect-src` 的 blob 与 data。
- **工作台的独立审核修复**：PDF 查看器以 `media.url` 为 `key`，一次引擎失败不再锁死后续所有 PDF；侧栏隐藏时不再后台重拉，重新可见仍会刷新；下载入口按 `nativeCanDownload()` 门控（ArkWeb 无下载委托时点击会被静默吞掉），降级卡片统一用 `download=true` 的附件 URL，并在有原生打开器时提供「系统预览」；服务端把「文件名为类型」的文本文件（`Makefile`/`Dockerfile`/`LICENSE`/`.gitignore` 等，`Path::extension` 对它们返回 `None`）按文本服务，前端对「名字像文本、字节不是」的文件改走二进制卡片，不再把大块二进制解码进 DOM。

### 修复与加固

- **MCP 与配置读取（独立审核项）**：`--mcp-config` 与用户级 `~/.mink/mcp.json` 一致允许软链（Nix/dotfiles 布局）；`.minkrc` 读取在非 Unix 平台也拒绝软链，不再只依赖 `O_NOFOLLOW`；`refresh_tools_dirty_bounded` 在预算超时后仍会对已刷新完成的服务器 `reconcile`（否则映射永久停在旧工具列表）；配置读取错误报文改为「实际大小 + 上限」两个值。
- **`mink-core` / `mink-goal`**：`AgentOptions::fork_excluded_entries` 支持在 fork 子代理拷贝时排除扩展根状态文件（`GoalPlugin` 默认排除 `goal.json` / `goal-transaction.json`）；修正 `stream_input` 注册竞态与 `Drop`/关闭编排顺序；补充 `AgentRuntimeHandle::ensure_session_title` 与只读 `SessionReader::derive_title`，并在空标题会话上补回首个用户标题；完善内部轮次计费归属、lifecycle hook 与 `read_turns` 中/尾部缺口回填；`align_cut_outside_omitted` 无安全切点时显式回退；加固 Curator 标签扫描与编目预算，排除跨 `GoalEngine` 的并发状态竞争。
- **`mink-mcp`**：用户级 `~/.mink/mcp.json` 兼容 dotfiles 软链，项目级 `.mcp.json` 通过 `open(O_NONBLOCK | O_NOFOLLOW) + fstat` 拒绝软链/FIFO 与 TOCTOU，并在信任指纹中钉扎 `directToolLimit`；合并 `ServerEntry` 运行时状态锁，`retire_if_transport_error` 异步关闭断开连接并保留刷新失败旧缓存；Bearer 头严格校验与大小写无关冲突拒绝；媒体落盘与配置读取迁入 `spawn_blocking`，媒体临时目录按 256 文件 / 128 MiB LRU 清理；`McpGetPrompt` 跨消息共享 16 媒体块预算，Meta server 断开映射为工具运行时错误。
- **`mink-trace` / Trace API / CLI**：收敛会话树节点数与单文件正则读取上限（`MAX_SESSION_TREE_NODES = 512`，拒绝软链/FIFO）；`finalize_spans` 校验重复 `span_id` 与父子环；修复未闭合 `tool_use_id` 复用绑定、`CompactionCheck` 误标与异常 0 时间戳甘特图；运行中/未完成子代理标为 `Cancelled` 并带 `mink.subagent.incomplete`；Server Trace API 补充 `session_spans`（含独立会话压缩）并按白名单脱敏 HTML 导出；修复 Windows `/trace open` 命令注入风险。
- **`mink-server` / TUI / `apps/web`**：已提交的 `context_projection` 改经事件流严格保序，并在 `session_snapshot.projections` 持久化回放；统一 `.minkrc` 读写与原子保存的软链拒绝策略；修复宽屏 `Ctrl+P` 异步选中最新轮次与键盘导航、`/inputs` 编辑态及 `Esc`/方向键下的 SlashMenu 抑制与 `Tab` 撤销栈、首行换行输入的 `turn_index` 对齐；Web 端修正渲染期纯度并提供标签级文件内容缓存、调整设置/新建项目弹窗的硬件返回栈优先级、允许 Shiki 懒加载失败重试，并合并重复的 `visibilitychange` 会话列表刷新。

## v0.12.0 (2026-12-06)

本版三条主线：新增「选择投影」上下文管理模式；TUI 与 Web 工作台整体改版；新增 `mink-trace`、`mink-mcp` 等扩展能力。

### 上下文管理：选择投影

- 新增 `fork_curator` 上下文策略：模型在阶段切换时自己决定省略哪些已完成的过程，只折叠视图、不改写历史，被省略的内容随时可回读；原有的阈值摘要压缩退为兜底。
- 投影只允许「省略」，不允许凭空生成替代内容：用户指令、计划与最新 Todo 状态不会被省略，工具调用与结果成对保留，最近的工作尾部受保护；每次投影必须让视图严格变小，并有冷却与每轮上限，避免反复重选。
- 策划由独立的只读子流程完成，不进入主对话；它的用量计入会话总量，投影过程进入事件日志与 trace，可与策划子流程对照。

### TUI 与 Web 体验

- **TUI 界面重构**：渲染层整体改版——新版页眉/页脚、工具调用分组聚合、投影分隔条、浅/深双主题（切换即时重绘），长会话的阅读与定位更清楚。
- **TUI 新增面板与交互**：`/` 命令菜单、`@` 文件选择、`/turns` 历史浏览、宽屏 `Ctrl+B` Inspector 侧栏、`/trace` 导出 HTML 报告；后台加载失败会回投并复位状态，不再出现永久加载、历史空白或输入被锁。
- **Web 工作台改版**：新增命令面板与轨迹视图（整棵会话树的耗时与缓存命中瀑布，可定位到具体轮次并导出报告）；对话区重做卡片体系——投影分隔条、子代理过程行、运行态与思考行、失败工具行；新增「后开的先关」返回栈。
- **Web 文件与设置**：文件页签升级为多标签工作台（桌面全屏、手机右侧滑入，支持系统预览与分享）；设置页拆分为工作区与应用设置，支持用户级配置与字段级更新；移动端适配与首屏性能（语法高亮、面板懒加载）一并优化。
- **服务端配套**：新增会话 trace 接口与实时投影事件推送；支持热重载用户配置（改完 `.minkrc` 对之后新建的会话生效，无需重启）；配置保存与 MCP 重载串行化。

### 扩展能力

- `mink-trace`：离线可观测性。只读读取磁盘会话树，导出 Perfetto、OTLP 与单文件交互式 HTML 报告（`mink trace export`），用于事后排查耗时与缓存命中。
- `mink-mcp`：MCP 客户端扩展。可接入外部 MCP Server 的工具、资源与 Prompt，支持 stdio 与 Streamable HTTP；工具可直接暴露，也可经元工具按需检索；项目级配置需显式信任后才加载。终端提供 `/mcp`，Web 服务提供状态接口；`mink-server` 在显式收紧 `enabled_tools` 时默认按严格交集过滤 MCP 工具，并支持 `"mcp:*"` 显式展开已就绪工具。
- `mink-core` 会话与可观测：会话事件与用量日志补齐时间与耗时信息；子代理调用保留委派来源（父轮次、父工具调用），会话树可从磁盘重建；新增按轮次的干净会话投影资源，便于回顾与恢复；`0.12.1` 补强 `Notify::notified()` 唤醒、无门禁工具批中断与日志落盘顺序、fork 锁/inbox 隔离及选择投影跨轮冷却/作用域约束。
- `mink-rim`：将 `tokio` 与 `async-trait` 移至 `[dev-dependencies]`。

### 升级注意

- SDK 协议二进制 `mink-core` 从 `mink-cli` 迁到 `crates/mink-core`（`sdk-bin` feature），构建与运行路径随之变化。
- Python wheel 不再绑定 Goal 与终端依赖。
- 发布按 tag 分轨：应用二进制、Python wheel 与各库 crate 各自独立发布。

### 工程化与官网

- 官网首页重设计，新增 HarmonyOS 真机章节；新增隐私政策与用户协议页。

### 文档

- **文档链路**：补齐 `mink-trace` 的「导出 trace」使用指南、「离线 Trace 装配」机制页与「Trace 契约」参考页，登记清单并在总览、架构、用量参考与 crate README 之间互链，同时补 `crates/mink-trace/AGENTS.md`。
- **入口与示例**：README 增加鸿蒙手机版入口（独立仓库 `mink-hmos`：内核与会话层跑在设备 App 进程内，工具经宿主注入的执行后端在本机执行，界面复用 `apps/web`，只有模型推理走云端），补 Web 工作台快速开始与 `apps/web` 结构行，并修正跑不通的 Python 示例——`AgentSession` 未实现上下文管理器协议，原 `with AgentSession(...)` 会直接报错。
- **参考与机制页对齐实现**：v0.11 / v0.12 的实现推进后，部分页面落后于代码，本轮按代码事实重写：工具参考补 `SelectProjection`（`fork_curator` 配对与 `bail!`、必须单独调用、每轮增量冷却与硬上限、证据尾护栏、半开省略区间），配置参考改正 surface 门控与 `mink-server` 环境变量优先级，架构补 `mink-mcp`，用量与机器协议补新增字段，选择投影机制页落到已实现规则，trace 补 CSP 与环路防护等导出加固，HTTP API 补 `/api/version`，并修正已改为目录的模块路径。

## v0.11.0 (2026-11-29)

本版将 Goal 子系统拆分为独立 `mink-goal` crate，新增可选声明式外环 `mink-rim` 与可逆扩展接缝；把工具执行后端与 PTC 嵌入契约抽象为可插拔接口，统一 PTC 与 Python SDK 的 Python ≥ 3.10 门槛；工作台补上按工作区读写模型配置与普通文件上传，配置与上传路径按“不覆盖、不越界、失败可见”重做。

### 破坏性变更

- **Goal 子系统解耦为独立包 `mink-goal`**：将原内置于 `mink-core` 的 Goal 领域模型、持久化存储（`GoalStore`）、状态机与审核引擎（`GoalEngine` / `GoalDriver` / `GoalReview`）物理拆出至 `crates/mink-goal`，`mink-core` 只保留 5 组通用扩展原语（动态 `AgentTool` 与 `ToolExecutionMask`、`ExternalOwnerGuard`、`StopCause`、`InternalTurnRequest` / `ExtensionEmitter` / `ArtifactReader` / ephemeral child、`CompactionCheckpointProvider`）及静态边界守卫 `mink_core_sources_contain_no_goal_coupling`；`mink-cli`、`mink-server` 与相关示例改为通过 `GoalPlugin::install_into` + `GoalEngine::attach` 外挂组合，不需要 Goal 的纯 `mink-core` 宿主零 Goal 工具与状态开销；`RuntimeError::GoalActive` 泛化为 `RuntimeError::ExternallyControlled { owner }`。
- **可逆外环接缝与独立可选包 `mink-rim`**：`mink-core` 消除 `SessionEventSink`/`PostInitHook`/`TurnPolicyProvider` 单槽与静默覆盖限制（`ToolExecutionMask` 取交集、`ToolCallObserver` 组合、`ToolEffectJournal` 冲突 fail-closed），新增实例级 LIFO `RuntimeLifecycle`（覆盖启动失败回滚、`shutdown()` 与 `Drop`）、`RuntimePlugin`、异步策略门控 `ToolExecutionGate`（覆盖直调、`RunCode` 嵌套与子代理继承，超时/出错/关闭均 fail-closed 为 `ToolBlocker::Policy`）、落盘前输出过滤 `ToolOutputFilter`（改写 `Read` 时自动失效快照与 memo）以及关键审计事件 `EventLog::PolicyEffect`（同步写入 `_mink.policy_effect`），并通过 `handle.ext()` 提供返回 RAII `RegistrationGuard` 的运行期动态注册入口；在此之上新增独立可选 workspace crate `crates/mink-rim`，提供 `Scope`/`Disposer`、`SeatRegistry<P>` 三态仲裁与声明式 `RimProfile`/`RimBundle`/`RuntimeAssembler`（含启动原子回滚与 `RimSession` 作用域零残留绑定）。
- **工具执行后端改为可插拔**：`Bash` 与 `Python` 的执行从内置实现抽成 `ShellBackend` / `PythonBackend` 接缝，默认 `ProcessShellBackend` / `ProcessPythonBackend` 维持本机进程语义；嵌入方经 `AgentOptions::with_shell_backend` / `with_python_backend`（或 `mink-server` 的 `Registry::with_shell_backend` / `with_python_backend`）注入，子代理继承同一后端。绕过工具层直接调用执行函数的下游代码需改走 trait。
- **`mink-server` 的 HTTP 面变为可选 feature**：拆出 `lib.rs`，`web-api`（默认开启）之外只保留会话层——不引入 axum/tower-http，也不触发 `npm run build`；`mink-server` 二进制要求该 feature。宿主可把会话层嵌进自己的进程。
- **`Registry::new_with_user_layer` 返回 `Result`**：用户级配置读不出来或解析失败不再静默回退默认工具集（那会放开用户收紧过的限制），宿主须传播错误。
- **移动端桥接层迁出 workspace**：`crates/mink-mobile` 移入独立仓库，以 Git 依赖 + `[patch]` 本地覆盖的方式引用本仓库源码。

### 新增

- **可插拔执行后端**：`mink::runtime::{ShellBackend, ProcessShellBackend, PythonBackend, ProcessPythonBackend}` 与 `AgentOptions` 的 `with_shell_backend` / `with_python_backend`；`mink-server` 对应 `Registry::with_shell_backend` / `with_python_backend` / `with_ptc_runtime` / `with_image_input`。受限平台（无 `execve`、无系统 `python3`）可替换执行路径而不改内核。
- **PTC 嵌入契约**：`mink::runtime::ptc::BOOTSTRAP_PY` 提供 `run_embedded(reader, writer)`，宿主把一对二进制控制流交给它即可复用内置协议（工具桥接、输出限额、超时收尾）。嵌入模式保留宿主 cwd 与环境、不改写共享解释器的 `sys.stdout` / `sys.modules`；脚本输出、`print`、导入的 `sys` 与相对 `open` 按运行隔离，`workspace` 暴露项目目录。内置 subprocess/WASI 后端改用 `WORKER_BOOTSTRAP_PY`，`drive_bootstrap` 签名不变。
- **工作区配置 API**：`GET/PUT /api/config?cwd=` 按指定工作区读写 `.minkrc`（`cwd` 必须是绝对路径，省略时用服务启动目录）；摘要只回显掩码密钥，解析失败省略源行，文件预览对 `.minkrc` 及其暂存文件返回 403。
- **普通文件上传**：`POST /api/sessions/{id}/files` 把原始字节发布到会话工作目录（≤16 MiB），同名目标返回 409；与 `/attachments`（模型图片输入）分开。
- **显式创建工作区**：新增 `POST /api/workspace`；`GET /api/workspace` 恢复只读语义，不再顺手 `create_dir_all`。
- **`Registry::has_running_sessions()`**：供宿主判断是否有会话在跑一轮（例如决定是否申请后台长时任务）。
- **图片输入能力注入**：`Registry::with_image_input` 显式声明宿主支持的视觉输入形式，不再依赖环境变量解析。

### 变更与修复

- **PTC Python ≥ 3.10 版本门槛与启动期探测**：将 `subprocess-python` 后端最低要求明确为 **Python ≥ 3.10**（避免 3.9 下 `isinstance(x, A | B)`、`match`/`case`、`zip(..., strict=True)` 等常见模型生成代码在运行时触发非预期失败与额外提示词约束）；在 `PtcConfig::validate_for_runtime` 增加解释器可执行性与版本探测（低于 3.10 启动即 fail-closed 报错，给出 `[ptc].python_executable` 与 `wasi_python` 指引），同时在 `crates/mink-core/src/ptc/bootstrap.py` 保留运行时 `sys.version_info >= (3, 10)` 防线并以 `dont_inherit=True` 编译用户代码；同步更新文档，并在 CI 新增 `macos-test`（macOS + Python 3.10 最低版本单测与 Python 3.9 拒绝校验）。
- **Python SDK 最低版本提升至 3.10**：`pyproject.toml` 的 `requires-python` 由 `>=3.9` 改为 `>=3.10` 并移除 3.9 classifier，与 PTC `subprocess-python` 后端的 Python ≥ 3.10 门槛保持一致；Python 3.9 环境安装 `mink-agent` 时由 pip 直接拒绝。
- **Prompt workflow 渲染器错误返回**：将 `crates/mink-core/src/prompt/workflows.rs` 中全部 `primary_provider(...).unwrap()` 替换为带工作流 ID 与缺失能力名的可诊断 `Err` 返回，避免库嵌入场景下因能力解析不一致触发 panic。
- **配置写入与并发**：保存改为每次请求独立的 0600 临时文件 + 原子替换（不再共用 `.minkrc.staged`），并发保存不会互相覆盖，权限不会从 0600 放宽到 0644；目标工作区目录不存在时先建目录。
- **上传发布语义**：`persist_noclobber` 依赖 `linkat`，鸿蒙沙箱拒绝（EPERM）时降级为 `O_CREAT|O_EXCL` 排他发布——同样不截断、不跟随符号链接，冲突仍映射 409。
- **同步语义**：附件与图片缓存区分“发布前写入失败”（真实错误照常返回）与“发布后目录同步失败”（已发布、持久性未确认）；仅在平台明确不支持或鸿蒙沙箱拒绝同步时降级，`EIO` / `ENOSPC` 等真实写回错误不再被吞。
- **Web 工作台**：命令面板新增“上传文件”（图片进附件、其余落到工作区）；设置页支持 provider 配置（`api_key` / `base_url` / `model`）并按当前会话工作区读写；上传失败逐文件显示文件名与原因；原生宿主可经 `window.minkNative` 注入应用级入口，桌面端按存在性不渲染。

## v0.10.0 (2026-11-27)

本版引入 Python 宿主 Programmatic Tool Calling（PTC / `RunCode`）与可配置的 DeepSeek 网页搜索/读取能力，收敛 Rust 嵌入 API（`GoalController`、`mink::prelude` 精简与分组子模块），并全面加固沙箱隔离、核心热路径性能及长生命周期稳定性。

### 破坏性变更

- **Rust 嵌入 API 收敛**：将 `AgentRuntimeHandle` / `AgentRuntime` 上的 22+ 个 Goal 控制方法收口为 `handle.goals()` / `runtime.goals()` 返回的 `GoalController<'_>`（同时移除已废弃的直调入口 `create_goal` / `create_and_start_goal`）；新增分组公共子模块 `mink::runtime::{llm, tools, vfs, ptc, goal, ui}`，将 `atomic_replace` / `restrict_private_dir` / `reexec_in_sandbox` 标为 `#[doc(hidden)]`，并将 `mink::prelude` 精简为约 25 个核心嵌入类型。
- **自定义工具定义新增字段**：`ToolDefinition` 新增 `pub ptc_exposure: ToolPtcExposure` 字段；通过 `ToolDefinition::new(...)` 构造的调用方无需改动，直接结构体字面量构造的下游代码需补充该字段。

### 新增

- **Python 宿主 Programmatic Tool Calling（PTC / `RunCode`）**：新增 `PtcMode`（`off` 默认 / `tool` 别名 `hybrid` / `exclusive`）与 `RunCode` 工具。模型可通过一段顶层 `await` Python 3 程序经 `await tools.<Name>(...)`、`gather(...)`、`inspect(*values)`、`ToolCallError` 与 `Image` 句柄编排工具流水线；默认由受控 `python3` 子进程经独立 FD 3 NDJSON 通道与可选 OS 沙箱运行，开启 `python-sandbox` feature 时支持 WASI CPython 后端；调度桥维护只读滚动并发池与写入/命令串行屏障、子调用配额与 `<parent>:ptc:<n>` 事件，保留 Hashline snapshot、ReadMemo、`TodoAdvance`、多图预算与 `artifact://` 落盘保护；支持 `--ptc`、`MINK_PTC_MODE`、`.minkrc` `[ptc]`、JSONL `options.ptc`、`mink-server`、Web 工作台 `ptc_run` 卡片与 Python `SandboxConfig.ptc_mode` / `ptc_config`。
- **PTC 库嵌入参数与扩展面补齐**：`AgentOptions` 新增单项 PTC 参数设置器（`with_ptc_backend`、`with_ptc_python_executable`、`with_ptc_timeout_secs`、`with_ptc_max_timeout_secs`、`with_ptc_max_parallel_sub_calls`、`with_ptc_max_sub_calls_per_minute`、`with_ptc_max_output_bytes`、`with_ptc_max_message_bytes`、`with_ptc_max_pending_calls`、`with_ptc_stop_grace_ms`），`PtcConfig` 新增流式构造与 `resolve_run_spec()`；`mink::runtime::ptc` 补齐 `CancellationToken`、`InterruptSignal`、`SubprocessPythonPtcRuntime`（及可选 `WasiPythonPtcRuntime`）与 `ToolPtcExposure`；新增 `ToolDefinition::with_ptc_exposure(ToolPtcExposure)`（`Default` / `DirectOnly` / `ProgrammaticOnly`），修复仅启用自定义工具时的校验/暴露问题，并统一 `"hybrid"` 别名支持。
- **DeepSeek 网页搜索与读取**：接入 DeepSeek 网页搜索与读取，通过 `[web]` 分别开启独立 Search / Fetch、对话内置搜索和内置读链。终端和 Web 工作台支持 `/web-search`、`/web-fetch`，工作台展示联网状态、网页结果和回答引用。Rust、JSONL 和 Python 宿主可使用同组开关。

### 变更与修复

- **Edit 边界与统一错误分类**：`Edit`（Hashline / Replace）在读取前增加文件大小预检（`file_write_max_bytes`），`move_file_noclobber` 支持跨文件系统回退拷贝替换，禁止绝对路径后缀回退；对齐 `reqwest::Error` HTTP 状态码与 `llm::recovery::is_retryable_http_status`，取消态 `send_once` 定型为永久错误，Goal 期间普通轮次返回类型化 `RuntimeError::GoalActive`。
- **配置与核心热路径**：补齐 `tool_timeout_secs`、`llm_*_timeout_secs`（`>= 0`，`0` 为禁用）、`llm_wait_heartbeat_secs` 与 `edit_fuzzy_threshold` 启动校验，消除 `SdkSkillDiscoveryPolicy`/`SdkCapabilityExposure` 重复枚举与 CLI 配置层静默吞错；实现 `OpenAiRequestBody` 流式零拷贝序列化、`project_consumed_attachments` `Cow::Borrowed` 快速路径、`summary_tokens_over_budget` 预算复用、O(n) 工具配对修复、`AppendOnce` 尾换行单次修复、多图/文本 `Read` `file_summary_metrics` 跳过磁盘重读与多 `Read` 并发图片分类；Goal 迭代预注册增加 `abort_unstarted_iteration` 回滚、`shutdown()` 4 路 flush 并发执行、`SessionLease::drop` 显式 `flock` 解锁与 typed `EventLog::GoalUpdated`。
- **信号、子代理与 CLI/TUI 优化**：补齐 `guard_blocks`/`warning_count` 重置与 Go/TypeScript/Java 编译/运行报错模式；子代理 `drain_pending` 改用 `Notify` + `timeout_at` 并统一协调器与执行器截止时间；REPL 等待改用 `tokio::select!`、历史回放卸载至 `spawn_blocking`、broker 异步派生非阻塞 Goal 控制命令、`TuiState::apply` 按值消费并修复缺失 `sub_detail` 的 `SubAgentOutput` 丢失、缩窄光标移动时的草稿克隆与 `sub_agent_detail_lines` 折行；原生联网声明由用户开关决定，关闭时在预算估算前移除阅读签名，直接搜索和读取遵循已提交输入修订并由 TUI 恢复历史。
- **沙箱、核心生命周期与并发架构收敛**：`[sandbox_python]` 新增 `max_memory_mb`（默认 `256`）限制 `WasiSandboxPython` 与 WASI PTC 实例线性内存，并在中断后设 2 秒有界收尾；PTC 调度桥将父级中止与 `run_cancel` 联动并把 `Bash`/`Python` 子调用超时收紧到剩余运行预算；Linux `bwrap`/`nsjail` 移除了无条件 `/run` 挂载（仅按需挂载 `/run/systemd/resolve`），PTC 子进程不挂载 `$HOME`，并在启用沙箱时拒绝 `MINK_HOME == $HOME`；`AgentRuntime::Drop` 自动清理会话租约；修复 `BeliefTracker::decay`、`GoalStore` 清理 `goal-transaction.json`、`session::init` 原子追加及四处核心路径 panic；`InputInbox`/`PlanStore`/`CompactionEngine` 异步化，提供 `SessionReader` 类型化投影接口，TUI channel 改用原生 Tokio 通道。
- **工程化**：`crates/mink-core/Cargo.toml` 排除包内测试专用文件（含 `src/regression.rs`），CI 增加 `Swatinem/rust-cache@v2` 并去除重复 `npm ci`，根 `AGENTS.md` 瘦身至 10 KiB 内并将子系统不变式下沉至 `crates/mink-core/AGENTS.md`、`crates/mink-cli/AGENTS.md` 与 `apps/web/AGENTS.md`。

## v0.9.1 (2026-11-25)

本版重点围绕运行安全、热路径性能、架构模块化拆分以及 Web 工作台体验进行了全面加固：修复沙箱/进程/持久化边界与并发竞态，加固 `mink-server` HTTP 安全中间件与 SSE 广播保序，优化 Web 工作台流式渲染、快捷键与按需分包，并收敛公共 API 边界与测试体系。

### 变更

- **子代理批内并发上限 8 → 20**：`SubAgentCoordinator` 的批内并发名额改为 20，第 21 个及以后仍排队等待名额而不拒绝；`sub_agent_timeout_secs` 仍从获得名额后起算，排队不计入。该上限是每批工具调用的运行时常量，不属于 `[tools]` / JSONL `options.tools` / Python `SandboxConfig` 的配置项。新增并发峰值回归测试，并把排队顺序与「入队后仍获完整超时预算」用例扩到 21 个子代理。

### 修复

- PythonSandbox 的取消和超时按执行实例隔离。Goal 中已派发的扩展工具被中断时保留待对账记录，停止后续工具调用。
- Server 创建和细化 Goal 草案超时后等待该轮实际退出再响应；显式绑定其他 IPv4 回环地址时也可通过对应地址访问。
- Web 加载历史时保留读者正在看的轮次，即使期间收到实时消息；Full TUI 滚回已回收渲染缓存的工具卡后可立即点击。

- 信号警告保留工作区并提示复核近期编辑，保护其他编辑器同时保存的内容。
- 正文工具调用兼容仅接受 backend 声明的包装协议；JSON 示例与推理中的普通讨论保留为文本。
- 批内致命错误保留已取得的同批结果，明确记录未知执行结果，Goal 在重开后继续保留未决副作用。

- **`mink-server` 安全边界、热路径性能与配置/架构收敛**：增加 `Host` / `Origin` / `Sec-Fetch-Site` 中间件（支持 `MINK_SERVER_ALLOWED_HOSTS`）、响应安全头、API `Cache-Control: no-store`、`/api/*` 404 JSON 兜底、请求体上限（默认 2 MiB / 附件 16 MiB）、`IpAddr` 启动校验与非 loopback 告警；文件与 artifact 读取改用 `O_NONBLOCK | O_NOFOLLOW` 并限制 `MAX_DIR_ENTRIES = 2000`（返回 `truncated`）及受限错误消息；广播事件改用 `Arc<str>` 零拷贝与类型化分类、增量 delta 追加并把序列化与广播移出投影锁、开放大历史仅读有界尾部、`reserve_goal_run` 改用 `Notify` 消除 10ms 轮询、`session_dir` 在 `?project=` 时直接 O(1) 定位并把扫描与附件读取卸载到 `spawn_blocking`、`ActiveOpGuard` 保护在途控制操作不被 reaper 误杀；统一 `.minkrc` 解析辅助函数至 `mink::config_file` 消除 CLI/server 漂移，并把 `api`、`registry`、`runtime`、`agent_config` 拆分为子模块。
- **Web 工作台交互、稳定性与性能优化**：转录区新增 `ResizeObserver` 流式自动跟底与 `useLayoutEffect` 前插翻页锚定；输入区支持自动增高、稳定命令面板并在 `Escape` 后保持收起直到编辑斜杠草稿，空白会话 Hero 输入框补齐模型切换，`NewConversation` 展示创建进度并同步页面 `document.title`；分离 `openError` 与可关闭的 `actionError` 并消除渲染期存储副作用；`useAttachments` 移出状态更新器副作用并跟踪回收 `blob:` 预览 URL；`DetailPanel` 目标审批/对账改用内联输入取代 `window.prompt`，`GoalBar` 图标按钮补全 `Tooltip`，修正 `ChangedFiles` Hook 顺序，新增 `Cmd/Ctrl+B` 切换侧栏与 `Cmd/Ctrl+.` 中断快捷键，断网恢复时立即重连 SSE 并校验服务端资源版本；拆分核心视图与数据模块、`Transcript` 按轮次 memo 化减少流式重绘、`workbenchReducer` 对顺序 `conversation_committed` 走增量折叠、`reducer` 用 `WeakMap<..., Set>` 加速事件去重；动态按需加载 KaTeX（仅保留 `.woff2` 字体）、空闲延迟预热 Shiki 并配置 `manualChunks`，主入口 JS 从 `1,349.25 kB` 降至 `785.24 kB`。
- **沙箱与执行安全加固**：消除 `reexec_in_sandbox` 在多线程 Tokio 运行时中调用 `unsafe std::env::set_var` 的未定义行为（改由 `Command::env` 传参并前置 CLI 沙箱自举）；修复 macOS 空 `write_dirs` 退化为全盘可写、忽略 `allow_network=false` 及 SBPL 路径转义漏洞；修复 Linux `bwrap`/`nsjail` `$HOME` 挂载遮蔽写目录、兄弟读目录前缀误判及 `nsjail` 环境/网络参数缺失；修复 `PythonSandbox` 超时/取消误报成功、`script_file` 越权读宿主机文件及 `cwd` 注入；修复 Bash 安全策略大小写敏感 symlink 绕过、命令串联及拆分 `rm` 参数漏检；`AttachmentStore` 改用 `O_NOFOLLOW | O_NONBLOCK`、原子 `0o600` 权限、单调序列防冲突与父目录 fsync。
- **核心持久化、并发与 Goal 状态机修复**：`GoalStore::settle_iteration` 首次结算递增 `revision` 保持 CAS 完整；`confirm_goal` 在未启用 driver 且无 Tokio 上下文时不再误触发 `Faulted`；合并 `GoalReviewSession` 双锁并移除锁内回调与 15+ 处生产 `.unwrap()`；`StatsTracker::flush` 在 `spawn_blocking` 前释放读锁；异步/持锁事件日志改用非阻塞 `send_best_effort`；`ConversationStore::ensure` 改用非截断 `create + append`；`CompactionEngine::build_summary_input` 复用 `checkpoint_prefix` 修复活跃 Goal 二次压缩 prefix cache 失配；Fork 子代理清理改用单 `AtomicU8` 状态机消除目录泄漏竞态。
- **核心引擎、工具与一致性加固**：收口 `mink_core::ui` 与 `ResolvedSessionRecord` 公共 API 边界；`AgentOptions::validate_runtime_config()` 补齐工具与自定义工具校验；`errors::classify_anyhow` 改用类型化 `LlmUpstreamError` 分类并修正 HTTP 400 归类；修复 `shutdown` 纯超时被误报为 `RuntimeError::Command`、`input_inbox` 早失败未收口及 `pause_if_active` 状态竞态；`Replace` 多项编辑改为全量内存预检后单次原子写入；`Hashline` 支持锚点内 `..`、校验锚点行 `seen_lines` 并避免 Rust 生命周期单引号干扰括号平衡；SSE 解析保留纯空白推理增量且忽略空 `tool_calls` 元数据覆盖；自定义工具响应 `CancellationToken`、读批致命错误中止剩余任务、进程组信号安全校验 `pid_t`、摘要取消监听改为 Drop 守卫；原子替换在 rename 前显式释放句柄，补齐 `PlanStore`/`ArtifactManager` 父目录 fsync、恢复路径与 `existing_artifact_refs` 异步阻塞卸载、`Wasmtime` 模块缓存及大文件/FIFO 边界防护。
- **CLI / TUI 关键可用性修复**：Release（`panic = "abort"`）下 panic hook 完整恢复所有已启用的 TUI 终端模式且先恢复后打印错误；修复 `/goal status` 与 `/goal create` 落入默认分支创建错误 Goal；修复 `wrap_lines_word` 静默吞掉空行；修复历史回放子代理无法点击及 `restored_sub_detail` 死路；`mink-cli` 启动校验补齐 `llm_recovery.validate()`。
- **CLI / TUI 流式净化、内存与交互体验修复**：TUI 流式 `Thinking`/`Text` 接入有状态 `ControlSequenceFilter` 拦截跨分片 ANSI 转义，同步补齐 `ToolResult`/子代理标题/待办详情与同步 artifact 读取净化；修复提前完成目标状态栏丢失验收依据、小终端下文件选择器越界与残留绘制；统一 REPL 双 Ctrl+C 状态、退出时中止信号任务并中断在途 turn；剪贴板提取增加 5s 超时与强杀、完善 AppleScript 转义与异常句柄关闭并支持 Linux `wl-paste`/`xclip` 回退；`conversation.jsonl` 标题推导与 `events.jsonl` 回放改为流式逐行读取，`/skills` 发现卸载至后台线程；Full TUI 渲染缓存按视口窗口淘汰、Inline 提交释放工具与目标载荷、输入历史与失败草稿设上限、鼠标/尺寸事件跳过草稿克隆、行内 Markdown 解析避免未闭合定界符二次方退化；`parse_size_bytes` 防乘法溢出、`resolve_model_label` 生效配置别名、`parse_args` 支持 `--` 与 `--opt=val`；`run_tui` 改为原生 `async fn` 并清理冗余依赖。
- **核心热路径性能、测试速度与 CLI 细节打磨**：SSE 解析改为单游标批量 `drain` 并用 `bytes::Bytes::from_owner` 零拷贝透传请求体；`estimate_openai_converted` 改用零分配流式字节计数消除全量消息克隆与缓冲分配；`strip_dsml_tags` 缓存静态正则；全仓移除 `once_cell` 依赖改用标准库 `std::sync::LazyLock`；62s verifier 墙钟测试归入 `slow-tests` 并拆分 `session/goal_tests.rs`；`--print` / `--agent-jsonl` 机器模式不再向 stderr 写入 ANSI 恢复提示或 OSC 0 标题；REPL 标题输入统计补齐 `total_cache_creation_tokens` 并清洗模型名；TUI `/details` 补齐 Goal 入口并修正折叠 Goal 卡标签、详情页忽略粘贴防误改草稿、回放保留 `ToolCall.input`、修复 `truncate_with_ellipsis` 极窄宽度越界；合并 `mink` / `mink-core` 二进制入口并修复 `mink-cli/build.rs` 动态追踪当前 Git 分支与 worktree。
- **Web 新建对话复用旧会话身份**：首条消息提交成功后，compose 记录不再残留。原先 composer 在提交前清空输入框，落盘记录因此是空正文，而结算按「提交正文相等」比较，永远不成立；记录里的 `draft_id` 与 `request_id` 于是一直被下一次「新建对话」复用——先用旧 `draft_id` 幂等解析回旧会话（所以提示「会话已创建」），再用旧 `request_id` 提交不同正文，被准入判为 `request ID conflicts with an existing input`，失败后走同一条结算路径，项目从此每次都撞同一句错误。现在按身份（`draftId`+`requestId` 相等）结算且成功与 adopt 两条路径都执行：空正文或与提交正文相同的记录删除，发送开始后新输入的正文保留但换成新身份，读者换成的另一份草稿不碰。新增 compose 结算单元用例与两条 App 级回归（受理后、拒绝后均不再复用旧身份）。

## v0.9.0 (2026-11-04)

本版新增可嵌入的类型化会话事件与终态失败原因，修复首次发送的草稿/附件竞态、压缩事件出口与应急摘录标记，并继续收敛 Web 工作台、Goal 预算与内嵌前端构建。

### 破坏性变更

- **终态失败分类**：`TurnOutcome` 新增可选 `failure: TurnFailureReason`，`TurnDecision::Failed` 改为携带 `{ reason, detail }`。`failure` 同时写入 `TurnFinal` / `TurnError` 事件、`SdkFinal` 与 Python `result["failure"]`；成功轮次省略该字段，旧事件日志仍可解码。失败原因来自 typed tag/downcast（provider、请求期限/重试耗尽、上下文溢出/不可用、格式窗口耗尽、max_turns、signal abort/handover、持久化、Goal 预算），不再用 error 文本决定宿主重试策略。外部直接构造 `TurnOutcome` 的代码需补 `failure: None`；`AgentEventKind` 不变。
- **Rust 嵌入 API**：增加可选 `mink::config_file` 入口，用于解析共享 `.minkrc` schema；`RuntimeError` 增加 `GoalActive` 变体，穷举匹配的下游代码需要处理该变体。

### 新增与修复

- **嵌入事件契约**：公开 `mink::runtime::SessionEvent`（`events.jsonl` 词汇表）与 `SessionReader::events` / `events_since(offset, max_events)`。读取只消费完整行，末尾半截行留待下次；未知事件类型与坏 JSON 计入 `skipped` 而不失败；偏移超出文件返回 `truncated` 并重置为 0。新增 `SessionEventSink` / `AgentOptions::with_session_event_sink`，宿主可在不开启磁盘日志时实时收到 typed 事件，并用 `wants` 过滤 Text/Thinking/PrefixSnapshot；子代理继承父 sink 并携带自身 session id。
- **嵌入事件一致性修复**：压缩引擎的 `compaction_check`、`compact` 与摘要 usage 改经共享 `SessionEventSink` 出口，`log_events=false` 时仍可观察（此前直接写 writer 或提前返回而漏投）；Goal 结算在 `TurnFinal` 之前完成，结算失败时 `TurnOutcome`、sink 与 `events.jsonl` 的唯一终态均为 `failed/persistence`，不再出现先成功后失败的双终态。`SessionReader` 同时从 `mink::runtime` 根重新导出。
- **Web 首次发送的草稿消费**：首条消息成功只按提交时冻结的附件快照移除对应条目，不再把会话附件清空，因此回执延迟期间新加的图片会保留；上传过程中按草稿条目 key 合并并同步通知已挂载附件栏，避免其内存旧状态回写覆盖并发新增项。首条消息失败恢复旧正文时仅在会话尚无草稿时写入，不再覆盖读者后来输入的内容。两处均有 App 级回归测试。
- **应急摘录标记**：修复初始请求截断标记缺少 `]` 的问题（`[… N bytes omitted…]`）；超过 3600 字节的请求进入应急摘录时标记不再与尾文粘连。新增截断标记闭合断言。
- **Web 附件消费归属**：草稿条目持久化独立于内容 id 的 `key`；提交记录携带冻结的条目快照（`attachment_snapshot`，仅本地，不过 wire），受理后只消费快照命名的条目。服务端按内容去重，重复选择同一图片会得到相同 id，不再因此被旧回执误删；Composer 不再自行清空附件，确认消费只由会话视图或首次发送流程执行。
- **Web 旧版提交迁移**：没有条目快照的旧未决提交在恢复边界一次性迁移为显式 `known:false`（持久化），受理后不再按内容 id 猜测并删除草稿；删除旧图后重新选择同图不会被旧回执误删，仍用原 request_id 对账。`无快照` / `known:false` / `known:true,keys:[]` 三态区分，存储与 rail 共用同一纯消费判据；`uncertain` 的类型改为真实的 `PendingSubmission`。
- **Web 阅读栏操作状态**：Composer 将命令/提交的在途与失败状态上报给 Conversation，统一谓词据此保持操作栏可见；成功提示与失败文本分开表达，失败在编辑草稿或下一次操作时解除，成功提示不锁定阅读模式。
- **workflow 解析**：提示词 workflow 选择改为一次 eligibility 筛选 + 每个互斥组择优的声明顺序输出，移除不再需要新增事实的固定点循环；选择、facts、顺序与 fingerprint 由测试期旧实现 oracle 在全部已编译 surface 组合上对比验证。
- **Web 闲置代码清理**：删除无消费者的 `ConfigField`、`settings-form` 组件族，store 中未使用的 `defineStore`/`shallowEqual`/slot 契约类型（保留命令面板仍用的 `createSnapshotStore` 与 `SnapshotStore`），以及前端闲置的 `api.sendTurn`/`api.closeSession` 包装。命令面板、模型座位与后端路由不变；同配置构建的 JS 产物共减少 168 字节（4464859 → 4464691）。
- **内嵌前端构建**：`build.rs` 现在传播 npm、复制、枚举与读取失败，在本次 `OUT_DIR` 的暂存目录验证后可发布完整资源集，清单稳定排序且路径只转义一次；损坏符号链接与目录循环明确失败，`MINK_SERVER_ALLOW_EMPTY_WEB=1` 只生成确定的空清单而不读取历史 dist。`rerun-if-changed` 补齐 `vite.config.ts`、`package-lock.json` 与 `tsconfig.json`。新增 `scripts/test_web_embed.py`、`tests/embedded_web.rs` 与 `scripts/verify-embedded-web.py`，CI 用字节包含检查替代单纯二进制大小断言。
- **server 资源读取错误分类**：`/plan`、`/todo`、`/goal`（磁盘回退）、`/artifacts` 与 artifact 正文不再把权限拒绝、无效 UTF-8、目录误当文件等读盘失败当作“没有资源”。只有 `NotFound` 返回缺失表示，其余返回 500 并命名资源；artifact 超限仍为 413，坏索引行的既有容错不变。
- **Goal 预算三态**：`POST /api/sessions/{id}/goal/budget` 的 `soft_token_limit` 现在区分省略（保留）、数字（设置）与显式 `null`（清除）；此前 `null` 与缺失同义，无法清除已有上限。非法值、旧 revision、不匹配 goal_id 与已完成/已取消目标仍拒绝且不改变快照。
- **Web 移动阅读栏**：隐藏条件收敛为一个共享谓词。宽屏不隐藏；运行中轮次、输入焦点（含输入卡内菜单/附件控件）、草稿附件、待处理或失败回执、在途提交、打开失败与连接中断/恢复都会阻止隐藏，解除锁定后不自动隐藏；菜单处理的键盘事件不计作阅读手势。
- **Web 附件消费**：提交成功只消费该次提交在发起时捕获的附件集合；等待回执期间新增或仍在上传的图片保留给下一条消息，失败提交保留全部内容，用户主动移除的条目不复活。
- **Python SDK 终态**：`run()` / `raw_stream()` 不再用进程退出码 0 合成 `status="ok"`。缺少 `final`、`final.status` 缺失/非法、或 `ok` 伴随非零退出都写入 `status="failed"` 与受限诊断；已收到的 `text`/`thinking`/工具事件仍保留，合法 `failed`/`interrupted` 不被退出码 0 升级。新增 `scripts/test_sdk_protocol.py` 并纳入 CI。
- **配置与 server 边界**：CLI/server 共用 core `.minkrc` schema 和严格解析；已有配置读取/解析失败时 fail closed。server 默认监听地址为 `127.0.0.1`。
- **新对话首发**：服务端会话先打开再上传图片；已成功上传的图片逐张保存为会话草稿，部分上传失败可恢复；迟到的首次发送回执不能切换当前导航或清除后来编辑的 compose 草稿，输入确认受理后只清掉该输入消耗的图片。
- **Python WASI 沙箱**：多个 `package_dirs` 现在分别挂载并全部加入 `PYTHONPATH`，避免后续目录被首个挂载遮蔽；增加无需外部 CPython wasm 文件的 WASI 启动回归。
- **Web 设计层维护方式**：设计层源码作为 mink 维护的 vendored 代码保留（MIT 署名保留），后续独立演进。

## v0.8.0 (2026-10-27)

本版提高长任务默认额度并重构请求投影，完善子代理身份、生命周期与展示，同时修复 Web 工作台、Goal、压缩与工具边界问题。自定义 LLM backend 存在破坏性 API 变更。

### 破坏性变更

- **LLM backend API**：`LlmRequest.messages`/`tools` 改为 `Arc<Vec<Value>>`、`system_prompt` 改为 `Arc<str>`，`LlmCacheProjection` 同样使用 `Arc` 大字段；自定义 backend 只读访问，attempt 克隆不再复制正文。`LlmBackend` 新增默认 `supports_prebuilt_body()`、`build_body(...)` 与 `stream_prepared(...)`：只有声明支持的 backend 才会调用 `build_body`，未实现时继续走 `stream()`；默认 `stream_prepared` 收到 body 会明确报错，避免 `build_body` 与发送端不配套。

### 性能

- **Web 快照/传输**：`session_snapshot` 的 conversation 改为“最近 4 个完整用户轮次 + 256 KiB 上限”，超限时丢更早整轮并返回 `has_older`；历史按钮按 20 轮/512 KiB 分批。打开长会话时只序列化保留尾部计算 `row_bytes`，`from_seq` 前向页保持请求起点而不是偷偷退化成最新子集。Goal 的 SSE 与快照只传 bar 所需摘要（`iterations_count`、最新 review/continuation 与 `review_candidate`），完整契约走 `GET /goal?full=true`；goal 动作响应同样摘要化。快照在锁内只复制字段并建立订阅，JSON 序列化移到锁外。REST/静态资源启用 gzip/brotli，SSE 保持不压缩。
- **请求投影**：每个**最终请求**只构建一次 `RequestProjection`（图片单次消费投影、一次 OpenAI 转换、一次 token 估算与 fingerprint）；压缩提交或活跃历史变化后重建（无压缩轮 1 次，压缩轮 2 次以上）。auto/preflight/overflow、压缩候选验收与发送共享该投影；无图片轮复用同一转换结果构建 body，有图片轮只 materialize 并二次转换一次。cache projection 的消息哈希从 backend 返回的 provider 可见前缀计算，保证自定义缓存投影仍能参与对齐。`tool_loop_20/50` mock 基准确认总耗时分别下降约 18.8%/20.7%，结构性计数从约 8 次 messages 深拷贝/10 次全量序列化降到约 3 次 messages 序列化（估算、body、cache 哈希）+ 2 次 tools 序列化 + 1 次转换；`request_build_800k` 覆盖约 800K token 活跃历史的单轮准备。记录见 `docs/development/benchmarks/request-projection-2026-10-19.md`。
- **工具配对扫描**：`strip_orphaned_tool_calls` 从 `Vec` 线性查找改为 `HashSet`，每次转换由 O(t²) 降为 O(t)。

### 变更

- **Web 工作台**：项目内新建直接进入 composing 视图，首次发送才用稳定 `draft_id` 创建会话并由首条输入生成标题；新增仅选目录的「新建项目」，无名称创建不再复用 `unnamed`，支持 `untitled` 回填。composing 视图复用会话宽度轴居中，项目信息收为胶囊，提示与取消居中排在输入卡下方。首条 `request_id` 随 compose 草稿持久化，刷新后复用同一次提交；暂存附件限制单图与总请求字节；`first_prompt` 创建时限制 128 KiB，列表摘要截到 512 字节。断线时 header 提供连接状态按钮，可重新 `/open` 并按权威快照重载，不依赖浏览器刷新；会话关闭/网络离线有独立文案。
- **子代理**：新增 `sub_agent_max_depth`（默认 1，0 禁用，最大 3）与 `SubAgent.model` 参数；父会话 `sub_agent` 事件与子会话 `session.json` 记录 label/mode/depth/origin/stop_reason，目录折叠为派生视图，TUI replay/SSE 可显示状态与 label。
- **子代理结果**：模型可见结果改为最后一条非空 assistant 的全部 text 块，默认不再注入 thinking；失败/超时使用 <=4096 字节的有界 `diagnostic`，并写入 `_mink.sub_agent` 结构化元数据；pending 取消结果同样带身份字段，未测量时标 `usage_known/elapsed_known=false`。
- **子代理展示**：父 `SubAgentOutput` 对 thinking/text 做头尾有界，完整内容仍保留在子会话；fork clone 的目录所有权收敛为 clone 成功即交给外层 guard，取消/提交窗口不会返回 Ok 后删除目录。
- **子代理生命周期**：`sub_agent_timeout_secs` 改为“获得并发名额后”起算并覆盖 setup+run；删除批次 deadline，批内第 9 个起排队而非拒绝；fork 克隆按目录项检查取消；setup 超时/取消由清理 guard 删除部分 child home；状态按 `launched(queued)→running→终态` 记录。
- **子代理提示词**：子角色新增固定委派 scope 声明，到达深度上限时显式提示不可继续委派。
- **子代理配置**：`sub_agent_max_depth` 统一为 0..=3、`sub_agent_timeout` 统一为 >0，core/CLI/server/SDK/Python 一致拒绝越界；`elapsed_ms` 与事件 `duration_ms` 明确为 setup+run，不含排队；catalog 定位为公开 Reader API-only。
- **长任务默认额度**：默认 `max_turns` 40→200，子代理 `sub_agent_timeout` 300→1800 秒（30 分钟）；Python SDK `timeout_secs` 600→7200 秒、server turn 超时（`MINK_SERVER_TURN_TIMEOUT`）1200→7200 秒（2 小时）；单次工具超时与上限（`tool_timeout`/`tool_timeout_max`）600→7200 秒、provider HTTP 总超时 600→7200 秒、Linux sandbox `timeout_secs` 600→7200 秒。

### 修复

- **Web**：宽屏点击正文不再误触手机阅读态；主区内容宽度随中间列发布，宽表在列内按需横向滚动；实时 `tool_result` 去除未使用的 `content_preview`，子代理输出实时帧有界。首条发送在会话创建后失败时，错误显示在会话内而不是只在可能关闭的侧栏；连接状态等权威 snapshot 到达才算 connected，首次打开不再闪“已恢复”。SSE 断线自动退避重连，重连快照即权威对账，断开期间不再伪造 `running=false`；未决提交正文在返回会话后恢复；附件不再按会话对象身份重置；回执只在投影已有输入且发起视图 epoch/runtime generation 仍当前时落地；`/artifact` 命令打开指定产物；token 统计缺失时诊断页显示未知。
- **server**：新增 `--host <IP>` 启动项（CLI > `MINK_SERVER_HOST` > `[server] host` > `0.0.0.0`）；端口仍由 `MINK_SERVER_PORT`/TOML 决定，不新增端口参数；未知参数在绑定前拒绝，IPv6 在启动日志中按 `[::1]:8765` 显示。首条文本的标题回填改由 Registry 在会话操作锁内完成，图片-only 输入不再写占位 `first_prompt`，迟到的回填不会复活已删除会话；工作目录校验移入 blocking pool。
- **终端**：REPL 续聊重放、`render_info` 与 TUI 工具卡头的 `tool_name`/`tool_summary` 统一走控制序列清洗；TUI 完整转发 `ToolCallDisplay.input` 并保留结构化参数。
- **压缩/输入**：InputInbox 写入的 `_mink` 用户消息重新计入“真实 user”与 `last_real_user_text`，TUI/Web 不再丢失用户切点守卫；应急 checkpoint 显式携带启动边界修复丢掉的消息；`Read` memo 命中要求 hashline 快照仍存在。
- **工具**：scavenge 裸 JSON 只接受当前 surface 内的工具名（普通 JSON 示例不再变成调用）；空 edits、空/坏 patch、未知 tag 等 decode 后模型输入错误统一计为 `ModelFormat`；VFS `Read` 在调用后端前规范化并拒绝 `..` 逃逸。
- **Goal**：详情 tab 只在同 id/revision 合并 live 摘要；revision/id 变化时先替换为摘要并强制重拉 `full=true`，避免旧 `iterations`/`review_report` 与新 review 混用；流摘要保留 `review_candidate`，候选验收匹配不再退回“待审核”。已取消/已完成目标载入时清除遗留 `verifying`（paused/blocked/budget_exhausted/failed 保留以供 resume 重审）；普通用户 turn 的压缩不再因无关 Goal 的 review 期限报 `goal review budget exhausted` 而整体失败。宿主租约在 `Running/Stopping/!enabled/closed` 拒绝路径返回错误并走 fault，不再静默丢弃；验收期间合法预算调整以新 revision 重试一次；inconclusive 审核不再直接终结目标；blocker 证据缺失时点名无效引用；`GoalBudget` 新增 `blocker_rounds`，`blocked_rounds` 与快照的连续阻断计数一致。
- **LLM**：SSE 单行缓冲设上限并在超限时按协议损坏处理；`arguments:null` 不再执行成 `{}`；同一 attempt 的重复 usage 帧只结算一笔；包装过的 `LlmRequestFailure` 保留聚合 `attempt_count`。
- **CLI/TUI**：`--tui` 与 `--print`/`--agent-jsonl` 在启动前互斥；状态栏目标标记按显示宽度命中；移除依赖不存在 `Diff` 工具的 EditLoop 死条件；强制关闭的会话由 reaper 回收。

### 测试

- **Web**：新增新对话 draft id/首条输入建会话、composing 草案与暂存附件、会话关闭后的手动重连、宽表列内滚动 fixture、Goal 摘要预算、snapshot 双限制与历史分页上限的单元/e2e 覆盖；补首条提交 request_id 持久化、总数附件上限、会话创建后失败提示、Goal revision 重拉、snapshot 前连接态与首次打开不误报恢复的回归。
- 服务端 goal e2e 新增“审核进行中调整预算”场景，断言合法 revision 变更不会把 run 打成 `Faulted`；TUI PTY lane 增加 no-TTY 有界检查与 OSC52/窗口标题序列断言；补充 Inconclusive 审核结论、blocker 证据缺失、SSE 关闭、真实 offline/online 与在途提交恢复的回归用例。
- 请求投影新增 `RequestProjection` 预算/图片单次消费一致性测试（fresh image 与 legacy estimate 逐值相同）、无压缩轮与压缩轮构建次数测试、请求 Arc 指针共享测试、预构建 body 与普通构建字节一致测试（含 image_url 块）、自定义 `cache_projection` 哈希对齐测试，以及 `tool_loop_20/50` benchmark；`bench-check` 目录用例数同步为 28。

## v0.7.0 (2026-10-16)

本版首次发布 React Web 工作台、跨轮目标与终端 goal 卡片，并移除上一代 Vue 前端。

### Web 工作台（新的默认前端）

服务器默认服务 `apps/web`（React 18 + Vite）：`crates/mink-server` 的 build.rs 构建其产物并按字节嵌入二进制（字体等非 UTF-8 资源照常服务）；开发时仍可用 `MINK_SERVER_DEV_WEB=<dir>/dist` 从磁盘服务做前端热迭代。设计层与原子组件按固定快照拷入（来源与许可清单见 `apps/web/THIRD_PARTY_NOTICES.md`）。

- **能力**：会话目录与筛选/搜索（四种范围、切换保留关键词、新建/删除）、历史与 `before_seq` 分页（翻页保持阅读位置）、`/conversation` + SSE 实时投影、composer（发送/停止/运行中引导/附件与图片/斜杠命令/模型位）、工具卡家族（终端/文件/差异/搜索/待办/计划/委派/报告）与逐轮「已编辑 N 个文件」摘要、消息 chrome（复制与该轮用量）、目标条与目标边界卡、详情面板五页签（任务/目标/文件/输出/诊断，诊断与 TUI `StatsSnapshot` 同口径）、轮次选择器与「返回最新内容」、设置与偏好、窄屏阅读 chrome（仅外层明确滚动触发，运行中/待处理强制可见，隐藏不 close/interrupt）。
- **会话级正确性**：投影、草稿、附件与在途提交按完整会话身份维护；发送、停止、引导、详情加载、历史分页与命令副作用只在发起它们的会话与 runtime generation 仍是当前时落地；历史以投影 `messages` 为唯一已提交集合按 `seq` 合并去重排序；提交以稳定 request ID 幂等对账（答复丢失先查回执或以同一 ID 重试），模型读取/切换与目标详情的 REST seed 按单调 request revision 定新旧。
- **控制面细节**：模型位是可点击菜单（清单来自运行时解析器，切换以运行时接受的 label 为准）；「+」打开命令面板（添加图片与全部命令，选中只写入草稿）；图标控件带 Tooltip；打开失败的错误行可重试；新建任务接受任意 server 可达工作目录；斜杠命令与终端共用 `slash_commands.json` 契约并保留草稿。
- **验证车道**：vitest + typecheck + build；Playwright 分 `fixtures`（设计核对页 + 整页视觉基线）与 `live`（隔离 home + 确定性 provider + 真实 `mink-server`；端口冲突直接失败而不是误连旧服务）。

### 跨轮目标

- **形成与确认**：CLI/Web 先只读形成分层契约草案（目标/范围/约束/子目标/验收项/建议动作），再按确切 revision 确认启动；新增 `GoalRead`、`GoalDraft`，不存在模型自报完成的默认 `GoalReport` 工具。
- **独立审核**：正常执行轮结束后由继承上下文的只读子代理逐项核对，报告为描述性文本；宿主在主会话的候选绑定轮调用 `GoalReview` 提交 continue/complete/blocked，runtime 绑定候选、报告与证据版本，模型不能自行宣告完成。明确的部分完成可轻量续跑，完成声明或不明确结论必须核对证据；连续三轮相同剩余要求升级为完整检查。
- **控制与恢复**：容量账本覆盖普通输入、恢复输入与目标驱动，宿主租约随目标 run 转移；失败即停止自动调度并可显式重试；暂停/取消、关闭与故障收敛到稳定状态；恢复保留预算、期限与未知副作用对账，完成依据区分独立审核、配置的检查器与人工批准。
- **前缀缓存**：每轮变化的目标状态只走尾部 `<current-goal>` round prompt 与压缩后挂载的低频稳定契约 checkpoint，跨轮请求互为严格前缀扩展（`tests/goal_prefix_cache.rs` 钉住），目标全程 system/tools 与 `prefix_snapshot` 保持一条。

### 终端（CLI / TUI）

- goal 边界行（`_mink.goal_message` 的 draft/start/continuation）在实时与恢复两条路径渲染为同一张结构化卡片，恢复期渲染 `Goal <id> ended (revision N)` 事实行；`<current-goal>`、`<compacted-summary>`、`<current-todos>`、plan 迁移与审核提示等运行时内部行按结构化键分类为卡片或隐藏，不再作为用户正文回显。
- 卡片交互：点击或 `Ctrl+G` 打开与状态栏标记、`/goals` 相同的目标详情视图，`Ctrl+O` 折叠最新卡片；Inline 只输出自动折叠后的稳定形态，不出现可展开标识。
- `goal_updated` 归为显式生命周期事件；恢复会话在历史载入后接管 `goal.json` 镜像（重启后目标标记不再缺失）。
- `/goal` 拼写守卫覆盖 `confirm`/`refine` 与带参数误拼（`/goal confrim g12` 不再创建以误拼为目标正文的目标）；状态栏 `goal:<状态> <剩余>/<上限>` 与只读详情、全部子命令与 help 与实现对齐。

### 子代理与提示层

子代理始终使用父 session 下的隔离 home、独立租约与独立 read memo；fork 在 runtime 初始化前做目录级克隆并重置身份与遥测。模型可见的 `<environment>` 块改为镜像父会话的 `home`（实际资源与会话路径仍隔离），fork 的请求头因此在 `<tool-inventory>` 之前与父会话逐字节一致，不再因为各自带会话 ID 的子目录路径在前约 1.3k 字符处切断 provider 前缀缓存。LLM 有界恢复、事件日志与会话读取的接线一并收敛。

### 技能与资源

skill frontmatter 支持 `>`/`|` 块标量与 `name`（合法时优先于目录名），未闭合 header 视为不存在；模型可见索引保持有损（去控制字符、尖括号转义、单行折叠、1,536 字符截断，超预算先丢描述再丢技能名），`skill://list/all` 与终端保留完整描述。

### 服务端与协议

- 服务端默认服务工作台产物；`/api/sessions/{id}/goal`、`POST /goal`（创建并启动驱动）与 `POST /goal/{action}`（pause/resume/cancel/clear/budget/approve/reconcile，按 `revision` compare-and-set）一律经 `AgentRuntimeHandle` 落到 core；SSE 新增 `goal_updated` 并与回合事件共用 `stream_sequence` 排序；hidden 目标在 REST、SSE、会话快照/详情与落盘回退路径统一归一为 null。
- 单一容量账本（`max_running`）覆盖所有新 turn 与目标驱动，包含宿主租约转移与关闭后恢复；会话标签取自首个 prompt。

### 工程、验证与发布

- 移除上一代 Vue 工作台及其 npm 工程、单测与 e2e；CI、文档组装与发布脚本改用唯一的 `apps/web`，版本一致性检查不再校验 Vue 包。
- 最低 Rust 版本提升到 1.99，CI 覆盖 workspace/all-features、精简 runtime/SDK、feature matrix、Linux 沙箱与真实 PTY/TUI 车道。
- 测试稳定性与可复现性：临时目录按进程序号唯一化、Linux 触摸手势 E2E 显式发送可信触摸序列、截图写入测试产物目录（支持 `--output` 与 `CARGO_TARGET_DIR`）。
- `docs/`、`AGENTS.md` 与官网按实现同步（含消息类型 × TUI 呈现矩阵与实测记录、Web 维护说明与发布校验命令）。

## v0.6.7 (2026-10-05)

### 兼容性与发布修复

- 最低 Rust 1.99：事件进度预算使用 `try_update`，TUI 高度索引使用 `isolate_lowest_one`；各 crate 明确继承 MSRV，CI 检查最低版本、完整 feature 与精简 SDK。
- 锁文件将 Wasmtime/WASI 间接依赖的已撤回 `chacha20 0.10.1` 更新为兼容且未撤回的 `0.10.2`。
- 修复 server 首个配置路径被丢弃，未知选项、多余参数和非法文件明确失败；恢复旧引导启动新 turn 时遵守全局并发上限，保留当前 turn 引导与请求幂等性，并增加实际进程/API 回归。
- crates.io 发布仅在 registry 明确确认相同且未撤回版本已存在时跳过；认证、网络、响应异常与 cargo 失败阻止后续发布。新增跨渠道版本/tag 检查，发布依赖文档、最低版本与 Web E2E 验证；wheel 安装后检查内置二进制和隔离 provider 下的会话复用。
- 修正文档中的响应接受/截断恢复、Edit 参数、进度预算和按策略 replan/handover 契约；工具 JSON 示例使用 runtime 导出的 schema 校验。Python 文档明确当前 wheel 平台与源码构建验证范围。

### 文档与官网

- 按入门、指南、集成、参考与机制重组中文文档；配置、工具、协议及用量集中维护，修正 overflow 恢复、压缩软额度与工具参数纠错的旧说明。旧文档路径移除，维护记录仅留仓库。
- 官网文档使用统一清单、分组导航、前后篇与手机导航/本文目录；按源路径解析跨页链接与图片，复制保留代码原字节，旧地址显示总览入口。
- 文档校验与 Pages 发布共用白名单组装命令，产物为 `target/docs-site`，不发布 development 和实验材料。

- 修正官网终端回放的底栏与对齐：按真实 TUI 顺序展示模型、目录、Token/缓存/上下文及工作状态，按可用宽度逐项裁剪；正文、输入框标题和底栏共用字号与行高，补齐事件日志可追溯的中间统计与信念字段，未知值显示 —，最终总量严格核对；外层装饰框四边等距包裹终端。

- 重组官网内容：以轻量可嵌入 runtime、长任务上下文、可靠编辑为三条主线，配机制示意与 CLI/Python/Rust/Server 接入方式。新增实际运行的 .env 解析修复案例，展示中途引导、失败测试与 6 项测试通过，支持跳到引导片段和查看验证记录；导出保留真实工具状态，仅结束帧读取最终统计。保留手机/键盘适配、文档链接恢复、复制反馈与本地解析/高亮资源。

- 修复 macOS TUI 通知点击打开脚本编辑器：Ghostty/iTerm2/WezTerm 使用单条终端原生通知，去掉 AppleScript 通知回退；其他已识别终端的 `terminal-notifier` 通知增加点击激活终端动作。

- 修复 TUI 输入回执：撤回/续发已有输入保留未发送草稿和图片，编辑文本保留新图片，失败管理操作不生成虚假的失败提交；分片代码围栏完整换行后才关闭增量布局缓存。

- 优化 Full/Inline TUI：事件驱动调度、后台 I/O 与 Inbox 订阅、视口高度索引和详情布局缓存；修复阅读跳底与 Markdown 围栏提前提交，Inline 分批提交并释放正文。新增 grapheme 编辑、撤销/重做及帮助/状态/输入/详情面板，保留迟到回执后的新草稿与完整工具状态。

- 左侧筛选新增全部、项目名称、会话名称、项目路径四种范围，切换保留关键词，支持一键清空；桌面与手机布局保持紧凑。

- 新增明确的首页导航，根地址默认首页；选中会话更新地址、刷新直接恢复并显示加载状态，避免首页闪现。返回首页不停止后台任务，启动期间的主动选择优先。

- 将左侧常驻设置收进顶栏菜单的“设置”面板，保留外观、过程、换行、布局与快捷键；支持手机、键盘关闭和焦点恢复。

- 手机新增按需阅读模式：上滑隐藏顶栏和输入卡片，下滑、轻点正文或恢复按钮重新显示；保留草稿、焦点恢复、阅读锚点和运行中停止入口，附件、待处理/失败输入及恢复状态保持可见，内层滚动和流式更新不触发隐藏。

- 限制 Web 内容为实际可用列宽，默认折行长代码、工具结果、文件预览和宽表格；轮次菜单及导航新增持久的“自动换行”选项，关闭后仅内容块内部横向滚动，原始文本不变。

- 优化手机轮次选择：右下角弹层改为限高纵向列表，长标题省略，菜单内滚动并支持方向键/Home/End，避免横铺和遮挡大面积对话。

- 修复 Web 工具卡片：命令/脚本、写入内容、子任务和参数字段正常展示，Replace 编辑呈现旧/新文本；Plan/Todo 使用结构化正文与状态，修复普通/子代理结果丢失及 PythonSandbox 视图，原始 JSON 留在手动展开入口，保留 Artifact 和旧记录兼容。

- 修复 Web 对话与文件路径复制：Clipboard API 缺失或拒绝时使用选区兼容复制，恢复输入光标与文本选区；真实成功后才提示，浏览器禁止复制时显示明确错误。

- 补齐 Web 诊断与 TUI 状态栏：轮次、模型请求、完整 Token/缓存分区、上下文占比、信念、Plan/Todo、工作状态/等待时间；缓存创建不再算命中，可靠 activity 随 SSE 快照恢复，刷新保留运行状态和统计。

- 重整 Web 输入区：输入、图片和发送/停止合成单一容器，轮次跳转改为悬浮菜单；取消手机按钮统一放大，引入 Reka UI 菜单/提示与 Lucide 图标，修复缩至窄屏时导航遮挡输入及菜单 Esc 关闭外层抽屉。

- 打磨 Web 工作台交互：统一可关闭的会话菜单与异步操作反馈；手机点击目标、抽屉关闭/焦点恢复、可视窗口高度和草稿自动增高；文件目录返回与加载/空状态。停止及编辑的迟到回执不会覆盖权威终态或已应用输入。

- Full/Inline TUI 支持运行中 Enter 提交安全边界引导，与 Web 共用持久 Inbox；输入框显示接收状态，正式追加后才回显。停止或重启保留未应用输入，`/inputs` 查看、`/resume ID` 明确续发、`/withdraw ID` 撤回；失败保留草稿与图片，权威 Final 决定结束和通知。

- 修复 Web 会话目录收集：扫描入口统一排除普通及恢复子代理，覆盖旧目录缺失、损坏或继承元数据的情况；用户会话的 alias 不参与过滤。

### 修复：macOS 沙箱符号链接路径

- macOS sandbox profile 的写白名单同时包含字面路径与可解析真实路径，避免 TMPDIR `/var/folders/...`、`/tmp` 等符号链接路径在 sandbox-exec 下被 `EPERM` 拒绝；覆盖声明目录、临时目录与会话存储，并增加单元测试。

### 新增：运行时性能基准套件

- `cargo bench -p mink-core --bench runtime_bench`（`--quick` / `--list` / `--case` / `--reps` / `--json`）：mock LLM backend 下覆盖 process_start、runtime_start、session_create、idle_1/100/1000、mock_turn_no_tool/1_tool、sse_1k/10k、replay_1k/10k/100k、turns_500/2000、compact_10/100、concurrent_32/64/128、subagent_fanout_2/4/8、sandbox_start。
- `./scripts/bench-runtime.sh`（`make bench` / `make bench-quick`）：记录机器、OS、commit（dirty 标注）、rustc/cargo 版本与 RSS 口径，报告留存 `target/bench/*.json|txt`（P50/P95/min/max/mean 与内存/线程/吞吐 extra）。
- `make bench-check` 验证 mock 工作负载和失败报告，不设置机器相关的性能阈值。报告 v2 保留失败/跳过并在失败时返回非零；mock 同步填充工具 fields，核对真实子代理请求，修正旧扇出用例只完成父轮次的假成功。
- 运行时和 TUI 的日期结果分别存入 `docs/development/benchmarks/`，方法与索引见 `docs/development/performance.md`。保留历史 dirty 标记、失败/中断记录、脱敏 JSON/日志及 SHA-256，维护材料不进入官网发布产物。

### 新增：以会话为中心的 Web 开发工作台

- 项目会话导航、用户轮次与紧凑过程组、统一任务/文件/输出/诊断详情；浅色/深色、过程偏好、手机布局与按会话保留的草稿、附件、展开和阅读位置。
- 持久 InputInbox、幂等回执、revision 编辑/撤回、运行中安全边界引导和用户明确续发；取消与终态竞争不自动将引导变成下一轮，故障恢复不重复历史。
- 可运行中恢复的 generation / watermark SSE snapshot，可靠正式消息提交事件与稳定消息/block 身份，保留内部用户与结构化工具元数据。旧 `/turn`、旧 SSE 和 CLI 保持兼容。
- 图片选择/粘贴/拖放、能力/格式/解码/大小/尺寸校验、内容寻址上传与 session 限定预览；CLI/TUI/Web 共享 core 存储，图片仍通过 Read 捕获。
- 新增安全边界、CAS/故障恢复、历史身份与组件状态测试，真实 server + 本地模拟模型的浏览器验收覆盖响应式、引导、续发、图片和阅读锚点。


## v0.6.6 (2026-10-02)

### 修复：mink-server 的 `.minkrc` 复刻同步与既有会话复用

- **多模态配置补齐**：server 侧的 `.minkrc` 复刻（`session/agent_config.rs`）缺少 `[provider] image_input` / `vision_models` 与 `[provider.image]`，而 `deny_unknown_fields` 使整份用户/项目配置被拒绝并静默回退默认值——模型别名、api_key、超时、context 等随之中断。现按 CLI 同源语义补齐解析、层级合并（`[provider.image]` 逐字段、`image_input`/`vision_models` 整值覆盖）与 `AgentOptions` 映射（`with_image_input` / `with_image_limits` / `with_vision_models`）。
- **修复后果**：TUI/CLI 创建的视觉会话（冻结 `open_ai_chat_image_url` 能力快照）此前被 server 以 `model ... is incompatible with this session's frozen image capability` 拒绝打开（open 接口 500）；server 新建的会话也错误地冻结为文本能力。修复后两端解析出同一能力指纹（实测 `8b9a2fd7…`），会话可跨前端互相打开。
- **环境层对齐**：server 新增 `MINK_IMAGE_INPUT` / `MINK_VISION_MODELS` 覆盖（非法值告警忽略）。
- **防回归**：新增跨 crate schema 对齐测试（`crates/mink-server/tests/config_parity.rs`，解析两份源码的 config-file 结构体字段名集合，缺字段即失败）与 image 配置的解析/非法值容忍/层级合并/环境覆盖/「新建会话冻结能力」行为测试。

### 新增：摘要不可用时的确定性应急 checkpoint（压缩失败不再终止本轮）

- **两级机制**：正常路径仍是 LLM 摘要（含缓存对齐/降噪）；当请求已经超出输入预算、而摘要侧不可用（摘要输入装不下、调用超时/重试耗尽、输出不合格、候选发布前验收不通过）时，改由**不调用 LLM 的确定性应急 checkpoint** 接管：有损摘录（固定标记 → 当前用户请求摘录 → 上一份摘要片段 → 最近已完成工具交换的结构化事实），`active_start` 推进到历史末尾，`conversation.jsonl` 只追加不重写，权威 plan/todo 不被改写。
- **摘录格式与收缩**：按 UTF-8 字节预算保留首尾（地板 160B、单个省略标记，标记计入额度）；收缩始终从原文重建，结果不短于输入即停止（不原样返回、不自旋）；`artifact://` 引用只列历史中真实出现且仍存在于索引的 id（上限 8 条）。
- **候选与真实请求同一投影**：新增 `estimate_candidate_tokens`（预演 TodoSync → `project_full_request` → 主请求形状估算），候选验收/应急循环/`projection_over_budget` 共用；摘要 + 动态 checkpoint + 保留尾部必须过 `estimate_openai_context_tokens` 才算提交；已消费图片不重复计费；TodoSync 预演的历史 revision 领先或元数据损坏时 fail closed。
- **取消与协议完整性**：入口、拿锁后、每次收缩前、提交前都检查 `cancel` 与 `interrupt`（统一映射 `TurnDecision::Interrupted`）；活跃窗口存在未完成的 tool call/result 交换时以 `incomplete tool exchange` 拒绝提交，协议损坏不被摘录掩盖。
- **错误分类**：摘要侧失败在来源处定型为 `SummaryUnavailable`（可转应急）与 `CompactionInterrupted`（映射为 `TurnDecision::Interrupted`，不再报成 failed）；取消、持久化 fault、正式历史协议损坏仍原样传播（不允许 `Err(_) => emergency`）。auto 提前压缩失败时，若原请求仍在预算内则照常发送并记录诊断。
- **观测**：`compact` 事件新增 `_mode=summary|emergency` 与 `_emergency_reason=<分类>`；应急提交使用 `trigger=emergency` 并向操作者输出一行提示；应急 checkpoint 单独计数并出现在「本输入 committed」诊断中；「最小工作空间不可用」由失败原因驱动；摘要不可用提示改为稳定原因码（`retry_exhausted`/`timeout`/`budget`/`invalid_output`/`upstream`/`unavailable`）。`<compacted-summary>` 包装文案改为中性（可能是摘要或摘录），标签不变。
- 长跑验收：摘要 backend 持续失败 + 有限窗口下多轮工具调用仍以 `Stop` 结束，无压缩类 `turn_error`，每个工具调用只执行一次（见 `summary_outage_endurance_keeps_the_turn_alive`）。

### 变更：同一用户输入可重复压缩（含 provider overflow 与最后手段切点）

- `TurnCompactor` 的 `compacted_this_turn` 布尔互锁改为计数（`compactions_this_turn`）：auto / preflight / overflow 不再按「每个用户输入一次」封顶；每次压缩必须严格降低请求估算（不降即停，避免在同一投影上重复摘要），并在发布前过净收益门控（auto 要求 ≥10% 净下降，强制路径要求严格下降），否则不提交；无安全切点 / 收益不足时仍以 fail-closed 拒绝发送超预算请求。
- 最小收益检查分档：auto 保持「节省 < 10% 跳过」；preflight / overflow 在请求已经超预算时只要真能省（`saved > 0`）就压，避免「需要的削减量小于阈值」变成无法恢复的必然失败。
- `prepare_request` 改为「压到装得下为止」：估算超硬闸门时反复强制 preflight，每轮重新投影与重估；错误消息带上本轮已提交压缩次数、强制尝试次数与最后一次跳过原因，便于嵌入侧区分「预算用尽请续跑」与真故障。
- **provider overflow 恢复**：只在无可见输出时触发；收缩次数不设硬上限（每次必须严格缩小，否则报错或转应急），额度按逻辑请求重置，不再是终身 3 次；以真实收缩为准——重新投影后请求没有严格变小（含摘要成功但变大）就转应急 checkpoint。
- **最后手段切点 `_cut=degraded`**：请求已经超出输入预算而严格切点搜索返回 0（热尾部目标吞掉整个窗口，或窗口只剩最近两个用户轮次），或严格切点存在但保留最近两条真实 user 的候选装不进预算时，退化为「折到最新安全边界之前」（当前请求仅以摘要文本保留），不再直接 fail-closed；未超预算的 auto/manual 路径不启用。严格可行性预判（`strict_fits`）复用真实候选前缀（含 active-plan checkpoint）与摘要消息包装，并为最小可用摘要正文预留空间。
- **round 绝对期限**：stream 重试、overflow 收缩与其摘要请求共享同一 `request_timeout_secs` 期限，重进 stream 不重置总期限；期限到期后的摘要失败定型为 `CompactionDeadlineExpired`（主请求终态 timeout），超时后不再发布新的有损 checkpoint；取消优先于期限。
- `compact` 事件 `result` 串追加 `_compactions_this_turn=<n>`（本轮第几次压缩，1-based；`manual` 等输入外调用不带该字段）。

### 新增：provider HTTP 总超时可配置（长流式生成不再被固定 600s 砍断）

- `[provider] http_timeout_secs`（Rust `ProviderOptions::http_timeout_secs` / `AgentOptions::with_provider_http_timeout_secs`、CLI/server `.minkrc`、JSONL `options.provider.http_timeout_secs`、Python `SandboxConfig.provider_http_timeout_secs`）：单次物理请求（含流式响应体读取）的总超时，默认 **600 秒**（与修复前一致），`0` = 不设总超时，由 `llm_first_event_timeout` / `llm_idle_timeout` 兜底。
- 修复前该值硬编码在 HTTP 客户端（`connect30s` + `total600s`）且无法配置：长文档生成/长思考的单次请求超过 600s 会被传输层中断并判为可重试，重试后仍会再次超时，最终以 `request_timeout: … error decoding response body … operation timed out` 结束该 turn（耗时呈 600s 整数倍）。现可用配置放宽或关闭；`with_http_timeout_secs` 会丢弃已缓存 client，改值在客户端用过一次后同样生效。
- 与 `[recovery] request_timeout_secs` 的关系：后者是「整个逻辑请求（含全部重试与退避）的总期限」，属于恢复策略；前者是传输层单次请求上限，不属于 `llm_recovery`。两者都设时，谁先到谁生效。

### 优化：软额度、动态摘要预算与有损派生展示

- **摘要输出动态 cap**：`S_call = min(context_compact_max_output_tokens, 窗口 − 本次输入)`，每次 attempt（含纠错诊断追加之后）重新估算；低于最小实用输出（`MIN_PRACTICAL_SUMMARY_TOKENS`）时直接转确定性应急，不再因「固定上限装不下」而放弃本可发出的摘要请求。
- **配置软额度**：`validate_runtime_limits` 不再拒绝 `context_compact_tail_tokens ≥ 主请求输入预算`、`context_compact_max_output_tokens ≥ 窗口` 与 `S + T + O > 窗口` 的组合——它们是目标值，运行时按剩余空间收紧（切点目标取 `min(配置 tail, 可用空间)`，扣除固定前缀、派生展示与摘要空间；cache-aligned 路径同样改用动态输出 cap）；硬约束只有 `reserve < 窗口`。
- **manual 与 turn 共用请求上下文**：手动压缩无条件经 `PrefixManager::ensure()` 取真实 system/tools（含依赖指纹与宿主 `PrefixSource`），传真实投影估算并参与候选发布前验收；摘要不可用且投影本来就超预算时转确定性应急，投影仍能发送时返回带原因的 `Skipped`；失败经命令通道原样返回一次，不再退出 orchestrator actor（不再出现 `channel closed`），闩锁会话入口拒绝（零摘要调用、零状态写入）。
- **plan/todo 派生展示有损**：`<active-plan-checkpoint>` 与 `<todo-sync>` 派生正文按 `输入预算/8` 头尾保留 + 省略标记；权威 `plan.md` / `todos.json` 与 revision、pending/in_progress/completed 计数不被改写，`TodoRead` 仍返回完整内容；候选验收与真实投影共用同一渲染函数，避免「检查短版、发送长版」。
- **有损展示的字节与省略纪律**：展示与摘录按完整块字节计费（信封、ID、计数、省略标记与 4 字节字符都计入）；`head_tail_with_marker` 在完整标记放不下时退回短标记 `…`；Todo 条目额度不足前缀 + 最小正文时整条省略并在父块声明；最小元数据装不下时明确声明不可表示。

### 修复：Linux 沙箱进程树回收与集成测试

- **父进程死亡回收**：`PR_SET_PDEATHSIG` 检查返回值并在注册后复检父身份；bwrap argv 抽成纯函数并有参数测试；新增 Linux 进程树集成测试（父死与直接杀 bwrap 两条路径），CI 强制运行。
- **生产入口端到端**：新增 `runtime::reexec_in_sandbox` 真跑用例（宿主父 shell → 生产 reexec → bwrap → 沙箱内探针 + `sleep` 孙进程）：断言宿主侧 NSpid 嵌套、孙进程挂在沙箱进程下；杀宿主父后 PDEATHSIG + `--die-with-parent` + 命名空间回收整棵树，无残留。
- **测试生命周期与失败路径**：探针挂载可执行文件与库并保留 stderr/退出状态；就绪判定来自沙箱内进程，`wait_for_tree_ready` 每轮先登记再判定、超时出口再发现一次（工作负载未达就绪形态也能独立回收）；进程清理按 PID + starttime 身份复核（避免误杀 PID 重用），`TreeCleanup` 在 Drop 中始终生效，RAII kill/wait 不残留；新增就绪超时用例、「撤掉 `--die-with-parent` 树仍存活」负例与可区分的 panic 注入分级（含串行/并行重复执行）。

### 已知边界

- 活跃窗口里只剩最近两个真实 user 消息、热尾部目标吞掉整个窗口、或严格候选装不进预算时，超预算请求会走 `_cut=degraded` 折到最新安全边界之前（当前请求仅以摘要文本保留，不再保留逐字副本）。仍未找到边界（窗口不足两条消息）时才 fail-closed 结束该轮，调用方应发下一条输入续跑。
- 代价：长输入可能产生多次摘要调用与投影 generation 递增（前缀缓存命中率下降，该 turn 的 provider 压力校准退回本地估算）。

### 兼容性说明

- 事件形状不变，仅 `compact.result` 字符串新增字段；公共 API 不变（`agent` 模块为私有）；`--print` / `--agent-jsonl` 协议不变。
- 行为变化：同一用户输入内可发生多次压缩；错误文案由 `context remains over the request input budget after compaction: ...` 变为 `context remains over the request input budget: ... N compaction(s) committed and M forced attempt(s) in this input (last: ...)`。
- server 配置兼容性：`.minkrc` 的 `[provider] image_input` / `vision_models` / `[provider.image]` 与 `MINK_IMAGE_INPUT` / `MINK_VISION_MODELS` 现被 mink-server 正确解析并映射到 `AgentOptions`（此前因 `.minkrc` 复刻缺字段，整份配置被拒绝并静默回退默认值）；TUI/CLI 与 server 创建的会话恢复互相打开（冻结图像能力指纹一致）。
- 文档同步：`AGENTS.md`（不变式 + 日期）、`docs/concepts/runtime.md`、`docs/concepts/architecture.md`、`docs/start/quickstart.md`、`docs/reference/http-api.md`。

## v0.6.5 (2026-09-26)

### 新增：LLM 有界自愈（格式反馈窗口 + 请求重试）

- 请求级自动重试从内置 backend 内部循环迁到 runtime attempt 循环：一个 round 只构建一次固定请求投影（含图片物化），每次 `stream()` 对应一次物理请求，默认最多 `request_max_retries+1=4` 次实际调用；退避 1s/2s/4s…上限 10s，`Retry-After`（秒数或 HTTP-date）作为最早重试时间且不被退避上限截短；取消、持久化闩锁与可选总期限在每次 attempt 前和退避中生效，最终以 `request_retry_exhausted` / `request_timeout` 如实失败。
- 模型输出格式错误可自行纠正：每个用户 turn 拥有滑动的格式错误窗口（默认窗口 10、最多 3 次），每个完成判定的 round 只记一个槽；坏参数工具调用返回 `ArgumentInvalid` 失败结果供模型重发（不再自动执行词法修复），缺名/缺 ID/重复 ID 的候选批整批丢弃并反馈一次内部诊断，length/max_tokens 候选整体废弃，空正文/未知 stop 不再静默成功；超限以 `format_recovery_exhausted` 结束（不回滚已执行工具）。
- 上游错误类型化（`LlmUpstreamError`：可重试 / 响应协议损坏 / 永久故障，带可选 HTTP status、provider code 与受限诊断）；502/429/首事件与 idle 超时可恢复，401/403/模型不存在/未知 provider 错误不再重试。
- 每个物理请求独立结算 usage（成功 reported、失败/取消 unreported，恰一笔）；只有最终接受的请求可校准 provider prompt usage 压力；压缩摘要请求接入同一重试预算，用途纠正只追加到临时请求尾部。
- 配置：Rust `AgentOptions::with_llm_recovery` / `Config.llm_recovery`，JSONL `options.recovery`，CLI/server `.minkrc [recovery]`，Python `SandboxConfig` 四个字段；session 创建前统一校验（W 1..=1024、K<W、retries≤16、timeout>0；未知字段拒绝）。

### 修复：格式反馈闭环与候选保真

- 反馈送达与 round 收尾：诊断、工具结果、todo 提醒与 `[trajectory]` 证据统一在唯一 round 尾部先结算窗口、再执行分支决策、最后重载已提交历史，三者都出现在下一次请求；窗口耗尽只结束 turn，不回滚同批已执行的工具结果；轮次用尽仍返回 `MaxTurnsExceeded`。
- 在途请求期限：`request_timeout_secs` 同时约束建流、流消费与退避等待（主请求与压缩摘要共用），到点停止等待/消费并返回 `request_timeout`，已收到的 usage 照常结算。
- 工具参数解码入口统一：`Write`/`Glob`/`Grep`/`SubAgent` 等全部模型可见内置工具改走共享解码 helper，字段/类型错误一律 `Failed(ArgumentInvalid)` + `ModelFormat` 并计入格式窗口（`parse_error` 失败结果文案统一为 `invalid tool arguments: ...`）。
- 正文候选保真（scavenge）：wrapper 标签即候选标记（闭合/未闭合、内层 JSON 合法/非法、工具名正常/缺失都产出可用候选或降级候选，不再落回普通文本成功）；DSML invoke 头部/块/参数头一律 checked 解析（缺失 `>` 分隔符不得固定偏移跳过，禁止越界 panic），声明为 JSON 的参数失败不回退为字符串、残缺参数不当作完整调用；OpenAI 形态 `function.arguments` 区分字段缺失与类型错误（后者保留原始 payload）；裸 JSON 示例仍不误判。
- SSE 流式参数类型错误粘性：非字符串 `arguments` 不再忽略，空片段与后续合法片段都不在流内“纠错”，一律产出降级候选交下一 round 重发；`tool_calls` 与 legacy `function_call` 同一处理。
- 压缩摘要 attempt 生命周期：补齐与主请求一致的首事件（覆盖建立+首事件等待）与 idle 计时，超时按可重试故障进入既有预算且不提交投影；建立失败的 attempt 在退避/重试前先取消自身子 token（父 token 不受影响）。

### 兼容性说明

- 默认请求重试次数 2 → 3（总请求数上限 3 → 4）；默认不新增总请求期限。
- 协议兼容输出（合法调用配 `stop`、旧式 `function_call`）不计格式错误。
- 坏参数工具调用一律返回可见失败结果（`ArgumentInvalid`）而不是被词法修复或静默跳过；正文中已识别的不可解析调用进入格式反馈而非静默丢弃；`Retry` 控制通知不再延长 idle 超时；压缩请求同样受首事件/idle 与总期限约束。
- 文档：`AGENTS.md` 新增「LLM 有界恢复」契约；`docs/concepts/architecture.md`、`docs/concepts/runtime.md`、`docs/start/quickstart.md`、`docs/integration/rust.md`、`docs/reference/protocols.md`、`docs/reference/http-api.md`、`docs/reference/tools.md`、`docs/concepts/recovery-and-signals.md` 同步。

## v0.6.4 (2026-09-16)

### 变更：工具参数兼容、Bash 误用软提示与 safety 判定调整

- `Read` 接受 6 个兼容字段（`limit`/`offset`/`range`/`path_range`/`path_selector`/`selector`）并忽略：外部 agent 框架习惯的读参不再报 `unknown field`，调用按 `path` selector 语义成功执行；真正未知的字段仍 fail closed；工具 schema 与 runtime 接受字段的双向一致断言同步更新。
- `Grep` 接受 `head_limit`/`output_mode`/`-i`，`Python` 与 `PythonSandbox` 接受 `command`/`code` 兼容字段并忽略：同类 `unknown field` 失败不再发生（外部框架习惯参数），运行行为与不传这些字段时一致；未知字段仍 fail closed。
- Bash 的 file-misuse 检测（读文件/搜内容/找路径）从“拒绝执行”改为“执行 + 结果尾部一行 `Hint: prefer <Provider> for <purpose>.`”：命令不再因误用检测失败，也不再产生 ToolFailed 硬信号（信念/恢复决策不再被误用检测扰动）；`FocusedVerificationExec` 恢复首步资格与 safety 策略不变。
- safety：`rm -rf` 判定链改为「受限 POSIX 词法解析（转义/引号）→ symlink 感知的真实路径解析（`realpath(strict=False)` 语义）→ 临时目录白名单」：`/tmp/../etc`、`/tmp/\../etc`、引号内空格等穿越写法均按真实目标拦截，`/tmp/link→/etc` 式符号链接逃逸被拦，合法的 `/tmp/a/../b`、`"/tmp/it's/x"` 等写法不受影响；命令替换/变量/字符类/花括号/重定向/未闭合引号等不可静态确定的目标保守拦截。

### 移除：mink-prefab 与 mink-router

- 移除临时 crate `mink-prefab`（prefab seeder / `mink-integration` 适配层）与 `mink-router`（Flash 路由 backend），以及 CLI 的 `prefab` / `router` feature、`--prefab` / `--router` 参数、对应测试与 e2e 脚本。
- `mink-core` 的宿主扩展点保持不变：`PrefixSource` / `PostInitHook` 仍在 `AgentOptions` 上可用，宿主可自行实现会话重组与前缀来源。
- feature 组合相应减少：`full-cli = ["cli", "tui", "python-sandbox"]`。

### 兼容性说明

- `mink-core` / `mink-server` / Python SDK 的公共 API 不变；`--print`/`--agent-jsonl` 协议与 `events.jsonl` 事件形状不变；CLI 移除临时参数 `--prefab` / `--router` 与对应 feature/crate（临时功能退场）。
- 行为变化汇总：Bash 误用检测不再拒绝调用（改为结果尾部一行提示）；`rm -rf` 判定按真实目标（含 symlink）执行，临时目录清理不再被拦；`Read`/`Grep`/`Python` 接受外部框架习惯参数并忽略。

## v0.6.3 (2026-09-14)

### 新增：事件流进度预算与嵌入诊断接口

- 实时事件流的 `Text`/`Thinking` 进度受 1 MiB pending 字节预算（每事件按 `max(payload, 128B)` 计费）：慢消费者下超限增量仅对 stream 丢弃，并以一条可靠 `Info` 通知；可靠事件（工具调用/结果、stop/error/usage、控制事件）不受预算影响。
- `AgentEventStream::outcome()` 主动排空事件并释放进度字节，不再要求消费者先读空队列；新增嵌入诊断 API `progress_backlog()` 返回 `(pending_bytes, dropped_deltas)`；`docs/integration/rust.md` 记录三种消费方式与边界。
- observer（`EventSink`）投递独立于 stream 预算：慢 stream 消费者不会连带丢弃 observer 的增量。

### 兼容性说明

- 公共 API 仅增量变化（新增 `AgentEventStream::progress_backlog()`，以及已有的 additive `set_model_with_outcome`）：无删除或破坏性签名变更；CLI 参数、`--print`/`--agent-jsonl` 协议与 `events.jsonl` 事件形状不变。
- 行为变化汇总：进程失败分类改由执行事实决定；诊断事件在 writer 持续停摆时可见丢弃并计入丢失报告；取消/超时的建流请求会留下 `Unreported` 用量记录。
- 行为变化汇总（0.6.3 内）：子代理中断不再记为成功且收集等待可停止；压缩守卫不可满足时拒绝压缩；启动边界修复写入 `startup_repair` 事件并把被跳过内容并入后续摘要；`Write` 原子写入、artifact 落盘失败可见；timeout/interrupt 不再输出虚构退出码；未知工具按 surface 拒绝；工具批次致命失败保留已完成结果。
- 自定义 `LlmBackend` 语义补充：`Event::Retry` 会重置当前尝试累积的输出；每个请求只应发送一次 `Event::Usage`，额外 Usage 记一条 Unreported 诊断（详见 `docs/integration/rust.md`）。

### 修复：子代理终态与收集中断

- 子代理终态由内部 `SubAgentStatus{Succeeded,Failed,Interrupted,TimedOut}` 表达：Interrupted/TimedOut 不再落入“Ok 即成功”；coordinator 与恢复 replan 按准确状态映射工具结果与事件字符串（外部字段与协议不变）；replan 仅接受 Succeeded 且正文非空。
- 子代理批次只有一个 pending 所有者：未知/重复结果按协议故障处理；收集循环响应 runtime cancel 与当前轮 interrupt；收集 future 被丢弃时 cancel+abort 未完成任务；结果仍按输入顺序回填。此前“中断后收集不返回”“中断子代理记为成功”两项复现已转为常规回归测试。

### 修复：压缩守卫、启动修复与部分结果

- cut 尾段真实 user 守卫不可满足时拒绝压缩（cut=0），不再静默返回 token 基线边界。
- 启动边界修复写入 `startup_repair` 事件并把被跳过的内容并入后续摘要输入；repair loss 只在摘要成功提交后清空，失败/中断可重试。
- 工具批次基础设施失败（自定义工具 panic/JoinError、Plan journal 绑定失败等）保留已完成真实结果并持久化，仅未执行调用标记 not executed，随后停止整轮；Plan journal 错误不降级为普通工具失败。

### 修复：工具写入、输出与展示语义

- `Write` 改为原子写入（stage+fsync+rename），成功计数不再因后续 metadata 失败被误报；hashline 多文件批处理中已提交文件立即失效读缓存。
- 工具输出超限且 artifact 落盘失败时给出明确说明，不再静默伪装成普通截断；artifact 标记字节纳入统一大小保护。
- timeout/interrupt 不再以虚构 exit 124/130 展示，结构化 termination/status 与真实退出码语义不变。
- 未知工具名按 surface 拒绝（Blocked(ToolSurface)）并在 gate/storm 记账；read memo 命中增加内容哈希确认，同秒同长度改写不再误命中。

### 修复：事件日志可靠性与丢失可见

- flush 屏障报告此前的累计未报告丢失（含最近原因）并推进确认水位；取消/超时的 flush 不消费丢失。丢失按所有权拆分：发送侧计入初始化/通道失败，writer 只累计实际未持久化的事件；writer 线程创建失败在 flush 时显式可见。
- `EventLog` 区分关键契约事件（`prefix_snapshot`、signal rollback/replan/handover）与诊断事件：关键事件携带**单次写入应答**（入队成功不算成功），失败传播给调用方；prefix 快照失败不更新缓存（下次重建重试），signal 恢复失败向上传播；关键事件保持 stream-json stdout 输出。
- 关键提交全异步、有期限，并同时响应 runtime cancel 与当前轮 `interrupt_current_turn()`：writer 停摆时立即结束等待并保持 `Interrupted` 分类，健康 writer 有短暂宽限避免误伤在途写入。
- 异步路径不再阻塞 tokio worker：诊断事件在队列满时可见降级（计入丢失报告，下一次 flush 报出）；`EventLogWriter::flush` 的确认等待有内部期限；shutdown 各阶段有预算，`usage.flush` 等阻塞工作经 `spawn_blocking` 执行。

### 修复：实时事件链路与 SSE 背压

- observer（`EventDispatcher`）投递与 stream 预算解耦；进度事件按 `max(payload, 128B)` 计费，空 delta 也占用队列槽位。
- 上游 SSE 生产者队列由无界改为有界（1024）并使用 async send 背压；消费者被丢弃后生产者退出，不再无界堆积。
- 满队列发送期间同时监听取消，取消时的中断通知不再等待容量（保留 receiver 的停滞消费者也不能钉住任务）。
- 边界以文档为准：SSE 队列仅限制事件个数，不含单事件字节与解析缓冲；可靠事件不计入进度预算。

### 修复：进程终止、超时清理与状态分类

- Bash/Python 的终止原因类型化传递到工具状态：运行库超时 → `Timeout`，运行库中断 → `Interrupted`，信号终止/非零退出 → `ProcessFailed`；输出中出现 `timeout` 等词不再覆盖真实原因，信号终止（无输出、退出码 `None`）不再落入 `Unknown`。
- Bash 不再把命令自行 `exit 130` 标注为 `command interrupted`（该文本改由运行库中断路径添加）；模型可见文本、退出码展示与 JSONL 字段保持兼容，分类更正已同步 `docs/reference/tools.md`。

### 修复：请求取消/超时的用量记录

- 建流阶段被取消（Ctrl+C）或首事件期限到期时，已开始的 backend 请求此前不会出现在 usage journal；现在使用唯一完成权的 `UsageGuard`，取消路径记录一条 `Unreported`（tokens/费用为 None，不虚构重试次数）。
- 压缩摘要请求使用同一 guard（`compaction_interrupted`/`request_failed`）；成功路径移交给 `MeteredStream`，每个请求最多一条记录；本地图片投影失败（尚未发出请求）不记录。

### 修复：文件写入与发布错误语义

- Edit/Write 的原子写入不再把目标 metadata 读取失败当作“目标不存在”继续：区分 NotFound 与真实错误（如符号链接循环），后者直接报错并保留原文件；已存在目标的权限继续先设置到临时文件再写入，提供最终权限时临时文件以 0600 创建，新建文件保持默认 umask。
- `ImageCache` 提交后的目录同步失败不再被静默忽略：返回错误并保留“不支持目录 fsync（EINVAL/ENOTSUP）”的平台差异为 best-effort；错误语义为**发布后失败**（对象已可见但持久性未确认，不撤销已发布对象，重试走内容寻址去重）。

### 维护

- 事件交付契约更新为：turn 可靠流保持 unbounded 但进度事件有 1 MiB 预算与结构最小值，observer 队列有界（1024）且溢出丢弃告警（详见 `docs/concepts/architecture.md`/`docs/concepts/runtime.md`）。
- 按内聚拆分：`compaction` 1230→990+259、turn 抽出 `prepare_request`、server 抽出 `SessionSummary`；registry 租约/操作层整体拆分经评估延期（理由见 `docs/concepts/runtime.md`）。
- 锁中毒逐类处理：可重建缓存恢复、权威状态 fail closed、不可错辅助函数显式 panic（分类表见 `docs/concepts/runtime.md`）。
- 测试装配统一走生产组装并在构建期注入 backend（删除 `with_llm_backend` 字段复制）；公开边界覆盖 router/prefab；删除/合并低价值断言并附删测表。
- 开发过程文档（行动计划/AUDIT/稳定性方案/收敛设计）移出版本控制并加入 `.gitignore`，仅本地保留。
- 核心调用链收敛：turn 模型/backend 一次装配；PlanStore 归属 session 且 Plan 在工具阶段原地交接；事件日志 writer 独占无锁状态与单一已报告水位；三个失败结果分支共用构造；删除生产信号测试镜像与 stream-json 计数并改观察真实事件/stdout；进度发送失败回收预留；API 边界测试仅在消费根校验非空；删除 CLI `write_out` 薄包装。
- 审计发现缺陷修复中的内部项：读缓存内容哈希、hashline 提交即失效、server registry poison 公共入口 fail-closed/可恢复、prefix 依赖指纹重算、摘要 Retry 清空、额外 Usage 记 unreported、canonical 路径一致、ANSI 噪声覆盖 CSI 私有参数与 OSC、catalog `explicit_only` 单源校验、image 测试遍历 `ALL`。
## v0.6.2 (2026-09-11)

### 修复：压缩请求丢失前缀缓存

- 压缩请求不再改写 `tool_choice`（移除 `tool_choice_for_purpose`）：配置值对所有请求一致生效，未配置则不发送。此前压缩被强制为 `none`，每次压缩都构成一次参数切换，前缀在 tools 段之后断裂（实测同一 session 手动压缩命中率 1.5% → 99.8%）。

### 修复：请求取消、期限与操作生命周期

- 建流阶段（等待 HTTP 响应头或自定义 backend 的 `stream()` 未返回）纳入取消与期限管理：Ctrl+C 立即生效并映射为 `Interrupted`；首事件期限改为「请求建立＋首事件」的绝对预算，建流返回不重置，`Retry` 等控制通知不满足也不延长；期限检查在消费循环的确定路径执行，高频控制事件不能使其停摆；禁用期限时中断仍然生效，已完成的建流结果不被迟到取消覆盖。
- `compact()` / `set_model()` 的 busy permit 由操作任务持有到完成：调用者 timeout/abort/丢弃 future 只放弃等待，不会提前释放 busy 或在旧操作未结束时接受新 turn。

### 修复：Bash/Python 超时与中断的进程清理

- 发送组 SIGTERM 后不再以直接子进程退出作为整组退出判据：宽限期内以 `kill(-pgid, 0)` 判定组存活（仅 `ESRCH` 视为不存在，`EPERM` 按存在处理），到期对残余组 SIGKILL 并在有界窗口确认清理结果；未确认清理时在工具结果中标注，不再暗示副作用已全部停止。主动 `setsid` 逃离的进程与非 Unix 进程树不在覆盖范围。

### 修复：状态持久化的发布失败语义（fail-closed）

- 原子替换区分**发布前失败**（旧文件不变）与**已发布但目录同步失败**：后者重读并比对完整预期快照、重做目录同步；无法恢复时闩锁 session 并返回 fatal 错误（要求重启），禁止按旧 revision 重试。`atomic_replace` 公开签名保持兼容。
- 闩锁后的权威检查点：turn 与用户输入入口、手动压缩入口、同批工具派发前、所有 `publish_state` 入口；未派发的工具调用生成明确的“未执行”结果以保持 tool_call/result 配对。Todo、Plan 与压缩投影接入同一闩锁。
- 压缩的权威 `context-state.json` 与派生 summary 分开处理：派生投影写入失败不再仅置 dirty 后返回成功，错误向上传播（dirty 仍保留供重试）。

### 修复：回滚与状态写入的文件权限

- 信号回滚与权限保留发布复用同一条带发布语义的写入路径：最终权限先设置到临时文件再发布；权限读取失败拒绝发布并记录 `SignalRollbackError`，失败不记为成功回滚。
- 指定最终权限时，临时文件以 0600 创建（Unix），写入内容期间不存在更宽权限窗口；写入顺序为创建（限权）→ 写入 → 设置最终权限 → 文件 fsync → rename → 目录同步。ACL、所有者与扩展属性不在支持范围（仅 mode）。

### 安全修复：终端输出清洗与消息边界

- REPL 对不可信 payload（模型文本/thinking、工具摘要与结果预览、错误、子代理输出）先经共享控制序列清洗，renderer 的颜色/标题码在其后添加；控制序列清洗与布局归一分离，TUI 保留自身 tab/换行策略。
- 解析状态按“连续流 / 完整消息”分界：thinking/text 块内跨 chunk 保留，类型切换、工具消息、stop/retry、每条错误、子代理 thinking/text 两段均 reset；未结束的 OSC 不再吞掉后续正文、下一条错误或下一轮输出；stdout/stderr 独立解析。
- 非 TTY 输出装饰码维持现状（延期打磨）。

### 安全修复：图片缓存有界读取

- `ImageCache::read_bounded` 改为单句柄读取：Unix `O_NOFOLLOW | O_NONBLOCK` 拒绝符号链接、FIFO 不阻塞，句柄 fstat 拒绝非 regular file，`take(max_bytes + 1)` 限制实际读入后再做长度与摘要校验，避免检查与读取之间的替换或增长造成无界分配。
- 去重的三个分支统一校验：已有对象必须与待提交内容长度一致且摘要一致。

### 修复：CLI 控制反馈与 TUI 错误处理

- `/compact` 与 `/model` 类控制操作的结果不再静默丢弃：展示压缩结果（含跳过原因）与切换成功提示，并同步实际模型标签与标题；标签来自 core 已解析结果（新增 additive `set_model_with_outcome`，原方法签名兼容）。
- TUI 启动/渲染错误带上下文传播为进程失败（非零退出码），并保证先执行 shutdown；主错误与清理错误同时保留。

### 维护

- `ImageFormat::extension()` 标记 deprecated（下一个破坏性版本移除）；删除死私有接口与冗余字段；收窄 `config` 模块级 `allow(dead_code)`；移除不可达的像素溢出分支（保留真实边长/像素/字节配额检查）。
- `docs/concepts/architecture.md` 明确事件交付契约：turn 可靠流为 unbounded 队列、**当前没有慢消费者内存边界**；尽力 observer 队列有界（1024）且溢出丢弃告警。队列预算与慢消费者策略列为后续工作。
## v0.6.1 (2026-09-08)

### Shift+Enter 换行

- **多行输入**：`Shift+Enter` 在输入框内换行。终端默认把 Enter 与 Shift+Enter 都发同一个 CR，TUI 启动时探测并启用 Kitty keyboard protocol（`DISAMBIGUATE_ESCAPE_CODES`），退出与 panic 时自动 pop 还原；不支持的终端可用 `Ctrl+J` 或 `Alt+Enter`（任何终端都可用）。`MINK_KEYBOARD_ENHANCEMENT=off` 跳过探测与启用，避免不响应探测的终端最多 2 秒的启动等待。
- **测试**：新增 3 个用例（三个换行键各自插入 `\n`、env/TERM 门控矩阵、pop 至多一次）。

### TUI 粘贴图片（Ctrl+V，macOS）

- **`Ctrl+V` 粘贴剪贴板图片**：TUI 通过 `osascript` 读取剪贴板 PNG，校验会话冻结的图片能力与限额后写入 `<session_dir>/attachments/<sha256>.png`（内容寻址、原子写、重复粘贴复用；目录 `0700`），并在输入框上方显示待发送 chip（空输入框按 `Backspace` 移除最后一张）。
- **消息通道**：提交时在用户文本尾部追加 `[Attached image: "<绝对路径>" - Read it to view.]`，图片仍由模型 `Read` 走既有捕获链（magic 校验 → 限额 → 内容寻址缓存 → 单次消费）。这是**约定而非契约**：模型未读取时图片不会送达；slash 命令不携带图片（保留待发送状态）；路径含引号或控制字符时拒绝附加并提示（marker 无法无歧义表示）。
- **能力门控**：TUI 启动时读取 `model-capabilities.json`，文本会话 `Ctrl+V` 只提示、不读剪贴板、不落盘；其它平台明确报错。
- **触发键**：`Ctrl+V`（默认）与 `Super+V`（终端转发 Kitty keyboard protocol 时）等价；macOS 的 `Cmd+V` 由终端自身占用，程序收不到按键或图片字节，文档给出终端重绑方法。
- **浮层与提示细节**：文件选择器打开期间隐藏 chip 行且 `Ctrl+V` / 换行键不生效（浮层紧贴输入框上沿，重叠会花屏）；重复粘贴提示不再回显附件绝对路径。
- **模块**：新增 `tui/clipboard.rs`（可注入 runner，便于测试）与 `tui/attachments.rs`；文档见 `docs/start/quickstart.md`、`docs/concepts/images.md` §3.1。
- **测试**：新增 31 个用例（剪贴板提取/校验、附件去重与损坏 fail closed、按键与 marker 展开、重复粘贴去重、chip 渲染、回放 marker 压缩、能力快照门控、浮层下按键惰性与 chip 隐藏），另有一个 `#[ignore]` 的真实剪贴板冒烟测试（`clipboard_smoke`）。

### 费用统计移除 & TUI 流式渲染修复

- **费用统计移除**：上游模型单价随时段（高峰/空闲）与官方调价变动，硬编码价目表无法准确持续计价；移除 `PricingCatalog`/`UsageCost` 与全部费用输出（TUI 状态栏、REPL 标题栏、Web 前端会话指标/用量面板、首页演示状态栏，以及协议 `final`/`title_update`/`/api/sessions` 中的费用字段）；`UsageSummary` 与 `mink::ui::StatsSnapshot` 不再携带费用，`StatsSnapshot::format_cost()` 一并删除。
- **兼容字段**：`usage.jsonl` 记录的 `cost_nano_cny` 保留——已上报记录恒写 `0`，未上报记录写 `null`（历史记录照常读取，不影响既有 session 文件）。
- **TUI 流式渲染修复**：流式期间到达的 Info 信号（如 LLM 等待心跳 `Waiting for model response...`）不再调用 `finalize_stream()` 把文本拦腰截断——此前会把含未闭合代码围栏的 markdown 切成两段，下半段丢失围栏上下文按段落重新渲染、残留闭合围栏把后续内容吞为原始文本；现在心跳仅以状态栏精简标签（如 `·30s`）瞬时展示，流恢复/结束即清除，不再进入 transcript；流式期间的其它告警推迟到流结束时落盘。心跳文案由 mink-core 统一格式化与解析（`mink::runtime::llm_wait_heartbeat_message` / `parse_llm_wait_heartbeat_elapsed`），展示层不再复制字符串。

## v0.6.0 (2026-09-03)

### 多模态读图支持

新增读图全链路：`Read` 捕获图片 → 内容寻址缓存 → 请求时物化注入，并贯通能力冻结、配额与降级矩阵。

- **能力层**：新增 `SessionModelCapabilities`（`capabilities/model_capabilities.rs`）与
  `ImageInputCapability`（`Unsupported` / `OpenAiChatImageUrl`）——含 detail、
  allowed_mime、wire_protocol、token_estimator 与图片数量/字节/维度/像素限额，以及覆盖
  以上字段的能力指纹。能力在 session 初始化时解析并冻结，持久化到
  `model-capabilities.json`（原子替换）；恢复时重算指纹核对，模型切换经兼容谓词门控：
  Unsupported 会话接受任意模型但永远 text-only，图片会话要求指纹精确匹配（不兼容时
  拒绝启动/切换）。
- **工具层**：`Read` 支持图片捕获——本地文件 magic 嗅探（PNG/JPEG/GIF/WebP）、
  `image://sha256:<hex64>` 引用读取（重新注入）、VFS 逐张读图（字节不跨批累积）；
  图片路径拒绝行 selector / `:raw`；MIME 双层校验（Mink 支持集 ∩ 模型 allowed_mime）、
  单图字节/边长/像素上限，超限 fail closed。能力关闭时行为与旧版逐字节一致
  （`image://` 仍为未知 scheme fail-closed）。
- **缓存层**：`<home>/.mink/cache/images/v1/` 内容寻址不可变对象（原始字节 SHA-256
  命名），两阶段提交（EEXIST 去重 + 目录 fsync + 读回 digest 校验），无索引文件；
  子代理不继承父缓存，fork 后的父引用统一按历史 unavailable 处理。
- **请求投影**：conversation 只存 `tool_attachment` 块（`image://` 引用 + 预算元数据，
  无路径无文件名）；请求时物化为 OpenAI `image_url` data-URL（原字节 base64，无转换）。
  单次消费生命周期：最后一条 assistant 消息之后的引用为未消费批，物化一次后降级为
  确定性文本引用（`Read image://...` 可重新注入，幂等）。每批配额（默认 600 张 /
  16MB 原始字节）从 0 计数、批次间重置、历史引用永不锁死；本轮引用物化失败使请求
  失败（不谎报"已附加"），历史引用降级 `[image unavailable]`。
- **请求预算**：OpenAI 分块 token 估算（长边 2000 / 短边 768 两级缩放；detail=high
  时 85 base + 170/512px tile）；最终请求体硬上限 32MB；压缩器与主请求共用同一投影
  （已消费图片不再计为视觉 token），摘要输入降噪把 `tool_attachment` 置为占位。
- **配置（CLI / `.minkrc`）**：`[provider] image_input = "on"|"off"`（显式覆盖 backend
  声明）、`vision_models = [...]`（替换内置默认 `deepseek-v4-flash-vision-exp`，
  空列表 = 全部关闭）、`[provider.image]` 限额覆盖（detail /
  max_images_per_request / max_image_bytes_per_request / max_image_bytes /
  max_dimension / max_pixels，字节支持 K/M/G 后缀）；环境变量 `MINK_IMAGE_INPUT` /
  `MINK_VISION_MODELS`。示例见 `.minkrc.example`。
- **Rust 库 API（新增，非破坏）**：`AgentOptions::with_image_input()` /
  `with_vision_models()` / `with_image_limits()`；`LlmBackend` 新增
  `image_input_capability(model)` 声明方法（默认 `Unsupported`，fail closed）；
  `RouterLlmBackend` 透传内层 backend 声明；相关类型（`ImageInputCapability`、
  `ImageLimitsOverrides`、`OpenAiChatImageUrlLimits`、`ImageDetail`、`ImageFormat`、
  `TokenEstimator`、`WireProtocol`）自 `mink::runtime` 导出。分辨率优先级：显式
  `image_input` > backend 声明 > `Unsupported`；`image_limits` 只作用于已支持会话，
  不会把文本会话变成视觉会话。
- **测试**：库级捕获/引用/配额/VFS/资源排除用例（`tools/runner_tests.rs` 等）、
  `crates/mink-core/tests/image_e2e.rs` 端到端、router 透传测试。

### 缓存命中与压缩/Plan 协议

压缩器让 provider 缓存命中可见，并把 Plan 状态变更收敛为可重放协议：

- auto 压缩使用最近有效 provider prompt usage 校准压力，preflight 保持保守本地估算；
  新增 pressure source、baseline 和 projection generation 事件字段。
- `LlmBackend` 新增可选 cache projection seam；OpenAI-compatible 与 Router backend
  支持摘要请求复用主请求的 system/tools 和历史公共缓存前缀，不支持时自动降级。
- 压缩摘要改为 internal user `<compacted-summary>` checkpoint，旧 session 恢复时无需迁移。
- PlanConfirm/PlanClear 在成功工具结果后追加 transition，不再强制压缩；历史压缩后活动计划
  通过 `<active-plan-checkpoint>` 投影。Plan 文件变更与 conversation 追加由
  `plan-transaction.json` 可重放 journal 协调：未绑定的中断操作回滚，已绑定操作在恢复时
  幂等补齐 tool result / transition，避免 `plan.md` 与模型历史永久分叉。
- 删除 `plan_projection_tail` 配置；旧 TOML 字段按未知字段策略拒绝。

## v0.5.0 (2026-08-18)

### 信号系统：分层响应模型（Breaking）

信号系统从"命令式恢复指令"重构为"轨迹事实注入 + 分级响应"：

- **轨迹证据层**（新增 `guard/evidence.rs`）：EvidenceTracker 聚合重复调用、失败聚类与
  编辑路径统计，注入 `[trajectory]` / `[detector]` **事实帧**（替代旧
  "Enter SIGNAL_RECOVERY" 祈使句）；证据去重哈希只覆盖事实文本
  （`evidence_dedup_window` 控制窗口），同一证据批不重复注入，响应事件携带证据文本
  （可回溯 conversation.jsonl）。
- **信念跨轮衰减**：每用户输入按 `decay_per_input`（默认 0.6）衰减替代硬重置——跨轮
  重复失败累积升级、偶然失败自然消退；`DecisionEngine` 冷却与 StormBreaker 仍每输入
  reset。
- **决策门控**：单次软失败（ToolError/EditLoop/ArgumentError）且信念 ≥ warn_threshold
  时记录但不干预；累计 ≥ 2 次软失败或出现硬信号（ToolFailed/SafetyBlocked/
  CompileError/TestFailure 与结构化错误码）才参与决策。
- **五级响应**：Reminder（仅证据注入）→ Warning（证据注入 + 快照回滚 + 恢复首步守卫）
  → guard_max_blocks 绕过守卫强制注入 → Restart（策略重启子代理）→ Abort（用户接管：
  `signal_handover` 事件 + Failed）。回滚只作用于循环窗口内被编辑路径，回滚目标是
  最后一次 Read/Write 完整内容基线，写回经原子替换。
- **策略枚举**：`SignalMode{Off,Full}` → `SignalPolicy{Off,Evidence,StateOps,Restart,Full}`；
  `MINK_SIGNAL_MODE` → `MINK_SIGNAL_POLICY`。阈值/超参（remind 0.70 / warn 0.50 /
  abort 0.30 / window 16 / seq 6 / decay 0.6 / cooldown 3 / guard_max 3）内部化为
  `Config.signal` 常量，不再对外配置。
- **中断语义修正**：Interrupted 不再作为 ToolFailed 喂信念、不再触发回滚；中断不泄漏
  并发 permit。
- **StormBreaker 修复**：mutating 调用不再清空整个窗口（旧实现每次写入/编辑先
  `window.clear()` 再入队，使断路器对最易死循环的写操作永久失效）；抑制时机改为
  threshold+1 次（第 4 次才抑制，保留前 N 次放行）。
- **守卫反馈**：拦截批次全量生成 Blocked 结果反馈模型并喂信念（旧实现只反馈首调用）；
  连续拦截达 guard_max_blocks 必须绕过守卫并强制注入。
- `MINK_SIGNAL_POLICY=off` 完整旁路：不生成 belief-awareness 段、不采集/注入/回滚/接管。

### 配置分组化与公共 API 收紧（Breaking）

- `Config` 从 mink-core 迁至 mink-cli 并分组化：`[provider]` / `[generation]` /
  `[context]` / `[tools]` / `[tools.edit]` / `[signal]` / `[sandbox]`；扁平键
  `deny_unknown_fields` 拒绝，旧配置文件直接不可用。
- `CliOverrides` 18 → 10 收敛（删除无生产者的死标记与 24 个 `cli_X = overrides ||
  != default` 启发式）；`--print` / `--agent-jsonl` 显式置 `output_format` override，
  修复配置文件反向压过 `--print` 的问题。
- env 优先级修正：4 个 `MINK_EDIT_*` 变量从"高于文件"翻转为"低于文件"
  （CLI > `--config` > 项目 `.minkrc` > 用户 `~/.minkrc` > env > 默认）。
- `max_turns ≤ 0` 启动即失败（v0.4.0 负值经 `as usize` 回绕为无上限 turn 循环）；
  压缩预算组合校验 fail-fast（`compact_max_output + tail + reserve ≤ max_context`）。
- Rust 公共 API 删除：`mink::config::Config`、`start_with_options()`、
  `try_stream_turn()`、同步 `EventSink`、`command_sender()` / `cancel_token()` /
  `interrupt_flag()`、`with_config()` / `config()` / `config_mut()` /
  `with_tool_approval(_policy)` / `with_skills()` / `with_default_tools()` /
  `with_display()` / `into_runtime_config()` / `TryFrom` 等（迁移文档见下文）。
- 新增分组策略 setter：`with_provider_options` / `with_generation_options` /
  `with_context_policy` / `with_tool_options` / `with_signal_policy` /
  `with_model_alias` / `with_interactive` / `with_tool` / `with_tools`；setter 不再
  静默 clamp，非法值启动 fail-fast。
- 模块面收敛：仅公开 `mink::{runtime, prelude, sdk_protocol, ui}`；`SandboxConfig` /
  `reexec_in_sandbox` 移至 `mink::runtime`；`public_api_boundary` 测试强制。
- SDK 协议 v2 → v3：`SdkOptions` 七组分组、`version` 必须 3、扁平 options 拒绝；
  Python SDK 同步（`_build_request` v3 + `--config` 分组 TOML）；模型名白名单移除
  （任意非空透传，与 ModelResolver 一致）。
- `UsageSummary.cost_nano_cny: u64` → `cost: UsageCost{known_nano_cny,
  unpriced_requests}`；`UsageRecord.cost_nano_cny` 改 `Option<u64>`；未定价模型计
  `unpriced_requests` 而非 0 成本。

### 会话、事件日志与持久化

- `events.jsonl` 统一类型化 EventLog（10 → 30+ 变体），每 session 后台写线程
  （有界 1024 队列，满则阻塞背压）；`jsonl.rs` 共享尾部修复助手。
- **`prefix_snapshot` 事件**：前缀构建/失效重建时落日志
  （fingerprint / dependency_fingerprint / system_prompt / tools_json），任意请求模型
  的前缀可离线重建；缓存命中不重复写（invariant 测试钉住）。
- project key 改为可读前缀(48) + `--` + SHA-256 前 8 字节；旧 key 目录双读兼容、
  新目录写入；同身份跨目录歧义 fail-closed。
- `usage.jsonl` 半截尾修复；metadata/stats 损坏 fail-closed（不再静默重建）；
  Windows 原子替换改用 `MoveFileExW`；stats 脏标记竞态修复（record 与 flush 时序）。
- compaction 重构：`new()` fail-closed 加载、启动投影修复、commit 走原子替换、
  `flush_projection()` 兜底、摘要请求接入共享 interrupt（20ms 轮询 + commit 前复查）、
  cut 不变式 debug_assert 化。
- **events.jsonl 字段级破坏**（严格解析的第三方受影响，仓库内 reader 全 loose 解析）：
  `signal_recovery_guard` 新增必填 `guard_blocks`；`tool_result` 的 `success` 删除改
  `status` 对象；`TurnFinal.usage` 形状变化。

### 计划、提示词与 REPL/TUI

- **计划投影默认尾置**：`<current-plan>` 作为最后一条 system message 投影
  （`plan_projection_tail=false` 可回退前置），计划修订不失效前缀缓存。
- 提示词文本层优化：删除 -574 行死机制（`PromptFact::Workflow` / tag / 依赖环从未被
  使用），除 belief-awareness 一节外逐段字节等价；caps 占位符注入先于
  `surface_fingerprint`；`prompt_discipline` 机械检查（bullet 数/词数/禁词/占位符/
  示例置尾）护航。
- REPL SIGINT 双按退出修复；标题栏信念度同步；`--session` 值收紧（裸用 / `-` 开头拒绝）。

### Prefab 会话重组（新，临时功能）

- 新增独立 `mink-prefab` crate：独立 seeder（模板加载/校验/会话写入）与可选 `mink-integration`
  适配层（`adapter::PrefabPrefixSource` / `PrefabRestructureHook` / `install_template`）；
  会话重组写入模板会话 + 标准 `prefix_snapshot` 事件，系统提示词从 session 事件重建缓存
  前缀。CLI `--prefab[=TEMPLATE]` 经适配层接线；core 提供中立扩展点 `PrefixSource` /
  `PostInitHook`（`runtime/extensions.rs`），本身零 mink-prefab 依赖。
- 重组只允许写入全新 conversation；已有会话不重写模板，缺 `prefix_snapshot` 事件时
  只补写标准前缀事件；子代理继承父前缀源。（临时功能：后续 DeepSeek 更新模型
  后可能撤销。）

### mink-router：Flash 推理模式路由（新）

- 新增独立 `mink-router` crate：将 pi-deepseek-route 的 Flash 路由策略移植为
  `LlmBackend` 装饰器（`RouterLlmBackend`），纯逻辑与 Prefab 感知 helper 分离，
  与 mink-core agent 循环解耦。
- 任务分类（build/fix/chat/complex）、四档 persona（spec / mixed / react / weak）、
  weak 模式近场引导注入、首轮工具面收窄（`narrow_first_turn_tools`）、Prefab 预热
  消息感知；仅路由 `LlmPurpose::Agent` 请求，压缩/子代理透传。
- CLI/TUI 集成：`--router[=flash]`，`router` feature（`full-cli` 默认包含）；
  非 Flash 模型自动透传。22 个单元测试 + mock e2e 捕获脚本
  （`scripts/e2e_router_mock.py`）。

### 运行时缺陷修复群（约 15 个 fix 提交）

- **7 项运行时缺陷**：Bash/Python 超时误报成功、输出读取线程挂起、恢复守卫反馈、execute_all
  失败合成结果落库、429 重试不可取消、REPL SIGINT 双按退出、replan 会话 id 碰撞。
- Bash/Python 显式 timeout 上限 fail-closed（600s/300s），模型不可再传任意大 timeout
  挂住进程；Bash 超时结果语义反转（v0.4.0 报 success=true 为缺陷，现报失败 124/None）。
- 进程监督收敛："超时不设 exit_code → `unwrap_or(0)==0` 误判成功"修复；124/130 退出码
  区分；1s 有界 join 防孙进程挂起。PythonSandbox 接入 wasmtime epoch interruption
  真停执行线程（旧 detached 线程超时后仍继续写盘）。
- LLM/SSE：reqwest client 缓存复用；重试全面可取消 + 429 retry-after 上限 10s；
  EOF 残留末帧送 parser 再 finish；DeepSeek 原生 `prompt_cache_hit_tokens` 拼写兜底。
- 文件子系统：raw 读取不再生成可编辑 snapshot；memo 端行语义/UTF-8 边界/CRLF 判定
  修正；行选择器 `N+K` 饱和、offset 超总行数报错（不回读幻影行号）；session id 后缀
  u16 → u32 修并发碰撞。
- 持久化：`usage.jsonl` 半截尾修复；alias 消毒；stats flush 时序修复；execute_all
  失败路径合成结果落库。

### mink-server / Web

- graceful shutdown、session listing、SDK options、tool baseline 处理修复；SSE 断线
  重连加固；stats flush 与 alias 消毒。
- SSE 协议自 v0.4.0 起为 core `AgentEvent` envelope 全量透传（`turn_started` /
  `turn_final` 语义分工、`stream_sequence`、30s 心跳、`stream_gap` 对账）；
  `turn_error` 字段名为 `error`（文档已同步）。

### 测试与稳定性

- mink-core **663 passed**（v0.4.0 为 633，+30）；mink-cli 147、mink-router 22、
  server/Web 用例全绿；`cargo fmt --check`、`cargo clippy --all-targets` 零警告。
- 新增 invariant 测试：请求重建（prefix_snapshot 缓存命中不重复写）、展示透传
  （ToolCallDisplay / PresentedToolResultDisplay 结构化字段完整转发）。
- 全量测试套件稳健性修复；prompt_discipline 机械检查纳入常规测试。

### 迁移（Breaking 汇总）

- `MINK_SIGNAL_MODE`（off/full）→ `MINK_SIGNAL_POLICY`（off/evidence/state_ops/
  restart/full）；旧值静默失效。
- `.minkrc` / `--config` 扁平键全部拒绝，必须按 `[provider]` / `[generation]` /
  `[context]` / `[tools]` / `[tools.edit]` / `[signal]` 分组。
- agent-jsonl v2 → v3：扁平 options 被拒、`version` 必须 3、options 七组；Python
  `extra_options` 必须分组形状。
- Rust：`start_with_options()` → `start()`；`try_stream_turn()` → 返回 Result 的
  `stream_turn()`；`AgentEvent` 通过 `ev.kind` 匹配 `AgentEventKind`；同步 `EventSink`
  迁移到异步 `on_event`；`mink::config::Config` 移除；信号阈值不再可配置。
- events.jsonl：`guard_blocks` 必填、`success` → `status`、usage 形状变化（见上）。
- StormBreaker 抑制时机第 3 → 4 次；Bash 显式超时语义反转；`--session` 裸用 /
  `-` 开头拒绝；4 个 `MINK_EDIT_*` env 优先级翻转。

## v0.4.0 (2026-08-13)

### Runtime 所有权与统一事件（Breaking）

- `AgentRuntime::start(AgentOptions)` 成为唯一公开构建入口：`AgentRuntimeConfig` 与
  `build_runtime()` 降为 crate-private，`AgentOptions` 独占构建路径（含 LLM backend、
  只读 VFS、resource session scope 与自定义工具注入）。
- 每轮使用独立 `TurnId`；`AgentEvent` 改为 `{turn_id, sequence, kind}` 有序 envelope，
  变体收敛到 `AgentEventKind`；`TurnOutcome` 完整聚合 turn_id、billing、status、text、
  thinking、工具调用/错误计数与 usage 明细。
- `run_turn()` / `stream_turn()` 共用非阻塞 turn permit：runtime 忙时立即返回
  `RuntimeError::Busy { active_turn_id }`；stream 的 Drop 与显式 `cancel()` 都等待核心
  清理后才释放 permit，取消不再泄漏并发槽位。
- 新增可克隆 `AgentRuntimeHandle`：`run_turn` / `stream_turn` / `compact` / `set_model` /
  `interrupt_current_turn` 共享同一 Busy 门禁；只有原始 `AgentRuntime` 拥有 `shutdown()`。
  `compact()` 返回 `CompactOutcome`（Compacted/Skipped），`set_model()` 返回 typed error。
- 全局观察者改为异步 `EventSink`（1024 容量 dispatcher 隔离慢 observer）：溢出或 observer
  失败只停止 observer，不中断 turn，错误在 `shutdown()` 返回；shutdown 执行 5s 宽限、
  orchestrator abort，并 flush usage/stats/compaction projection。
- 移除公开的 raw actor sender、cancel token 与 interrupt flag，控制面收敛到 handle。

### AgentTool 自定义工具（稳定异步 API）

- 新增稳定异步 `AgentTool` 接口：`ToolDefinition`（approval tier、result kind、并行只读/
  串行执行模式、mutating、discoverable、storm_exempt、activation、硬依赖与语义能力 offer）
  + `ToolExecutionContext`（cwd + interrupt 查询）+ `ToolOutput` / `ToolError`；
  `AgentOptions::with_tool()` / `with_tools()` 注册。
- 自定义工具与 builtin 共用 catalog 校验（`validate_custom_tools`）、ModelToolSurface
  解析、approval、执行顺序（只读并行/写入串行）、artifact spill 与 mutation memo 失效语义。
- 自定义工具复用全局 tool timeout，executor / timeout / interrupt 三路竞争，非合作式工具
  也能被局部终止。

### Session 持久化与恢复加固

- project key 改为可读前缀 + canonical cwd SHA-256 短哈希：旧 key 目录双读兼容、新 key
  目录写入；同一 session 身份跨目录出现时 fail-closed 报歧义。
- session metadata fail-closed：损坏 metadata 直接报错拒绝启动；已有数据但缺 metadata
  的目录报错（旧 key 遗留目录除外）。
- 原子替换跨平台化：Windows 使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING |
  MOVEFILE_WRITE_THROUGH)` + 父目录 sync；stats/todos/plan/compaction state/summary
  统一走 `atomic_file::atomic_replace`。
- Compaction 启动校验 `active_start` 不拆分 tool call/result 协议；加载时自动修复 summary
  投影，shutdown 时 `flush_projection()` 兜底落盘；摘要请求接入共享 interrupt
  （linked cancellation 覆盖请求建立与流消费），中断后释放 turn gate，后续 turn 可继续。
- Artifact index 尾部修复 + `sync_all` + 写锁；conversation/events/summary 初始化错误
  传播而非静默忽略。

### mink-server 生命周期与跨进程一致性

- SessionRegistry 引入 typed `RegistryError`：NotFound→404、Ambiguous/Locked/Busy→409、
  Capacity→429、Internal→500；`(project_key, id)` locator 区分同名会话。
- create/open/close/delete 并发语义：operation lock + create lock（锁前/锁后幂等检查，
  不等待锁、不启动临时 runtime、不改写已有 metadata）；delete 先获取并持有系统文件锁，
  阻止其他 Registry 或进程删除使用中的会话。
- session lease 改为 fs2 advisory file lock：锁文件永久保留，独占打开的文件句柄持有 lease；
  移除 PID 存活与陈旧锁启发式判断，跨进程状态一致。
- SessionRuntime 显式阶段机（Idle/Running/Cancelling/Closing/Closed）；forced terminal
  统一登记并发布——外部 shutdown 竞争下 Closed 先于 timeout stop/final 可见且最多发布一次。
- graceful shutdown：ctrl_c → server 停止 → reaper abort → `shutdown_all()`；idle reaper
  按 `idle_close_secs` 定期关闭闲置会话。
- API project-aware：session 路由接受 `?project=` 消歧；history/conversation limit 校验
  1..=2000；SSE 广播通道 1024、30s `: ping` 心跳、`stream_gap {missed}` 断线对账；
  SSE 事件增加 `stream_sequence` 传输序号，`turn_final` 携带完整 `outcome`。

### Web 权威恢复

- reducer 事件语义更新：`turn_started` / `turn_final` / `stop` 职责分离（stop 记录结束原因，
  final 持有权威运行态并携带 outcome error）；`title_update` 改用 `stats` 快照；
  实时 tool_result 强制完整字段（tool_use_id/presentation/artifacts/success/exit_code/
  result_kind）；`(turn_id, sequence)` 去重窗口 4096；transcript key 区分 `seq`（历史）
  与 `live:N`（实时）。
- 权威恢复改为 recovery revision 驱动的单 worker：断线、stream_gap、失败终态与生命周期
  变化使代次失效；恢复请求带 AbortSignal + 15s 超时；会话切换/断线/代次失效取消陈旧请求；
  worker 实例身份保护清理逻辑，旧会话不能覆盖新会话 worker；稳定 Idle 后才解除 desynced。

### PythonSandbox 取消

- 接入 Wasmtime epoch interruption：`epoch_interruption(true)` + `set_epoch_deadline(1)`，
  超时/取消时 `increment_epoch()` 中断执行并 join 执行线程；退出码 124（timeout）/
  130（user cancel）区分原因；epoch/interrupt trap 映射为可读错误。

### CLI / TUI

- CLI 命令统一走 runtime broker 串行队列（Run/Compact/SetModel 排队执行、Interrupt 旁路
  直发），模型切换等待 ack 后更新状态，TUI 错误恢复不再绕过 runtime 门禁。

### CI 与构建

- 发布矩阵统一 cargo-zigbuild 交叉编译：Linux GNU/musl、macOS ARM 与 FreeBSD 均由
  Ubuntu runner 产出（FreeBSD 用 Zig sysroot，macOS 保留 macOS runner 提供 Apple SDK），
  移除 FreeBSD VM 独立分支；统一 Python/cargo-zigbuild/Node/Web 依赖安装，保留
  mink-server 内嵌前端体积检查；修复 Rust 1.97 `-D warnings` 下 collapsible_if Clippy 错误。
- Node 20.18.1 → 20.19.0，满足 Rolldown 1.2.x 原生绑定 engines 要求，避免 npm 静默跳过
  可选依赖导致 build.rs 调 Vite 失败。

### 测试

- mink-core **624 passed** / 5 ignored（+28：runtime gate/handle、observer dispatcher、
  custom tool surface、session 旧/新目录双读与歧义、compaction 启动校验与中断、
  atomic replace 故障注入、artifact index 修复、sandbox epoch 取消等）；mink-server 14、
  Web vitest（reducer/sessionController/sse）与 E2E 14 全部通过。
- 新增共享 protocol fixture `protocol-fixtures/agent-events.json`：mink-core 测试反序列化
  round-trip，保证 server SSE 事件与 core `AgentEvent` 协议一致。

迁移：`start_with_options()` → `start()`；`try_stream_turn()` → 返回 `Result` 的
`stream_turn()`；`AgentEvent` 改为通过 `ev.kind` 匹配 `AgentEventKind`；
`AgentRuntimeConfig` / `build_runtime()` 不再公开；`command_sender()` / `cancel_token()` /
`interrupt_flag()` 由 `handle()` / `interrupt_current_turn()` / `shutdown()` 取代；
同步 `EventSink` 迁移到异步 `on_event`。

## v0.3.3 (2026-08-06)

### hashline 文本锚点范围定位与编辑协议容错

**新机制：文本锚点范围定位（`'start'..'end'`）**
- `PUT`/`CUT` 的范围端点可以是行文本锚点（`PUT 'fn foo('..'}':`、`CUT 'start'..'end':`），
  按 trim 后精确匹配文件行并在 apply 时解析为行号——范围边界由行文本唯一匹配决定，
  消除行号协议固有的 ±1 行/丢括号**静默**错误：锚点 0 匹配（要求重读并复制行文本）与
  多匹配（要求使用唯一长行）都是可见可诊断错误，整个 Edit fail-closed、文件原封不动。
- 与既有机制完全复用：幂等（`already_applied`）、stale 恢复（锚点不参与行号平移）、
  结构保护（delimiter delta）、batch 预检、`@register` 剪贴板与 `MV` 共存。
- 协议引导：hashline 工作流资产 critical/正文/anti-patterns/示例同步（含唯一性约束、
  "行号不确定时用锚点"、示例置尾）；Edit 工具描述补充锚点说明。

**行为修复**
- **缺空格归一化**：`PUT18.=18:` / `PUT>40:` / `CUT5.=8` 按带空格解析并输出 warning
  （仅数字/`<`/`>`/`:` 开头归一化，普通单词不误判）。
- **锚点文本中的 `*` 不再误拒绝**：移除 Block locator 专门拦截——`N*` 本就不是合法
  语法，由行号解析自然拒绝（invalid range / expected a positive line number）；
  引号内锚点文本（如 `exprs = ["3 + 4 * 2"]`）按普通字符解析。
- **Read/Edit 工具描述强化**：Read 明确"只接受 path 参数、行范围写进路径选择器、
  禁止发明其他参数名"；Edit 补充常见错误反例（缺空格可解析、范围必须 start<=end
  且不越界、unified-diff/apply_patch 语法永不合法）。
- **TodoAdvance 容错**：直接 complete pending 条目自动先激活再完成（结果在
  activated 中体现）；重复 complete 已完成的条目仍 fail-closed。

**测试与稳定性**
- mink-server API 测试隔离：`test_router` 每次调用使用唯一临时 home（进程内并行
  测试共享固定目录导致的 artifact 竞态失败消除）。
- `cargo test -p mink-core` **596 passed** / 5 ignored（+12 用例：锚点定位
  CUT/PUT/单行/trim/双引号+register/0 匹配/多匹配/倒置/幂等、缺空格归一化、
  锚点含 `*`、行号 `5*` 自然拒绝、todo 自动激活与重复 complete 拒绝）；
  server 8、clippy 0 警告。


## v0.3.2 (2026-08-06)

### 工具可靠性修复（基于 640 份生产会话轨迹分析）

本版依据收集的 640 份 `conversation.jsonl`（38,298 次工具调用）的
失败模式统计，修复工具契约、读取缓存、编辑幂等、输出协议、压缩边界与提示词引导六类问题。

**Breaking：`Read` 参数契约收窄为单参数**
- 轨迹中 Read 参数名瞎猜（`selector`/`path_sel`/`offset` 混用）出现 178 次，其中 63 次落在同一份 451KB 计算书上。`Read` 现只接受 `path`，删除模型可见的 `offset`/`limit` 字段及旧参数 fallback 合并；行范围一律通过路径选择器（`path:1-200`、`path:10+5`、`path:raw`）表达。
- `assets/tools.json` 全部 15 个工具 schema 增加 `additionalProperties:false`，杜绝未知字段静默接受；新增"schema 声明字段 == serde 接受字段"全工具一致性测试（`catalog.rs`）。
- 空 path selector（`:45-50`）报错并提示正确写法；file-not-found 错误附带 `Glob(pattern)` 建议；>100KB 整读不再直接报错，改为返回头尾预览 + 字节/行数 + selector 示例（`(file too large: N bytes / M lines; showing first 200 lines)`），并保留 `path:start-end` 范围读路径。

**新机制：Read memo（会话级读取缓存）**
- 轨迹中同一文件单会话内重复全量读达 1,881 次（如单份报告整读 15 次）。新增 `tools/read_memo.rs`：以 `(path, len, mtime, 行范围, 压缩纪元, 变更纪元)` 为键的 LRU 缓存（容量 256）；命中时返回行为化短响应（"unchanged, no edits since. Reuse that content."），不再重复输出全文。
- 三路失效守卫：`CompactionEngine::commit_state` 提交成功后递增压缩纪元（压缩后上下文不再含旧内容，强制重读）；Write/Edit 成功后递增变更纪元；子代理各自持有独立 memo。仅本地文件参与缓存，resource/VFS 读取不缓存。
- 记忆 quick-pass 提示词片段：在既有会话/历史中先做快速检索（摘要 → 索引 → 按需展开），避免凭印象重做或重复推导。

**Edit no-change 幂等与 stale 恢复增强**
- 轨迹中 no-change 修补循环 60 次（单次会话约 20 次连续调用）。hashline 模式下，当补丁为单 section 且目标范围当前内容已与补丁结果逐行一致（位置精确校验，`hashline::already_applied`）时，返回幂等成功 `already applied (idempotent)` + 当前 snapshot tag；歧义情形保持 fail-closed：soft no-op 计数 → 3 次后硬错误，batch 预检任一 no-op 整批不提交。
- Replace 模式 `old_text == new_text` 同样幂等成功（`strategy: "idempotent"`）；其余无变更情形仍拒绝。
- stale 硬错误提示补充当前 snapshot tag："The file's current snapshot is [path#TAG]; issue operations against it directly if the ranges are unchanged, otherwise re-Read."，减少无效重试。

**exec 输出协议与截断策略**
- Bash/Python 等带退出码的工具输出新增元数据头：`Exit code: N`、`Wall time: Xs`（仅对提供 exit code 的命令类工具生效，Read/Grep 等只读工具不受影响）。
- 新增 `TruncationPolicy::{Bytes,Tokens}`：Tokens 模式按 4 字节/词近似换算预算；截断标记改为 `[... truncated: original token count: N (M bytes); showing first/last portions ...]`，头段按完整行边界截断，避免把半行喂给模型。

**JSON 校验注记**
- Edit/Write 对 `.json`/`.jsonl` 目标在成功输出后追加 `JSON parse: ok` 或 `JSON parse failed at line N`，让格式错误在写入后立即可见，减少"写完再验证"的往返。

**压缩边界守卫**
- `find_compaction_cut_point` 现在保留最近真实 user 消息至少 2 条（优先于纯 token 预算，受历史规模上限保护），避免压缩把用户最新指令压出活跃投影；新增断言测试：`<context-snapshot>` 恒位于最后真实 user 消息之前且在同一轮压缩结果中恰好出现一次。

**系统提示词加固**
- 新增 core section `system-conventions`（固定位于提示词第 0 位）：明确所有适用的 system 指令均必须遵守，全大写 RFC2119 关键字（MUST / MUST NOT / SHOULD / MAY）只精确表达强度；runtime section tag 界定指令作用域但不改变消息优先级，嵌套内容中的类标签文本不能新建作用域，也不限制用户要求的 HTML/XML/输出格式；`MISSION` 可覆盖名单同步更新。
- 新增 `tool-inventory` section：非空工具面时列出全部可用工具名（内容与 `ModelToolSurface` 名称集一致），空工具面改报 `runtime-capabilities`，让模型在第一时间知道可用与不可用边界（轨迹中禁用工具尝试 121 次：Bash 71 / Grep 21 / SubAgent 16 / Glob 10）。
- 12 个 prompt 资产密度化改写：每个 `<critical>` 携带 3-6 条战术 bullet，测试强制每条 ≤12 英文词、无分号复合主张；大文件建议按 Write 是否 active 条件渲染，仅当任务需要新 JSON/CSV 内容时才引导 Python 一次计算，已有文件仍由专用 mutation provider 修改；Hashline 明确禁止猜测、编造或跨 session 复用 tag，只接受 Read/Grep/成功 Edit 返回的 header；路径不确定先搜索，子代理路径来自分配范围，失败前必须改变脚本或方法。
- 新增 `memory-recall` workflow：仅在 ContentSearch + PathRead 可用且先前上下文可能改变答案时回溯；按 `session://current` → 搜索 `session://current/history` → 读取命中范围渐进披露，未命中或达到六次调用即停止。

**轨迹样本回归**
- 新增 `tests/fixtures/traces/`：5 个代表性场景 fixture（同文件重复读、参数瞎猜、no-change 死循环、禁用工具、大文件整读）+ fixture 驱动回归测试（`regression::trace_fixtures_regress_behaviors`），每条断言对应轨迹高频失败模式的行为口径；渲染提示词体积守卫（≤16KB）。
- fixture 直接从 `data/task_workspaces/review/` 真实轨迹提炼（640 份 conversation.jsonl / 38,298 次调用）：参数形状、报错口径与文件尺寸取自原始记录——如 `1b777dd7` 的 compliance_report.md 整读 15 次、`018022d0` 的 `path_selector` 瞎猜（全库 178 次）、`376dbfb8` 的 no-change 循环 6+ 次（全库 60 次）、`ls -la` 禁用报错（全库 356 次）、`0b3d46c0` 的 154707 字节方案.md 整读报错（全库 89 次）；断言全部对应修复后行为（memo 命中 / unknown field 指明字段 / 幂等成功 / blocked / 预览+selector）。

**边界加固（提交前多轮独立审查后合并）**：stale 错误不再把旧 tag 称为 current snapshot（明确 "cannot be reused，请重新 Read"）；失败的 Read 不写 memo、memo 判定基于最终 composed 输出且区分 raw/non-raw（截断/spill 的内容永不产生"复用"命中）；`.jsonl` 按行校验、多 section 与 MV 目标逐一校验；Replace `old==new` 仅目标存在时幂等（缺失保持 fail-closed、fuzzy 候选不改写文件）；幂等与 soft no-op 不写盘、不 bump mutation epoch（memo 保持有效）；截断 tail 受字节预算约束（单超长行不绕过 `tool_result_max_bytes`）；PlanConfirm/PlanClear/SubAgent 补 `deny_unknown_fields` 并新增全工具运行时拒绝测试；SubAgent 失败不再标记 spawn（非法调用不会启动子代理）；压缩守卫排除 todo reminder/final reminder/sync 与 signal recovery 注入消息（`internal`/`_mink` 元数据 + 字符串前缀双保险）；大文件预览补尾部 5 行（本地与 VFS 一致）；symlink 测试改用当前协议。新增 9 个回归用例。

**测试**：Rust 全量 583 通过（新增 44 用例：catalog schema 契约与运行时拒绝、Read 契约/预览/建议、memo 单测与集成、压缩守卫（含内部消息排除）、截断策略、幂等、JSON 注记、exec 头、SubAgent 契约、prompt 顺序/密度/门控、轨迹 fixture、外部审查回归）；`cargo fmt --check`、`cargo clippy --all-targets`、TUI 92 用例与 feature-matrix 全部通过。
## v0.3.1 (2026-08-04)

### Edit 工具稳定性（修复与改进）

- **Hashline tag 溯源强化**：unknown/stale 错误现在报告当前内容 hash、锚点上下文与明确恢复指引，禁止编造 tag 或跨 session 复用；成功 Edit 返回的 `[PATH#TAG]` header 被记录为可复用来源（`record_edit` / `is_edit_result_tag`），stale 恢复失败时直接提示复用该 header 重试。
- **Edit 输出完整进入模型上下文**：新 tag、`firstChangedLine` / `linesAdded` / `linesRemoved`、warnings、diff 与 artifact 引用（size-bounded）同时进入 UI 与 conversation，下一轮编辑可直接校准行号与 tag；删除/移动操作的输出同步增强。
- **软 no-op 升级与原子批处理**：同一 payload 连续 3 次无变更升级为硬错误；批处理中任一 section 为 no-op 时整批不提交。
- **信号误报修复**：正则错误模式检测仅对命令类工具（`ToolResultKind::Command`）生效，消除 Read/Glob/Grep/Edit 内容中的 `timeout`、`error[E0425]` 等字样产生的虚假 ToolError/CompileError 信号与信念污染。
- **引导强化**：hashline_edit 工作流 prompt 增加 `<critical>`（Edit 后取新 header、stale 立即重读）与 `<anti-patterns>`（禁止空范围 PUT、禁止改写 keeper 行、禁止编造 tag 等）；Edit 工具描述同步更新。
- **回归测试**：新增连续编辑、移动、删除、artifact 落盘、mismatch 恢复、no-op 升级与信号 gate 等 10 个用例（Rust 全量 539 通过）。

## v0.3.0 (2026-08-03)

### mink-server：Server 与 Web 前端（全新）

- **mink-server**：单二进制 Web 工作区服务器——REST + SSE API（会话管理、conversation/plan/todo/artifacts/files、`/stream` 实时事件流）、Session registry 与锁协议、turn 超时保护；与 TUI/CLI 共享 `~/.mink/projects` 会话布局。
- **前端嵌入**：`build.rs` 自动构建 web 产物并嵌入二进制（单文件分发）；`MINK_SERVER_DEV_WEB=1` 回退磁盘产物用于开发迭代；默认读取 `~/.minkrc`。
- **Web 前端**：单栏对话优先布局（顶栏面包屑、实时指标行、状态徽标）；上下文面板（计划/Todo/Artifacts/用量/文件）、文件预览（Markdown + 代码着色）、会话抽屉、空状态工作台、Home；Edit 卡片结构化渲染（anchored/unified diff，实时流 input 透传）；移动端适配（字母指标、顶栏换行、面板合并）。

### Edit 工具协议重构（Breaking）

- 输入协议从 `@path#tag + replace/insert/delete/append` 迁移至 `[PATH#TAG] + PUT/CUT/REM/MV`：单 `input` 参数、指令语义单一（替换/插入/删除/移动）、fail-closed（过期 tag 明确拒绝并提示重读）、structural-closer 安全保护，旧格式不再兼容。

### 其他变更

- **`--version` 与 git hash provenance**：`mink --version` 与 `mink-server --version` 现在输出语义化版本号与构建 git hash（工作区有未提交改动时附 `-dirty` 标记），便于定位二进制来源（`crates/mink-cli/build.rs`、`crates/mink-server/build.rs`）。


### 测试

- E2E 14 用例（真实浏览器 + 真实后端：布局几何/组件交互/数据渲染/实时广播/滚动状态机/移动端）；vitest 44；Rust 全量回归。

---
## v0.2.0 (2026-07-30)

### 工具选择统一与 Web 工具移除（Breaking）

- **删除** `WebSearch`、`WebFetch`、`Read http(s)://`、URL artifact cache 及全部 Web 配置和提示词。Agent JSONL 协议升至 v2，旧工具策略字段作为未知字段直接拒绝，不兼容 v1。
- **`enabled_tools` 成为唯一工具选择入口**：删除工具级 `disable_*`、sandbox `allow_bash` / `allow_python` / `allow_sub_agent`、`sandbox_python.enable` 等字段。CLI、TOML、Rust API、Agent JSONL 与 Python SDK 共用同一 `enabled_tools` 合同。`PythonSandbox` 必须在该列表中显式列出才进入 surface。
- **Plan 类型化命令**：新增 `PlanDraft` 和独立 `PlanStore`。草稿/确认/清理由类型化命令驱动，状态转换使用同目录原子替换。已确认计划拒绝新的草稿写入。`<current-plan>` 从 immutable prefix 移入逐请求动态 system state，确认后立即生效。PlanConfirm/PlanClear 的压缩请求经过 `TurnCompactor` 同轮守卫，失败不再被静默吞掉。
- **Todo 持久化工作流**：从上下文内 checklist 改为 `todos.json` 持久化。`TodoRead` / `TodoWrite` / `TodoAdvance` 三个独立工具各使用类型化参数和 revision + 稳定 ID 防止 stale write。新增 `atomic_file.rs` 提供同目录原子写入。成功变更后向 conversation 尾部追加增量事件和紧凑 active 投影；恢复或压缩丢失 revision 时自动同步。新增轻量进度守卫（同一 active batch 长时间无转换或模型准备结束时最多提醒一次）。新增 `reconcile_todo_state()` 在每次 LLM 请求前校验 todo revision 一致性。`ToolOutcome` / `ToolRunResult` 扩展 `plan_command`、`state_metadata`、`presentation`、`success`、`result_kind`、`needs_finalization` 等字段。Todo prompt 按 inspect / structure / progress 语义能力组合加载。

### TUI — 结构化 Full / Inline 双模式

- 原单 TUI projection 拆分为共享结构化 transcript reducer + 两种终端 surface：**Full 模式**（交互式全屏应用内 transcript，鼠标滚轮、可逆折叠、卡片点击）和 **Inline 模式**（渐进写入原生 scrollback，scrolling region 避免 viewport 重绘，自动折叠后不可展开）。
- 工具调用/结果按 ID 合并，携带 `ToolResultKind`、成功状态、Plan/Todo presentation 和 artifact 元数据。
- 新增结构化 Plan / Todo / Artifact / SubAgent 详情页，按实际内容宽度折行。新增 `/plan`、`/todos`、`/artifact ID`、`/sub-agent ID` 四个 slash 命令。
- Inline 模式下详情页临时切换 alternate screen，返回时恢复同一个 terminal 对象。
- `ToolResultDisplay` / `ToolCallDisplay` 扩展 `tool_use_id` 和 presentation 字段；`Display` trait 新增 `render_tool_result_presented()` / `render_tool_call_detail()`。`AgentEvent` 扩展 `billing_turn_id`、`usage`、`presentation`、`artifacts`、`plan_presentation` 字段；事件日志序列化同步更新。
- TUI 实时 signal 与 session replay 经过同一个 reducer；Plan/Todo 详情从 `plan.draft` / `plan.md` / `todos.json` 恢复。
- 启用 ratatui scrolling-regions feature。Inline 只提交连续且 sealed 的 transcript。

### 其他变更

- 内置技能 `pre-code-check` 和 `verification` 的 prompt 调整为 provider 无关描述。
- CLI 参数解析增加泛型 TOML 列表值处理。
- Sub-coordinator 允许 `needs_finalization` 跳过已 finalize 的结果。
- `ArtifactManager` 的 `index` 路径改为公有方法；`PlanStore` 增加 `pending_confirm()` 查询。
- 更新架构、使用、设计、TUI 和工具参考文档。

## v0.1.15 (2026-07-25)

### Tool capabilities

- 新增 `ToolCatalog` 和 `ModelToolSurface`，统一解析工具 schema、白名单、禁用开关、approval、agent 角色、文件系统后端和编译 feature 可用性。
- 新增与具体工具名解耦的语义能力模型，支持 provider 优先级、替代 provider、参数级使用范围、硬依赖和受约束的前向求值。
- 工具组合工作流根据解析后的能力集合确定性加载；不可用工具不再出现在模型 schema、工具提示词或组合工作流中。
- `ToolRunner` 在真正执行前再次校验 resolved model tool surface，阻止模型或修复流程调用因角色、后端等原因未暴露的工具。

### Prompt architecture

- 将 system prompt 重构为结构化 `PromptDocument`，分离 core、工具片段、能力工作流、外部 instructions、MISSION 覆盖和 session state。
- 工具说明和组合约束改为按需加载，覆盖 anchored edit、search-then-inspect、Python 路由、专用写入路由、计划、Todo 和 SubAgent。
- 生成阶段校验 prompt 中的工具引用和工作流依赖，避免提示词引用当前 session 不可调用的工具。
- MISSION 使用明确的 section contract：只允许覆盖白名单 core section，runtime 保留 section 必须 fail closed，不保留旧格式兼容分支。

### Recovery and skills

- Signal Recovery 根据 resolved capabilities 渲染当前可用的检查 provider，并将 focused verification 与普通 Bash 执行、安全检查及误用拦截解耦。
- selected skill 正文不再依赖 `Read` 工具；只有解析出 `ResourceRead` 能力时才展示 skill/rule 索引和 `skill://` 子资源提示。
- 集中 approval 判定和 runtime guidance，清理旧 prompt 拼装逻辑及不再使用的 skill helper。

### Documentation and tests

- 更新架构、设计、使用、工具、信号系统和 agent 文档，新增工具能力、提示词解耦与自由组合的正式设计文档。
- 新增工具面组合不变式、能力解析、prompt 引用、MISSION 边界、恢复策略、执行门禁和 skill 资源提示测试。

## v0.1.14 (2026-07-16)

### Context and sessions

- 上下文压缩改为非破坏式投影：`conversation.jsonl` 完整追加保留，`context-state.json` 持久化活跃边界和摘要。
- 压缩统一使用 LLM 摘要，阈值、响应预留、热尾部和摘要输出预算改为显式配置；摘要作为动态消息保持 immutable prefix。
- 新增可开关的摘要输入降噪：保留用户与 assistant 文本，删除 thinking，压缩工具参数和结果并提取错误证据。
- Agent JSONL 和 Python SDK 补齐上下文窗口及压缩参数，并在 runtime 启动时校验参数组合。
- 正常 turn 只缓存活跃历史后缀；压缩提交后裁剪冷历史缓存，恢复时流式解析 JSONL 并只保留活跃消息。
- Provider context overflow 在无可见输出且本轮尚未压缩时，最多执行一次 LLM 压缩和一次重试。
- 新增从 `conversation.jsonl` 生成的有损 `session://current/history` transcript，并支持通过 registered-resource `Grep` 定位；thinking 和完整工具输出仍需读取原始 JSONL 或 artifact。
- SubAgent fork 在 runtime 初始化前克隆完整 session 状态；artifact 从已有索引恢复序号并禁止覆盖继承正文。

### Resources

- `skill://<name>/<relative-path>` 支持读取文件系统技能的子资源文件（如参考文档），路径经过规范化、真实路径检查和遍历防护。

### Tools

- 本地搜索改进：Glob/Grep 在工作区中排除无关目录的行为优化，减少误报和不必要的结果截断。
- `tool_result_max_bytes` 限制在注册资源搜索中也生效，避免大型 resource 内容溢出。

### Refactor

- 移除过度抽象的 infrastructure trait：`SafetyApprover`、`ContextFileProvider`、`RuleProvider`。
- 内联小文件：`agent/signal_mode.rs` → `config.rs`，`runtime/llm.rs` → `runtime/mod.rs`。
- `plan_actions.rs` 保持独立文件。
- 更新文档中 `agent/signal_mode.rs` 的文件路径引用。

## v0.1.13 (2026-07-07)

### Features

- **OpenAI-compatible 请求扩展参数** — 默认 OpenAI-compatible backend 支持 `openai_tool_choice` 和 `[openai_extra_body]`。
  - `openai_tool_choice` 可配置 `auto` / `none` / `required` 或 JSON 对象，用于兼容标准 Chat Completions 工具选择策略。
  - `[openai_extra_body]` 可透传兼容端点的模型参数、采样参数、结构化输出参数和嵌套扩展字段。
  - `openai_extra_body` 不允许覆盖 `model`、`messages`、`stream`、`tools`、`tool_choice`、`max_tokens` 和 `max_completion_tokens`，避免破坏 agent 协议核心字段。

### Rust API

- `AgentOptions` 新增 OpenAI-compatible backend 便捷配置方法：
  - `with_openai_reasoning_effort()`
  - `without_openai_reasoning_effort()`
  - `with_openai_include_usage()`
  - `with_openai_token_param()`
  - `with_openai_tool_choice()`
  - `with_openai_extra_body()`
- `OpenAiCompatibleBackend` 新增 `with_tool_choice()` 和 `with_extra_body()`，用于直接配置内置 backend。

### Fixes

- `tool_choice` 现在只会在本次请求实际包含 `tools` 时发送，避免压缩、禁用工具或纯文本请求携带孤立 `tool_choice` 被兼容端点拒绝。
- OpenAI-compatible SSE reasoning 字段会过滤模型额外输出的 `<think>` / `</think>` 标签，避免私有化部署或兼容端点把 reasoning 闭合标签直接渲染到终端。
- 保持 `OpenAiCompatibleOptions` 公开结构体字段不变，避免破坏外部使用 struct literal 构造 options 的代码。

### Docs

- 更新 `.minkrc.example`、README、`crates/mink-core/README.md`、`docs/start/quickstart.md`、`docs/concepts/runtime.md` 和 `docs/concepts/architecture.md`，补充 OpenAI-compatible 参数配置、嵌套 extra body 示例和 Rust 嵌入式 builder 用法。

### Tests

- 新增测试覆盖 OpenAI-compatible extra body 合并、reserved key 保护、无工具请求不发送 `tool_choice`、runtime builder 配置转换和 reasoning effort 禁用。

## v0.1.12 (2026-07-01)

### Features

- **可注入 LLM backend** (`mink::runtime::LlmBackend`) — Rust 嵌入式场景可替换默认 OpenAI-compatible HTTP client，接入私有化部署、内网网关、厂商 SDK 或非 HTTP transport。
  - `AgentOptions::with_llm_backend()` 将自定义 backend 注入现有 agent 循环，不复制 turn 执行逻辑。
  - `LlmRequest` 暴露解析后的真实模型名、请求别名、system prompt、messages、tools、timeout、OpenAI-compatible options 和取消状态。
  - `LlmEvent` 保留 text、thinking/reasoning、tool call、stop 和 usage 事件，供自定义 backend 流式返回。
  - `examples/custom_llm_backend.rs` 提供无网络 backend 示例。
- **自定义模型名与别名** — `flash` / `pro` 继续作为 CLI 别名；任意模型名未命中别名时原样传给 backend。`model_aliases` 可覆盖私有模型等级。
- **OpenAI-compatible client 防护增强** — 请求失败保留 attempt count 以便 usage accounting，失败且 provider 未返回 usage 时记录 unreported usage，提交 provider 前清理孤立 tool call。
- **Runtime event / stream 收敛** — runtime streaming 和子代理协调在嵌入式与 CLI 路径中保持 final outcome、状态映射和子代理 usage 传播一致。

### Tools

- **本地搜索对齐 ripgrep 语义** (`tools/search.rs`)
  - `Glob` 改用 ripgrep 的 `ignore::WalkBuilder` 和 override glob 语义，对齐 `rg --files -g <pattern>`，不依赖外部 `rg` 二进制。
  - `Grep` 改用 `grep-regex`、`grep-searcher` 和 `grep-printer`，对齐 `rg -n/-C -g` 风格输出和 regex 行为。
  - 本地搜索无结果时返回空输出，和 rg 保持一致；结果数和字节上限仍会追加明确截断诊断。
- **VFS 搜索边界清理** (`tools/vfs.rs`)
  - 移除 core 内重复的虚拟搜索 helper 实现。
  - 注入的 `ReadOnlyFileSystem` 后端自行实现 `glob` / `grep` 搜索逻辑，并负责遵守 `max_files` / `max_results`。
  - core 保留 VFS trait、请求/结果结构、请求校验、路径规范化、结果格式化和 100KB 输出保护。
  - `examples/redb_vfs.rs` 将后端搜索逻辑移动到示例 adapter 内部。

### Dependencies

- Workspace 保持 Rust edition 2024；升级后的依赖集合要求 Rust 1.94+。
- 升级主要依赖：`reqwest 0.13`、`wasmtime 46`、`wasmtime-wasi 46`、`axum 0.8`、`rustyline 18`、`sha2 0.11`、`similar 3`、`toml 1.1`、`redb 4`。
- 新增 ripgrep 组件依赖：`grep-printer`、`grep-regex`、`grep-searcher`。
- 适配 `reqwest 0.13` feature：`rustls`、`query`、`form`；WASI preview1 import 迁移到 `wasmtime_wasi::p1` / `p2::pipe`。
- 为 `sha2 0.11` digest 输出新增显式 SHA-256 小写十六进制格式化 helper。

### Docs

- 更新 README、`crates/mink-core/README.md`、`docs/start/quickstart.md`、`docs/concepts/runtime.md`、`docs/concepts/architecture.md` 和 `docs/reference/tools.md`，同步自定义 LLM backend 注入、模型名直传、VFS 后端职责、rg 风格搜索行为、依赖要求和构建用法。

### Tests

- 新增和更新测试覆盖：模型别名解析、自定义 backend 流式/失败行为、runtime SDK 映射、子代理协调、rg 风格 Glob/Grep 行为和 redb VFS 后端职责。
- 已通过 `cargo fmt --check`、`cargo check --workspace --all-targets --all-features`、`cargo test -q`、`cargo test -q --all-features` 和 Python WASI sandbox 慢测。

## v0.1.11 (2026-06-26)

### Features

- **Read-only VFS hooks** (`tools/vfs.rs`) — 可注入的同步只读文件系统后端，替换 Read/Glob/Grep 的本地文件访问
  - `VfsScope` 携带 `resource_session_id` 和 `agent_session_id` 双 scope
  - 虚拟 Read 不生成 snapshot，Edit/Write 始终操作本地文件
  - `redb_vfs.rs` 示例：嵌入式 redb 数据库作为 VFS 后端
- **Registered resource & capability views** (`resources/router.rs`)
  - `ResourceRouter` 统一分发 `artifact://`、`skill://`、`rule://`、`session://` 资源
  - `artifact://<id>` 读取被截断的工具输出全文
  - `session://current` 查看当前 session 摘要、stats、messages、artifacts
- **Capability snapshot 系统** (`capabilities/`) — 统一的 skills/rules/context files 快照
  - SkillProvider trait，支持 runtime/filesystem/built-in 三级 skill 发现
  - `skill_discovery_policy`：Defaults / RuntimeOnly / ExplicitOnly
  - 内联 skill、SDK 协议 `inline_skills` 字段
  - Context files（AGENTS.md / CLAUDE.md）和 Rule 资源读取
- **Session title 自动生成** — 交互/TUI 模式下自动从首条用户输入生成 title
  - 退出时 (`auto_set_session_title`) 从首条用户输入生成 title 并写回 session.json
  - `--list-sessions` 时惰性补全 (`resolve_session_title`)：无 title 时从 `conversation.jsonl` 取首条 user 消息
  - 只写 `title` 字段，其他字段不变
- **Exit 消息显示 alias** — 退出提示优先读取 `session.json` 的 `alias` 字段
- **CJK 对齐修复** — `--list-sessions` 的 ALIAS/TITLE/UPDATED 列用 `unicode-width` 计算显示宽度
  - `unicode-width` 从 TUI 选装升级为非可选依赖
- **Python SDK 增强** (`mink_agent/`) — `inline_skills`、`skill_discovery_policy`、`resource_handlers`、`session_layout` 选项
- **SubAgent VFS scope 继承** — 子代理继承父 session 的 `resource_session_id`

### TUI

- **文件选择器优化** — 扫描深度统一为 1（直接子目录），隐藏文件过滤，评分算法重写
  - 隐藏文件：查询不以 `.` 开头时不显示 `.git/` 等条目
  - 精确匹配 (1200) > 前缀匹配 > basename 包含，目录优先排序
  - `./` 和 `./.` 前缀正确处理隐藏文件发现
  - Enter 确认选择并关闭、Tab 确认选择并保持打开（便于逐级进入目录）

### API Changes

- `AgentOptions` 新增 `with_session_layout`、`with_skill_providers`、`with_resource_handler`、`with_runtime_skill`、`with_skill_discovery_policy`、`with_selected_skills`、`with_first_prompt` 等方法
- `SessionPolicy` 新增 `UseOrCreate` 变体
- `SessionInfo` 新增 `session_ref`、`artifacts_dir`、`summary_path`、`usage_path`、`plan_path`、`plan_draft_path` 字段
- `TurnOutcome` 新增 `session`、`usage`、`usage_records` 字段

### Docs

- 新增 `crates/mink-core/README.md`（库 API 文档）
- `docs/concepts/architecture.md` 重写运行时分层、模块索引、执行流程
- `docs/concepts/runtime.md` 新增 Session、VFS、Capability、SDK Protocol 章节
- `docs/start/quickstart.md` 更新 session 布局、资源读取、SDK 协议、工具参考
- `docs/reference/tools.md` 更新 Read/Glob/Grep 参数说明、VFS 行为

### Refactor

- `src/skills.rs` → `src/capabilities/` 模块化拆分
- `src/tools/file.rs` 重构：Read path selector 抽取为 `resources/selector.rs`

## v0.1.10 (2026-06-20)

### Features

- **Token 用量与费用统计** (`session/usage.rs`) — 统一的 `UsageJournal`/`MeteredStream` 采集 LLM 请求级 Token 和费用
  - 新增 `billing_turn_id` 生命周期，覆盖 Agent 调用、自动压缩和子代理
  - `TurnOutcome.usage`（`UsageSummary` 汇总）和 `usage_records`（`Vec<UsageRecord>` 明细）对外暴露
  - `SessionInfo.usage_path` 指向 `usage.jsonl`，可自行读取完整历史
  - `price_usage()` 通过 `ModelTier::price_input/output/cache_read_per_m()` 纳元整数运算，消除双重定价
  - `OpenAIParser` 解析 `cache_creation_input_tokens`（兼容直接字段和 `prompt_tokens_details.cache_creation`）
  - `Event::UsageUnavailable` 协议变体，区分 provider 未返回 usage 与 usage=0
  - SubAgent 共享父 session 的 `UsageJournal`，无需额外 rollup

### TUI

- **移除内容区边框与 Border 切换** (`Ctrl+T` 快捷键删除)
  - 改用稳定水平/底部 padding，便于终端文本选中
  - 删除 `theme::border()` / `streaming_border()` 和 `show_borders` 状态
- **模型标签同步** — TUI 启动、模型切换和 turn title 刷新时保持活跃模型标签一致
- **修改 diff 格式化方式** — 引入 `is_diff_eligible()` 工具白名单，仅在 Edit/Bash/Python/PythonSandbox 的输出上按 diff 语法高亮渲染
  - Read 等结构化输出工具排除，避免 YAML front matter 等文件内容误染 diff 颜色
  - `is_diff_like` 改为全文扫描（白名单已确保安全），不再依赖前 5 行启发式

### Editor Workflow

- **Write 工具失效旧 snapshot** — 写入文件后自动 invalidate 对应 snapshot，后续 Edit 用旧 tag 时提示未知 tag
- **Edit 错误上下文** — snapshot 未知、未覆盖或行 hash 不匹配时在错误信息中输出 `Current context:` 锚点行
- **Edit 后返回新 anchor** — 成功的 Edit 返回 `@path#TAG` header 和修改区域附近行号，方便立即跟进
- **`old_string/new_string` 显式拒绝** — 使用旧参数时提示改用 Read+patch 流程

### Session & Compaction

- **Compaction 复用 AsyncLlClient** — `run_summary_call()` 改用 `AsyncLlClient::stream_request()`，移除独立 HTTP client 和 `send_summary_request()` 方法
- **Compaction 采集 usage** — 压缩生成的 LLM 请求也经过 `MeteredStream`，usage 记入同一 `usage.jsonl`
- **移除 `CompactionEngine` 死代码** — 删除 `_client` 参数和 `is_retryable_compaction_status()`

### Docs

- `docs/reference/usage.md` 新增 Token 用量与费用章节，覆盖 `UsageSummary`、`TokenUsage`、定价模型和 Rust/Python/CLI 多端代码示例
- `docs/concepts/architecture.md` 新增 `session/usage.rs` 模块，数据流增加 MeteredStream 采集和 `OrchActor::finish_usage()` 汇总
- `crates/mink-core/README.md` 补充 `billing_turn_id`/`usage_records` Rust 嵌入示例
- `docs/reference/tools.md` 更新 Edit 工具描述，对齐 Read+patch 流程
- `docs/concepts/runtime.md` 更新 anchored Edit 设计说明

### Tests

- 446 tests passed (+3 新: cache_creation 解析、+ 回归测试覆盖) — 相比 v0.1.9 的 443 passed

## v0.1.9 (2026-06-14)

### Features

- **Rust 库 API** — 新增 `mink::runtime` 公共模块，暴露 `AgentRuntime`、`AgentEventStream`、`AgentOptions` 等核心类型
  - `run_turn()` / `stream_turn()` / `shutdown()` 完整生命周期
  - 8 个 mock LLM 集成测试、14 种 Display→AgentEvent 覆盖测试
- **Hidden-worker Web API 示例** — `examples/web_api.rs`，axum + 进程沙箱 + 异步任务队列

### SDK & Protocol

- **Session 布局支持** — 引入显式 `SessionLayout`，支持 project-scoped / home-scoped / isolated 三种路径策略
  - CLI 和 bare `mink-core` 保持原 project-scoped 行为
  - Python SDK 默认为 home-scoped
  - Rust `AgentOptions` 默认 isolation session root
- **工具过滤覆盖率提升** — `ToolConfig::filter_tools_json` 单一路径
- **SDK JSONL success 兼容性测试** — `final_from_outcome` 字段契约

### Refactor

- **Workspace 拆分** — 将 Rust runtime 移入可发布的 `mink-core` crate，UI 层移入 `mink-cli` crate
  - 根 manifest 转为 workspace，二进制名和 CLI 行为不变
  - `mink-core` 可通过 crates.io 独立发布（无终端 UI 依赖）
  - `crates/mink-cli` 拥有 `mink` 和 `mink-core` 二进制目标
- **运行时边界精炼** — Runtime 上下文构造在主 runtime 和子代理间共享，单次 CLI 执行走 `AgentRuntime::run_turn`
- **清理过时代码** — 删除 `ensure_workspace_write`（沙箱已处理文件限制）、移除 3 个关联测试、删除遗留辅助代码

### Fixes

- macOS 沙箱写入白名单修复：支持自定义 `MINK_HOME`，无需放通整个 `HOME`
- 沙箱路径规范化修正（sandbox-exec subpath rules）
- Session 恢复/继续时路径解析修复

### Docs

- `AGENTS.md`、`ARCHITECTURE.md`、`DESIGN.md`、`README.md` 更新
- 更新 Python SDK 文档，记录 SessionLayout 语义和包发布说明

### CI & Build

- 新增 workspace 构建矩阵（`make feature-matrix`）
- Python wheel 构建器更新为 `-p mink-cli --bin mink-core`
- 新增 `sdk-bin` feature 控制 SDK 二进制目标
## v0.1.8 (2026-06-12)

### Features

- **搜索参数可配置** — Glob/Grep 最大文件/结果数通过 `max_search_files`/`max_search_results` 参数控制
- **Agent 启动路径优化** — `--agent-jsonl` 跳过 `.minkrc` 文件 I/O；Mission 内容通过 stdin JSONL 直接传递，消除临时文件
- **按需裁剪** — `wasmtime`/`wasmtime-wasi` 通过 `python-sandbox` feature-gate 按需编译，`--no-default-features` 可缩小二进制体积
- **工具白名单 `enabled_tools`** — 按任务类型裁剪 system prompt 中暴露的工具列表

### SDK

- **SDK 二进制拆分** — Python SDK 打包 no-TUI `mink-core` 替代完整 `mink` 二进制，降低分发体积
- **SDK streaming 控制** — 新增 `stream_events`/`verbose` 参数，`AgentStreamEvent` 归一化事件协议，`raw_stream()` 公开为公共 API
- `max_search_files`/`max_search_results` 通过 `SandboxConfig` 暴露

### Refactor

- **工具过滤统一到配置层** — 合并 `filter_disabled_tools` + `filter_enabled_tools` 为 `ToolConfig::filter_tools_json` 单一路径
- **`TOOL_DISABLE_MAP` 从 `prefix.rs` 移到 `config.rs`**
- **PythonSandbox 重构** — CPython WASI 沙箱逻辑重构（`src/tools/sandbox_python.rs`）

### Config

- 新增 `max_search_files`（默认 5000）、`max_search_results`（默认 1000）配置项，支持环境变量覆盖
- `.minkrc.example` 重构，分组对齐 Python SDK 配置风格

### Fixes

- **PythonSandbox** — 修复路径权限、`os.chdir` 注入、WASI 文件系统隔离等问题
- **SDK** — 修复 wheel 构建中二进制路径和包名不一致问题

## v0.1.7 (2026-06-09)

### Features

- **TUI 文件选择器** — 新增 Tab 路径补全、父目录入口和沙箱感知过滤 (`src/tui/file_picker.rs`)
- **TUI 任务完成通知** — 新增任务完成/失败通知链路，兼容 macOS 系统通知，接入用户输入与 compact 流程

### Refactor

- **精简 CLI 参数** — 移除 11 个中低频 CLI 参数，改为 `--config <toml>` 统一传递
  - 涉及参数：max-tokens、max-turns、max-context、tool-timeout 等
  - 对齐 Python SDK 的配置构建方式，统一走 TOML 通道

### CI & Build

- **新增 FreeBSD CI 构建目标** (`x86_64-unknown-freebsd`)
- **修复 FreeBSD CI** 包名和 release 版本

### Tests

- **测试加速** — 标记 25 个 PythonSandbox 重型测试为 `slow-tests` feature gate
  - 日常 `cargo test` 从 ~120 秒降至 ~5 秒
  - CI 环境通过 `--features slow-tests -- --include-ignored` 全量覆盖

## v0.1.6 (2026-06-09)

### Features

- **PythonSandbox 工具** — 新增基于 wasmtime + CPython WASI 的沙箱 Python 执行环境
  - WASI 级进程隔离：无子进程、无网络、无 C 扩展
  - 完整 CPython 标准库（json/csv/re/math/datetime/xml 等）
  - 通过 `--enable-python-sandbox` CLI 参数或 `.minkrc` 的 `[sandbox_python]` 段启用
  - 默认禁用，避免与宿主 Python 工具混用
  - 支持相对路径和绝对路径（自动注入 `os.chdir`）
  - 通过 `read_dirs` / `write_dirs` 精细化控制文件访问权限
  - 25 个边界测试覆盖

- **hashline patch 解析器** — 用 Tokenizer + Executor 两阶段状态机替换旧手写解析器
  - 修复 markdown 表格行（`|`）导致 Edit 崩溃的问题
  - 非 `+` 前缀 body 行接受并给出警告，而非直接报错
  - 空白行在 hunk body 中正确跳过，不终止收集

### Refactor

- **移除 Python 工具字符串过滤** — 删除 `BLOCKED_PATTERNS`
  - 安全策略不再由工具层承担，交给 OS 进程沙箱处理
  - 宿主 Python 现拥有完整生态访问能力（网络、子进程、C 扩展）
- **Edit 工具内部重构** — 用 hashline 解析器替换旧 `parse_anchored_patch`
- **系统提示词结构优化** — 简化 Read 工具 schema 描述
- **Skill 系统重构** — 统一 skill 发现与读取协议

### Config

- 新增 `[sandbox_python]` 配置段（CPython WASI 沙箱路径和权限）
- 新增 `--enable-python-sandbox` CLI 参数
- 新增 `.minkrc.example` 完整配置示例
- 更新 `.minkrc` 统一为 Mink 格式

### SDK & Protocol

- Agent JSONL 协议优化，支持 single-shot 模式
- SubAgent 调用协议优化
- Session 命名与 Read 资源协议优化

### Fixes

- Agent 停止与超时边界问题
- 工具执行稳定性问题
- Web 工具替换为 DuckDuckGo 实现（无需 API Key）

### Tests

- 470 测试通过（0 failed）
- 新增 25 个 PythonSandbox 边界测试（路径权限、读写隔离、路径穿越、Unicode 路径、stdout/stderr 捕获等）

### Dependencies

- 新增 `wasmtime` 28、`wasmtime-wasi` 28

## v0.1.5 (2026-04-22)

### Features

- **工具协议与资源读取优化** — Session 命名、Read 资源协议走 URL 模式
- 离线的 TUI 操作模式
- TUI 支持 UTF-8 光标和软换行
- `print` 模式输出 ndjson 事件流

### CI & Build

- 完善的 Linux wheel 构建流水线
  - manylinux_2_35 glibc 原生 wheel
  - musllinux_1_2 静态编译 wheel
  - Apple Silicon 原生 wheel
  - 修复 musl 构建 segfault（cargo-zigbuild 替代 musl-gcc）
  - 正确设置 wheel tag（PEP 656）
- Ubuntu 22.04 迁移（glibc 2.35 兼容性）

### Fixes

- **沙箱 work_dir 写入权限修复** — sandbox 内 work_dir 写入权限问题
- **bwrap 缺少 --chdir** — 修复沙箱内 cwd 不正确问题
- TUI 退出流程修复（Ctrl+C 行为）
- 会话恢复逻辑修复

### Config

- 新增 `.minkrc` 配置文件和 `[sandbox]` 配置段
- 新增 `--disable-bash`、`--disable-python`、`--disable-sub-agent`、`--disable-web` CLI 参数
- 沙箱后端支持：nsjail（Linux）、bubblewrap（Linux）、sandbox-exec（macOS）
- 沙箱自举 re-exec 到 sandbox-exec / nsjail / bwrap



## v0.1.2 (2026-03-15)

### Features

- **信号驱动的信念系统** — 自动检测工具执行错误（ToolFailed/ToolError/EditLoop）
  - 滑动窗口信念度计算（拉普拉斯平滑）
  - 低信念注入修正提示 + 恢复首步守卫
  - 低于阈值自动中止执行
  - 可通过 `MINK_SIGNAL_MODE=off` 关闭
- **自适应上下文压缩** — 三级 Tier 压缩，自动摘要，保持上下文在窗口内
- **维修流水线** — Scavenge 回收遗漏工具调用 → Truncation 修复 → StormBreaker 重复调用抑制
- **Session 持久化** — JSONL 格式，`--continue` 无缝恢复
- **SubAgent 子代理** — 隔离或 fork 上下文，并发执行
- **Skill 系统** — 按需加载 skill 文件，不污染后续 prompt
- **自定义提示词** — `--mission` 加载 MISSION.md 文件

### Tools

- Read / Write / Edit（anchored patch）
- Bash / Python（受限）
- Glob / Grep / WebSearch / WebFetch
- TodoWrite / PlanConfirm / PlanClear
- 工具元数据与审批策略（ApprovalTier / ToolResultKind）
- Artifact 持久化（超长工具输出落盘）

### TUI

- 基于 ratatui 的全屏界面
- 消息列表 + 输入区 + 状态栏
- Markdown 子集渲染
- 工具结果折叠 / 子代理详情 / 鼠标点击

### Fixes

- **sandbox reexec 移到 JSON-RPC 解析之前** — 修复 session_id 丢失问题
- **PyPI 发布修复** — 分离 wheel 目录与二进制目录
- 修复 CI Python 包发布流程

## v0.1.1 (2026-03-01)

### Features

- **REPL 模式**（rustyline 行编辑 + TerminalDisplay 同步渲染）
- DeepSeek V4 流式请求（SSE → Event → ToolCall）
- 工具调用执行循环（LLM → Tool → Decision）
- Artifact 持久化（session artifacts 读写）
- CLI 参数解析 + 配置合并（.minkrc / 环境变量 / CLI）
- 危险命令过滤（safety.rs）

### SDK

- Python pip 包发布流水线（GitHub Actions CI）
- 跨平台构建支持（Linux x86 + musl + ARM，macOS ARM）
- Python SDK 基础接口

### TUI

- 初始 TUI 原型
- 多行输入 / Ctrl+C 中断
- Slash command（`/flash`、`/pro`、`/compact`、`/help`、`/exit`）

### Fixes

- 修复自适应超时测试竞态条件
- 修复 ARM64 交叉编译 CI

## v0.1.0 (2026-02-15)

### Features

- 初始发布
- 基本 CLI 参数解析 + 配置加载
- LLM 流式请求基础框架
- Read 工具（本地文件 + URL）
- Bash 工具执行
- Session 管理基础
