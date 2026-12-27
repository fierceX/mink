# 配置参考

> 适用版本：应用线 `v1.0.0-rc.2`（`mink-config` `0.1.2` / `mink-agent` `1.0.0-rc.2`）

Mink 的配置分层优先级、命名端点、CLI/TOML/Server/Python 参数说明与完整字段索引。

## 优先级与合并语义

`~/.minkrc`（用户级）与 `<project>/.minkrc`（项目级）共享同一分组 TOML schema（顶层扁平字段与未知字段均会 fail-fast 拒绝）。

- **CLI 优先级**：`CLI 参数 > --config TOML > 项目 .minkrc > 用户 ~/.minkrc > 环境变量 > 默认值`（例外：`MINK_LIMITS` 仅低于 CLI 参数而高于全部文件层；`MINK_EDIT_*` 与 `MINK_TUI_THEME` 低于全部文件层）。
- **Server 优先级**：`--host > 环境变量 > mink-server.toml > 项目 .minkrc > 用户 ~/.minkrc > 默认值`（环境变量在 user + project 合并后覆盖）。
- **Agent JSONL 隔离**：`--agent-jsonl` 不自动读取用户级或项目级 `.minkrc`，仅应用命令行显式传入的 `--config <toml>`。
- **失败策略**：缺失 `.minkrc` 视为空层；文件存在但不可读或解析失败时 CLI 与 Server 均直接拒绝启动，绝不静默回退默认配置。Rust 宿主可启用 `mink-core` 的 `config-file` feature，经 `mink::config_file::{MinkConfigFile, parse_config_file}` 复用同一解析器。

| 语义类别 | 代表字段 | 未提供 | 显式空值 | 层级合并规则 |
|----------|----------|--------|----------|--------------|
| 标量 `Option` | `model`、`max_tokens`、各类 timeout | 继承上一层/默认 | 拒绝空串 | 后层覆盖（`pick`） |
| 三态列表 | `enabled_tools` | `None` = 默认工具集 | `Some([])` = 禁用全部 | 后层整体替换，不合并 |
| 映射表 | `model_aliases`、`approval`、`openai_extra_body` | 空表 | — | 逐键合并，同键后层覆盖 |
| 子表 | `sandbox`、`sandbox_python` | — | — | 逐字段 `pick` 合并 |

- **容量后缀解析**：`max_context` 与图片字节上限支持 `k`/`m`/`g` 十进制后缀（如 `"500K" → 500000`、`"1M" → 1000000`）。
- **启动前组合校验**：`validate_runtime_config()` 在创建任何 session 文件前校验配置：有限窗口要求 `context_reserve_tokens < max_context`；HTTP、逻辑请求、沙箱与 PTC 超时须可由平台单调时钟表示；PTC 并发上限不得超过平台信号量上限；无效值直接拒绝。

## 命名 Provider 与联网配置

### 命名 Provider

在用户配置（`~/.minkrc`）或显式 `--config` 中定义多个命名端点（项目 `.minkrc` 禁止声明命名端点或设置默认端点）。每个端点独立配置 `base_url`、`model`、凭据（三选一：`api_key`、`api_key_env`、`auth = "none"`），以及独立的 `context`、`generation`、`image`、`tools.exclude_tools` 与 `web` 开关；权限仍由宿主公共配置控制。

```toml
[provider]
default = "hosted"

[web.retrieval]
api_key_env = "MINK_RETRIEVAL_API_KEY"

[providers.hosted]
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"
model = "flash"

[providers.hosted.web]
client = true
native_search = true

[providers.hosted.model_aliases]
flash = "deepseek-v4-flash"
pro = "deepseek-v4-pro"

[providers.local]
base_url = "http://127.0.0.1:8000/v1"
auth = "none"
model = "local-coder"
image_input = "off"

[providers.local.tools]
exclude_tools = ["SubAgent", "RunCode"]

[providers.local.context]
max_context = "128K"
context_reserve_tokens = 16000

[providers.local.generation]
max_tokens = 8192
```

- **解析顺序**：显式指定（`--provider` / HTTP）> 会话已保存值 > `MINK_PROVIDER` > `[provider].default`（仅旧单端点格式存在隐式 default）。
- **安全与隔离**：命名模式下需显式声明别名；`MODEL`、`DEEPSEEK_BASE_URL` 与旧格式凭据不跨端点覆盖；端点 URL 仅允许 HTTP(S) 且禁止内嵌凭据、查询参数与片段；显式配置同名端点整体替换用户定义；CLI `--api-key`/`--base-url` 仅当次生效，重定向带凭据的命名端点时必须同时给出新凭据。
- **检查与选择**：`mink --list-providers` 查看可用状态，`mink --provider local` 选择端点；配置检查与切换不发模型请求，服务不做自动故障转移。

### 网页搜索与读取

单端点使用 `[provider.web]`，多端点使用 `[providers.<name>.web]`，三项默认关闭；宿主顶层 `[web]` 开关缺省或为 `true` 时允许端点启用，为 `false` 时全局禁止。

```toml
[web.retrieval]
base_url = "https://api.deepseek.com/v1/tools"
api_key_env = "MINK_RETRIEVAL_API_KEY"

[provider.web]
client = true
native_search = true
native_read_url = true
```

| 字段 | 说明 |
|------|------|
| `client` | 开启 `WebSearch`、`WebFetch` 及 `/web-search`、`/web-fetch`；走独立 `[web.retrieval]` 服务，受工具选择与审批约束 |
| `native_search` | 在对话请求中声明 `deepseek_web_search`（开启思考模式时采用深度搜索） |
| `native_read_url` | 在对话请求中声明 `deepseek_read_url`，由服务端模型读取最后一条用户消息中的链接 |

原生联网复用聊天端点与凭据（关闭时不重放历史签名；若要在思考模式下保留独立读链行为，可仅开 `native_read_url`）。独立检索仅从用户配置或显式宿主配置读取 `[web.retrieval]`（高优先级整段替换，项目级不可配置），地址为不含凭据/查询/片段的 HTTP(S) URL，按 DeepSeek 协议追加 `/search` 或 `/fetch` 且不跟随重定向；凭据在 `api_key` 与 `api_key_env` 中二选一，缺失时聊天仍可用但独立工具隐藏并报 `RetrievalUnavailable`。参见 [DeepSeek 联网工具](https://api-docs.deepseek.com/zh-cn/guides/web_tools/) 与 [DeepSeek 网页搜索与抓取](https://api-docs.deepseek.com/zh-cn/guides/search/)。

JSONL v3 的 `options.web` 仅能进一步关闭开关；Rust 通过 `with_web_retrieval`、Python 通过 `web_retrieval_api_key` 与可选 `web_retrieval_base_url` 注入检索服务。

### 端点工具排除

```toml
[providers.local.tools]
exclude_tools = ["SubAgent", "RunCode"]
```

仅支持区分大小写的精确工具注册名（拒绝空名、重复、未知名与通配符）。排除 `Read` 须同时排除仍启用的 `Edit`，排除 `TodoRead` 须同时排除 `TodoWrite` 与 `TodoAdvance`。PTC `tool` 模式排除 `RunCode` 会关闭嵌套调用，`exclusive` 模式直接拒绝。

## CLI 参数与环境变量

### CLI 参数

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `PROMPT` | — | 用户输入（位置参数） |
| `-m` / `--model` | `flash` | 模型别名（默认 `flash`/`pro`）或任意 OpenAI-compatible 模型名 |
| `--provider NAME` | — | 选择命名端点 |
| `--list-providers` | — | 列出命名端点与可用状态 |
| `--mission PATH` | — | 加载自定义 `MISSION.md` |
| `--session NAME` | 自动生成 | 按名称恢复或新建会话 |
| `--continue` | — | 恢复当前布局下最近会话 |
| `--list-sessions` | — | 列出所有会话 |
| `--list-skills` | — | 列出可用 skill |
| `--skill NAME` | — | 选择加载的 skill（可重复传入，按顺序去重） |
| `--mcp-config PATH` | — | 显式加载 MCP 配置 JSON |
| `--no-mcp` | `false` | 本次运行禁用全部 MCP Server |
| `--trust-project-mcp` | `false` | 信任并加载 `<cwd>/.mcp.json` |
| `-i` / `--interactive` | auto | REPL 交互模式 |
| `--tui` / `--tui=full` | — | Full TUI |
| `--tui=inline` | — | Inline TUI |
| `--print` | — | Stream-JSON 输出（见[机器协议](protocols.md)） |
| `--agent-jsonl` | — | Agent JSONL v3 协议（见[机器协议](protocols.md)） |
| `--api-key KEY` / `--base-url URL` | env | 覆盖本次启动的 API Key 或端点 URL |
| `--enabled-tools <list>` | 默认集合 | 逗号分隔的精确工具列表；`none` 禁用全部 |
| `--ptc <mode>` | `off` | Python PTC 模式：`off` / `tool`（别名 `hybrid`）/ `exclusive` |
| `--edit-mode <mode>` | `hashline` | `hashline` / `replace`（启动后固定） |
| `--edit-fuzzy-match <bool>` | `true` | Replace 行窗口模糊匹配开关 |
| `--edit-fuzzy-threshold <n>` | `0.95` | Replace 模糊阈值（`0.0..=1.0`） |
| `--edit-enforce-seen-lines <bool>` | `false` | Hashline 是否强制锚点须先经 `Read`/`Grep` 展示 |
| `--config <toml>` | — | 内联分组 TOML 配置字符串 |
| `-v` / `--verbose` | `false` | 详细日志 |

### 环境变量

| 变量 | 默认值 | 说明 |
|------|--------|------|
| `DEEPSEEK_API_KEY` | — | 默认 API 密钥 |
| `DEEPSEEK_BASE_URL` | `https://api.deepseek.com/v1` | 默认 API 端点 |
| `MINK_PROVIDER` | — | 选择命名端点 |
| `MINK_HOME` | `$HOME` | 会话与配置根目录覆盖 |
| `MINK_LIMITS` | — | JSON 格式 OS 沙箱限制 |
| `TOOL_RESULT_MAX_BYTES` | `100000` | 单条工具结果截断与 Artifact 落盘阈值 |
| `FILE_WRITE_MAX_BYTES` | `1048576` | `Write`/`Edit` 写入上限 |
| `MAX_SEARCH_FILES` | `5000` | `Glob`/`Grep` 最大遍历文件数 |
| `MAX_SEARCH_RESULTS` | `1000` | `Grep` 最大匹配结果行数 |
| `LOG_EVENTS` | `true` | 设为 `0`/`false` 关闭 `events.jsonl` |
| `MINK_SIGNAL_POLICY` | `full` | `off` / `evidence` / `state_ops` / `restart` / `full` |
| `MINK_IMAGE_INPUT` | — | 显式图片能力开关：`on` / `off` |
| `MINK_VISION_MODELS` | — | 视觉模型 ID 逗号列表（替换默认，空值关闭） |
| `MINK_EDIT_MODE` | `hashline` | `hashline` / `replace` |
| `MINK_EDIT_FUZZY_MATCH` | `true` | Replace 模糊匹配开关 |
| `MINK_EDIT_FUZZY_THRESHOLD` | `0.95` | Replace 模糊阈值 |
| `MINK_EDIT_ENFORCE_SEEN_LINES` | `false` | Hashline seen-line 守卫 |
| `MINK_CONTEXT_STRATEGY` | `auto_only` | `auto_only` / `fork_curator` |
| `MINK_SKILL_INDEX_BUDGET_CHARS` | 窗口 1%（2000–8000） | 模型可见 skill 索引字符预算覆盖 |
| `MINK_TUI_THEME` | `auto` | `auto` / `light` / `dark` |
| `MINK_KEYBOARD_ENHANCEMENT` | `auto` | `off` 跳过 Kitty keyboard protocol 探测（保留 `Ctrl+J` / `Alt+Enter`） |
| `MINK_GOAL_CHECK` | — | 终端与 Server 共用的固定 Bash Goal 检查命令（超时 60s）；无效时视为未配置，不阻断启动，`GET /goal` 的 `verifier` 返回不可用，且不展示 `/goal verified` |

## 核心子系统配置

### 上下文参数

| 参数 | 默认值 | 说明 |
|------|-------:|------|
| `max_context` | `1000000` | `0` 禁用 auto/preflight 压缩与本地输入预算上限 |
| `context_compact_pct` | `94` | 自动压缩触发百分比（`1..=100`） |
| `context_reserve_tokens` | `64000` | 主响应预留（有限窗口须 `< max_context`） |
| `context_compact_tail_tokens` | `256000` | 压缩后热尾部软目标（`> 0`，按可用空间动态收紧） |
| `context_compact_max_output_tokens` | `8192` | 摘要输出软上限（`> 0`，动态收紧） |
| `context_compact_input_reduction` | `false` | 仅精简摘要请求输入，不改原始历史 |
| `strategy` | `"auto_only"` | `auto_only`（阈值摘要压缩）或 `fork_curator`（选择投影 + 阈值回退） |

机制详见[状态、投影与多模态](../concepts/context.md)。

### LLM 有界恢复（`[recovery]`）与传输超时

- **格式恢复窗口**：`format_window_size`（默认 10，`1..=1024`）与 `format_max_errors`（默认 3，`0 <= K < W`），按 round 计槽；坏参数返回 `ArgumentInvalid`，缺名/重 ID 批次丢弃并反馈内部诊断，`length` 整体废弃，超限以 `format_recovery_exhausted` 结束。
- **暂时故障重试**：`request_max_retries`（默认 3，`0..=16`）控制 408/409/425/429/5xx、连接重置、首事件/idle 超时与损坏流的额外重试次数（1s/2s/4s…上限 10s，尊重 `Retry-After`；401/403 与永久拒绝不重试）。`request_timeout_secs`（可选）限定整次逻辑请求（含重试与等待）总期限。
- **流式与 HTTP 超时**：`llm_first_event_timeout` 覆盖建流 + 首事件总预算（`Retry` 不延长，Ctrl+C 立即可中断）。`[provider].http_timeout_secs`（默认 7200s，`0` 表示不设）为单次物理 HTTP 请求总超时，先于 `request_timeout_secs` 生效，长流式生成建议调大或设 `0`。

### 信号系统（`[signal]`）

`policy` 控制分层响应能力面：`off` 关闭全部信号采集与干预；`evidence` 仅注入 `[trajectory]`/`[detector]` 事实；`state_ops` 增加警告区编辑复核与恢复首步守卫；`restart` 增加策略重启；`full`（默认）包含交互式用户接管。算法阈值、先验、衰减与冷却为内部策略常量，不暴露为配置文件字段。

### 多模态图片输入

视觉能力在启动与模型切换时重新解析并写入 `model-capabilities.json`，优先级为 `显式 image_input > backend 声明（vision_models） > 关闭`（内置默认视觉模型为 `deepseek-v4-flash-vision-exp`）。`[provider.image]` 仅调整已支持会话的限额（默认 600 张/批、16 MiB 单批与单图、16384px 边长、1600 万像素），不把文本会话转为视觉会话。图片采用单次消费投影，重看经 `Read image://sha256:<hex64>` 幂等重新注入；详情见[会话、计划与多模态](../guides/collaboration.md#多模态图片输入)。

### 工具面与审批（`[tools]`）

- `enabled_tools` 是工具面白名单输入；`PythonSandbox` 须显式列出，`RunCode` 需开启 PTC，`SelectProjection` 需 `strategy = "fork_curator"`。在 `mink-server` 下设置白名单时，已注册 MCP 工具默认按严格交集过滤，写入 `"mcp:*"` 可展开全部已就绪 MCP 工具。
- `approval_mode` 支持 `yolo`（默认，全允许）、`write`（允许 Read/Write，阻断 Exec）与 `always-ask`（仅允许 Read），`[tools.approval]` 按工具名配置 `allow`/`deny`/`prompt`（当前无交互审批 UI，`prompt` 在 surface 解析阶段 fail-closed）。
- `tool_timeout` 为未显式传 `timeout` 时的默认值，`tool_timeout_max`（默认 7200s，最低 5s）为硬上限。

### 完整 `.minkrc` / `--config` 示例

```toml
[provider]
model = "flash"
api_key = "sk-xxx"
base_url = "https://api.deepseek.com/v1"
openai_reasoning_effort = "max"
openai_include_usage = true
openai_token_param = "max_tokens"
openai_tool_choice = "auto"
http_timeout_secs = 7200
image_input = "on"
vision_models = ["deepseek-v4-flash-vision-exp"]

[provider.model_aliases]
flash = "deepseek-v4-flash"
pro = "deepseek-v4-pro"

[provider.openai_extra_body]
custom_boolean = true
custom_budget = 8192

[provider.image]
detail = "high"
max_images_per_request = 600
max_image_bytes_per_request = "16M"
max_image_bytes = "16M"

[generation]
max_tokens = 81920
max_turns = 40
llm_first_event_timeout = 60
llm_idle_timeout = 90
llm_wait_heartbeat = 30
log_events = true
output_format = "stream-json"

[context]
max_context = "1M"
context_compact_pct = 94
context_reserve_tokens = 64000
context_compact_tail_tokens = 256000
context_compact_max_output_tokens = 8192
context_compact_input_reduction = false

[tools]
tool_timeout = 600
tool_timeout_max = 600
sub_agent_timeout = 120
max_search_files = 5000
max_search_results = 1000
enabled_tools = ["Read", "Write", "Edit", "Grep", "Glob", "Bash"]
approval_mode = "yolo"
skills = ["python", "debugging"]

[tools.edit]
mode = "hashline"
fuzzy_match = true
fuzzy_threshold = 0.95
enforce_seen_lines = false

[tools.approval]
Bash = "prompt"
Read = "allow"

[signal]
policy = "full"

[recovery]
format_window_size = 10
format_max_errors = 3
request_max_retries = 3
request_timeout_secs = 30

[sandbox_python]
wasm_path = "/path/to/python.wasm"
read_dirs = ["./data"]
max_memory_mb = 256

[ptc]
mode = "off"
backend = "subprocess-python"
timeout_secs = 120
max_timeout_secs = 3600
max_parallel_sub_calls = 8
max_sub_calls_per_minute = 512
```

> `openai_extra_body` 不会覆盖 `model`、`messages`、`stream`、`tools`、`tool_choice`、`max_tokens` 与 `max_completion_tokens`。

## Server 配置

| 配置项 | 环境变量 | `mink-server.toml` | 默认值 |
|--------|----------|--------------------|--------|
| 监听地址 | `MINK_SERVER_HOST`（或 `--host <IP>`） | `[server] host` | `127.0.0.1` |
| 端口 | `MINK_SERVER_PORT` | `[server] port` | `8765` |
| Mink home | `MINK_HOME` | `[agent] mink_home` | `$HOME` |
| 默认模型 | `MODEL` | `[agent] model` / `~/.minkrc` | `flash` |
| 最大并发会话 | `MINK_SERVER_MAX_RUNNING` | `[server] max_running` | `4` |
| 闲置自动关闭 | — | `[server] idle_close_secs` | `1800` |
| turn 超时 | `MINK_SERVER_TURN_TIMEOUT` | — | `7200`（秒） |

- `--host <IP>` 仅接受 IPv4/IPv6 字面量（IPv6 日志显示为 `[::1]:8765`）；对外监听时请自行配置网络访问控制。端口无 CLI 参数。
- 每个会话启动时按项目 `.minkrc` 覆盖用户 `~/.minkrc` 合并，随后再由环境变量覆盖（支持 `MODEL`、`DEEPSEEK_API_KEY`、`DEEPSEEK_BASE_URL`、`MINK_IMAGE_INPUT`、`MINK_VISION_MODELS`、`MINK_SIGNAL_POLICY`、`LOG_EVENTS`、`TOOL_RESULT_MAX_BYTES`、`FILE_WRITE_MAX_BYTES`、`MAX_SEARCH_FILES`、`MAX_SEARCH_RESULTS`、`MINK_EDIT_*`、`MINK_PTC_MODE`、`MINK_PTC_BACKEND`、`MINK_CONTEXT_STRATEGY`、`MINK_SANDBOX_PYTHON_WASM`、`MINK_SANDBOX_PYTHON_STDLIB`、`MINK_ENABLED_TOOLS`）。
- Web/Python 不启用自动 Goal 驱动：Web 仅在显式创建目标时启用驱动，关闭会话后不自动续跑，崩溃恢复出的 active goal 须在界面显式「恢复」。

## Python SDK（`SandboxConfig`）

`SandboxConfig` 汇总会话路径（`mink_home`、`session_layout` 默认 `"home"`、`mission_file`/`mission_content`、`cwd`）、文件系统授权（`read_dirs`/`write_dirs`）、工具与网络（`enabled_tools`/`allow_network`）、沙箱后端（`sandbox_backend = "auto"`，由 Rust `mink-core` 内部处理）、API（`api_key`/`api_url`/`model`）及全部资源/上下文/恢复/PTC/联网参数，完整默认值见下方 [Python 字段索引](#python-字段索引)。

本地调试可通过 `MINK_BINARY=/path/to/mink-core` 覆盖内置二进制。默认发布的 wheel 使用精简 `mink-core`（不含 `PythonSandbox`），需要时可自行构建或交叉编译：

```bash
cargo build -p mink-core --release --no-default-features --features "sdk-bin python-sandbox" --bin mink-core
MINK_SDK_FEATURES="sdk-bin python-sandbox" python scripts/build_wheel.py
```

```bash
rustup target add aarch64-unknown-linux-musl
CARGO_TARGET=aarch64-unknown-linux-musl PLATFORM_TAG=musllinux_1_2_aarch64 \
  python scripts/build_wheel.py
```

## TOML 字段索引

以下字段对应 `crates/mink-config` 分组解析器，所有分组均启用 `deny_unknown_fields`。

### `[provider]`

| 字段 | Rust 解析类型 |
|---|---|
| `default` | `Option<String>` |
| `api_key` | `Option<String>` |
| `base_url` | `Option<String>` |
| `model` | `Option<String>` |
| `model_aliases` | `Option<BTreeMap<String, String>>` |
| `openai_reasoning_effort` | `Option<String>` |
| `openai_include_usage` | `Option<bool>` |
| `openai_token_param` | `Option<String>` |
| `openai_tool_choice` | `Option<serde_json::Value>` |
| `openai_extra_body` | `Option<BTreeMap<String, serde_json::Value>>` |
| `http_timeout_secs` | `Option<u64>` |
| `image_input` | `Option<String>` |
| `vision_models` | `Option<Vec<String>>` |
| `image` | `ImageConfigFile` |
| `web` | `Option<ProviderWebConfig>` |

### `[provider.image]`

| 字段 | Rust 解析类型 |
|---|---|
| `detail` | `Option<String>` |
| `max_images_per_request` | `Option<usize>` |
| `max_image_bytes_per_request` | `Option<String>` |
| `max_image_bytes` | `Option<String>` |
| `max_dimension` | `Option<u32>` |
| `max_pixels` | `Option<String>` |

### `[provider.web]`

| 字段 | Rust 解析类型 |
|---|---|
| `client` | `bool` |
| `native_search` | `bool` |
| `native_read_url` | `bool` |

### `[generation]`

| 字段 | Rust 解析类型 |
|---|---|
| `max_tokens` | `Option<i32>` |
| `max_turns` | `Option<i32>` |
| `llm_first_event_timeout` | `Option<i32>` |
| `llm_idle_timeout` | `Option<i32>` |
| `llm_wait_heartbeat` | `Option<i32>` |
| `log_events` | `Option<bool>` |
| `output_format` | `Option<String>` |

### `[context]`

| 字段 | Rust 解析类型 |
|---|---|
| `max_context` | `Option<String>` |
| `context_compact_pct` | `Option<u8>` |
| `context_reserve_tokens` | `Option<usize>` |
| `context_compact_tail_tokens` | `Option<usize>` |
| `context_compact_max_output_tokens` | `Option<i32>` |
| `context_compact_input_reduction` | `Option<bool>` |
| `strategy` | `Option<ContextStrategy>` |

### `[tools]`

| 字段 | Rust 解析类型 |
|---|---|
| `approval_mode` | `Option<ToolApprovalMode>` |
| `approval` | `Option<BTreeMap<String, ToolApprovalPolicy>>` |
| `enabled_tools` | `Option<Vec<String>>` |
| `skills` | `Option<Vec<String>>` |
| `tool_timeout` | `Option<i32>` |
| `tool_timeout_max` | `Option<i32>` |
| `sub_agent_timeout` | `Option<i32>` |
| `sub_agent_max_depth` | `Option<u32>` |
| `max_search_files` | `Option<usize>` |
| `max_search_results` | `Option<usize>` |
| `edit` | `EditConfigFile` |

### `[tools.edit]`

| 字段 | Rust 解析类型 |
|---|---|
| `mode` | `Option<EditMode>` |
| `fuzzy_match` | `Option<bool>` |
| `fuzzy_threshold` | `Option<f64>` |
| `enforce_seen_lines` | `Option<bool>` |

### `[signal]`

| 字段 | Rust 解析类型 |
|---|---|
| `policy` | `Option<SignalPolicy>` |

### `[recovery]`

| 字段 | Rust 解析类型 |
|---|---|
| `format_window_size` | `Option<usize>` |
| `format_max_errors` | `Option<usize>` |
| `request_max_retries` | `Option<u32>` |
| `request_timeout_secs` | `Option<u64>` |

### `[sandbox]`

macOS `write_dirs`、临时目录与会话存储规则同时覆盖字面路径与真实路径；`backend` 支持 `"auto"` / `"nsjail"` / `"bwrap"` / `"sandbox-exec"` / `"jail"`（FreeBSD）/ `"off"`。`allow_network = false` 仅隔离沙箱内工具网络，Agent 自身 LLM 请求经外层私有 UDS 的 Host LLM Bridge 转发（剥离真实 API Key）；FreeBSD 上 `max_pids` 通过 `rctl maxproc:deny` 生效，`max_memory_mb` 使用 `rctl memoryuse:deny`（需 `kern.racct.enable=1`），但 FreeBSD 15.2 受上游 [Bug 284815](https://bugs.freebsd.org/bugzilla/show_bug.cgi?id=284815) 影响不拦截匿名内存分配，规则可注册并计数但不能作为可靠内存边界。平台边界与 `doas` 配置见[安全边界与故障排查](../guides/security-and-ops.md#进程级-os-沙箱)。

| 字段 | Rust 解析类型 |
|---|---|
| `enabled` | `Option<bool>` |
| `backend` | `Option<String>` |
| `read_dirs` | `Option<Vec<String>>` |
| `write_dirs` | `Option<Vec<String>>` |
| `allow_network` | `Option<bool>` |
| `max_memory_mb` | `Option<u64>` |
| `max_pids` | `Option<u32>` |
| `timeout_secs` | `Option<u64>` |

### `[sandbox_python]`

每个存在的 `package_dirs` 挂载至独立 `/packages/<索引>` 并按序加入 `PYTHONPATH`。

| 字段 | Rust 解析类型 |
|---|---|
| `wasm_path` | `Option<String>` |
| `stdlib_dir` | `Option<String>` |
| `timeout` | `Option<u64>` |
| `max_memory_mb` | `Option<usize>` |
| `read_dirs` | `Option<Vec<String>>` |
| `write_dirs` | `Option<Vec<String>>` |
| `package_dirs` | `Option<Vec<String>>` |

### `[ptc]`

`subprocess-python` 要求 **`python3` ≥ 3.10**（低于 3.10 启动即 fail-closed；macOS 15 系统 `/usr/bin/python3` 为 3.9.6，需通过 `python_executable` 指向 3.10+ 解释器）。

| 字段 | Rust 解析类型 |
|---|---|
| `mode` | `Option<String>` |
| `backend` | `Option<String>` |
| `python_executable` | `Option<String>` |
| `timeout_secs` | `Option<u64>` |
| `max_timeout_secs` | `Option<u64>` |
| `max_parallel_sub_calls` | `Option<usize>` |
| `max_sub_calls_per_minute` | `Option<usize>` |
| `max_output_bytes` | `Option<usize>` |
| `max_message_bytes` | `Option<usize>` |
| `max_pending_calls` | `Option<usize>` |
| `stop_grace_ms` | `Option<u64>` |

### `[web]`

| 字段 | Rust 解析类型 |
|---|---|
| `client` | `Option<bool>` |
| `native_search` | `Option<bool>` |
| `native_read_url` | `Option<bool>` |
| `retrieval` | `Option<RetrievalConfig>` |

### `[web.retrieval]`

仅从用户配置或显式宿主配置读取，详见[网页搜索与读取](#网页搜索与读取)。

| 字段 | Rust 解析类型 |
|---|---|
| `base_url` | `Option<String>` |
| `api_key` | `Option<Secret>` |
| `api_key_env` | `Option<String>` |

### `[tui]`

| 字段 | Rust 解析类型 |
|---|---|
| `theme` | `Option<String>`（`auto` \| `light` \| `dark`） |

## Python 字段索引

`SandboxConfig` 全部字段与默认值（`None` 表示继承 Rust 默认或环境变量）：

| 字段 | 类型 | Python 默认 |
|---|---|---|
| `mink_home` | `Optional[str]` | `None` |
| `mission_file` | `Optional[str]` | `None` |
| `mission_content` | `Optional[str]` | `None` |
| `read_dirs` | `list[str]` | `[]` |
| `write_dirs` | `list[str]` | `[]` |
| `allow_network` | `bool` | `True`（`False` 时仅断工具网，Agent LLM 经 Host LLM Bridge） |
| `enabled_tools` | `Optional[list[str]]` | `None` |
| `edit_mode` | `str` | `'hashline'` |
| `edit_fuzzy_match` | `bool` | `True` |
| `edit_fuzzy_threshold` | `float` | `0.95` |
| `edit_enforce_seen_lines` | `bool` | `False` |
| `skills` | `list[str]` | `[]` |
| `inline_skills` | `list[InlineSkill]` | `[]` |
| `skill_discovery_policy` | `str` | `'defaults'` |
| `python_sandbox_wasm_path` | `str` | `'cpython-wasi/python.wasm'` |
| `python_sandbox_stdlib_dir` | `str` | `'cpython-wasi'` |
| `python_sandbox_read_dirs` | `list[str]` | `[]` |
| `python_sandbox_write_dirs` | `list[str]` | `[]` |
| `python_sandbox_package_dirs` | `list[str]` | `[]` |
| `python_sandbox_timeout` | `int` | `30` |
| `max_memory_mb` | `int` | `1024` |
| `max_pids` | `int` | `64` |
| `timeout_secs` | `int` | `7200` |
| `tool_timeout` | `int` | `7200` |
| `tool_timeout_max` | `int` | `7200` |
| `sub_agent_timeout` | `int` | `1800` |
| `sub_agent_max_depth` | `int` | `1` |
| `llm_first_event_timeout` | `int` | `60` |
| `llm_idle_timeout` | `int` | `90` |
| `llm_wait_heartbeat` | `int` | `30` |
| `max_tokens` | `int` | `81920` |
| `max_turns` | `int` | `200` |
| `max_context` | `int` | `1000000` |
| `context_compact_pct` | `int` | `94` |
| `context_reserve_tokens` | `int` | `64000` |
| `context_compact_tail_tokens` | `int` | `256000` |
| `context_compact_max_output_tokens` | `int` | `8192` |
| `context_compact_input_reduction` | `bool` | `False` |
| `context_strategy` | `Optional[str]` | `None`（`'auto_only'` \| `'fork_curator'`） |
| `max_search_files` | `int` | `5000` |
| `max_search_results` | `int` | `1000` |
| `verbose` | `bool` | `False` |
| `stream_events` | `bool` | `True` |
| `sandbox_backend` | `str` | `'auto'`（`auto` / `nsjail` / `bwrap` / `sandbox-exec` / `jail` / `off`） |
| `sandbox_jail_exec` | `Optional[str]` | `None`（FreeBSD `MINK_JAIL_EXEC` 覆盖） |
| `api_key` | `str` | `''` |
| `api_url` | `str` | `''` |
| `model` | `str` | `''` |
| `provider_http_timeout_secs` | `Optional[int]` | `None` |
| `session_id` | `str` | `''` |
| `session_layout` | `str` | `'home'` |
| `signal_policy` | `Optional[str]` | `None` |
| `format_window_size` | `Optional[int]` | `None` |
| `format_max_errors` | `Optional[int]` | `None` |
| `request_max_retries` | `Optional[int]` | `None` |
| `request_timeout_secs` | `Optional[int]` | `None` |
| `ptc_mode` | `str` | `'off'` |
| `ptc_config` | `Optional[dict[str, Any]]` | `None` |
| `cwd` | `Optional[str]` | `None` |
| `web_retrieval_api_key` | `Optional[str]` | `None` |
| `web_retrieval_base_url` | `Optional[str]` | `None` |
| `web_client` | `Optional[bool]` | `None` |
| `web_native_search` | `Optional[bool]` | `None` |
| `web_native_read_url` | `Optional[bool]` | `None` |
