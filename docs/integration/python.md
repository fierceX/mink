# Python 集成

> 适用版本：PyPI `mink-agent` `1.0.0-rc.2`（预编译 wheel 内置 `mink-core` `1.0.0-rc.2` 二进制）

`mink-agent` 通过内置的精简 `mink-core` 二进制（Agent JSONL v3 子进程协议）在 Python 中调用 Mink，支持流式事件消费与基于磁盘的跨调用会话复用。

1.x 保持 `AgentSession.run`、`stream`、`raw_stream`、`stream_events`、`close` 与 `quick_run` 的公开调用方式。调用方应容忍结果字典增加可选字段。根据 `status` 与 `failure` 处理已返回的终态，进程或协议异常仍需捕获。单个会话拒绝并发运行，`close()` 可重复调用。内置二进制与 SDK 一同升级。

## 安装与最小示例

SDK wheel 已内置无 TUI 的 `mink-core` 二进制，无需单独安装 Rust 工具链：

```bash
# 1.0 RC 为预发布版本，需显式安装
pip install --pre mink-agent
```

### 会话调用

```python
from mink_agent import AgentSession, SandboxConfig

session = AgentSession(SandboxConfig(
    api_key="sk-...",               # 或设置 DEEPSEEK_API_KEY 环境变量
    read_dirs=["src"],
    signal_policy="full",           # off / evidence / state_ops / restart / full
))
result = session.run("scan this repo and summarize")
print(result["text"])
session.close()
```

### 单次快捷调用

```python
from mink_agent import quick_run

result = quick_run("解释这段代码", read_dirs=["/path/to/project"], api_key="sk-...")
print(result["text"])
```

每次 `run()` 启动一个新的 `mink-core --agent-jsonl` 子进程；连续多轮交互通过相同的 `mink_home + session_id` 复用磁盘会话。同一个 `AgentSession` 实例不支持并发调用，并发场景请创建多个实例或在外层排队。

## `SandboxConfig` 核心配置

完整字段索引见[配置参考](../reference/configuration.md#python-字段索引)，常用分组如下：

| 类别 | 字段 | 说明 |
|---|---|---|
| 模型与端点 | `api_key` / `api_url` / `model` | 凭据、端点与模型名 |
| 路径与布局 | `mink_home` / `session_layout` / `cwd` | 会话根目录与布局（SDK 默认 `home`） |
| 文件系统与沙箱 | `read_dirs` / `write_dirs` / `allow_network` / `sandbox_backend` / `sandbox_jail_exec` | 读写目录、工具网络开关（`allow_network=False` 时经外层 Host LLM Bridge 转发 LLM 请求且剥离真实密钥）、沙箱后端（`auto` / `nsjail` / `bwrap` / `sandbox-exec` / `jail` / `off`）与 FreeBSD `mink-jail-exec` 路径覆盖 |
| 工具与编辑 | `enabled_tools` / `edit_mode` / `edit_fuzzy_match` / `edit_fuzzy_threshold` / `edit_enforce_seen_lines` | 精确工具白名单（`PythonSandbox` 须显式列出）与 Hashline/Replace 协议 |
| PTC 与技能 | `ptc_mode` / `ptc_config` / `skills` / `inline_skills` / `skill_discovery_policy` | `off`/`tool`/`exclusive` PTC 开关与技能注入 |
| 提示词与信号 | `mission_file` / `mission_content` / `signal_policy` | MISSION 覆盖（文件或内联二选一）与信号策略 |
| 上下文策略 | `context_strategy` / `max_context` / `context_compact_*` | `'auto_only'`（默认）或 `'fork_curator'`（选择投影 + 阈值兜底）及压缩参数 |
| 网页检索 | `web_client` / `web_retrieval_api_key` / `web_retrieval_base_url` / `web_native_search` / `web_native_read_url` | 独立检索密钥经子进程环境变量传递（不暴露在命令行）；原生联网由独立开关控制 |
| 超时与流控 | `timeout_secs` / `tool_timeout` / `tool_timeout_max` / `sub_agent_timeout` / `llm_*` / `stream_events` | 各层超时与过程事件开关 |

## `AgentSession` API

### `run(prompt, *, extra_options=None, on_event=None) -> dict`

执行一轮任务并返回聚合字典：
- Rust 内核将完整历史只追加写入 `conversation.jsonl`，并通过 `context-state.json` 仅恢复活跃后缀，冷历史留在磁盘。
- 传入 `on_event` 时，每个归一化后的 `AgentStreamEvent` 会同步回调，便于 UI 增量渲染。
- 设置 `SandboxConfig.stream_events=False` 时，子进程仅输出终态 `final`，`run()` 自动回读 `conversation.jsonl` 末条 assistant 消息补齐 `text` / `thinking`，适合无需实时流的长程任务。

| 返回字段 | 类型 | 说明 |
|---|---|---|
| `text` / `thinking` | `str` | 最终回复正文 / 推理过程 |
| `tool_calls` / `tool_results` / `events` | `list[dict]` | 工具调用、工具结果与完整原始 JSONL 事件 |
| `status` / `failure` / `error` | `str \| None` | 终态（`ok`/`failed`/`interrupted`/`max_turns_exceeded`）、稳定失败码与诊断信息 |
| `session_id` / `session_ref` / `home` | `str \| None` | 真实会话 ID、调用引用与实际 `MINK_HOME` |
| `events_path` / `conversation_path` / `artifacts_dir` / `summary_path` / `usage_path` | `str \| None` | 会话产物路径 |
| `billing_turn_id` / `usage_records` / `usage` | `str \| list \| dict` | 账单轮次标识、请求明细与 Token 汇总 |
| `tool_call_count` / `tool_error_count` / `exit_code` / `stderr` | `int` / `str` | 工具计数、进程退出码与原始 stderr |

**终态判定**：`status` 仅采信合法的 `final` 事件。若 stdout 结束前缺少 `final`、状态值非法、或 `status="ok"` 但进程非零退出，均返回 `status="failed"` 并附带受限诊断（保留已收到的过程内容，但不视作成功）；合法的 `failed`/`interrupted` 不会被退出码 0 覆盖为成功。

### 流式接口与生命周期

```python
for event in session.stream_events("解释这段代码"):
    if event.type == "thinking_delta":
        ...
    elif event.type == "answer_delta":
        ...
```

- `stream_events(prompt, *, extra_options=None) -> Iterator[AgentStreamEvent]`：产出归一化事件（`thinking_delta`、`answer_delta`、`tool_call`、`tool_result`、`final`），可通过 `event.to_dict()` 转字典。
- `raw_stream(prompt, *, extra_options=None) -> Iterator[dict]`：产出原始 Agent JSONL v3 事件字典（`stream()` 为兼容别名，优先使用 `stream_events()`）。
- `close()`：清理运行时句柄，磁盘会话目录保留供后续恢复或 `mink trace export` 分析。

**跨轮目标（Goal）边界**：Python SDK 不提供 Goal 管理入口，也不自动驱动恢复出的活跃目标；当目标在会话上处于活跃状态时，独立 `run`/`stream` 调用会返回 `busy`，请通过终端或 Web 工作台管理 Goal（详见[Goal 契约](../reference/goals.md)）。

## 支持平台

Python 运行时要求 **≥ 3.10**。官方预编译 wheel 覆盖以下平台：

| 平台 | 架构 / ABI | 内置沙箱 |
|---|---|---|
| macOS | arm64（Apple Silicon） | `sandbox-exec` |
| macOS | x86_64（Intel） | `sandbox-exec` |
| Linux | x86_64 GNU（glibc ≥ 2.35） | `nsjail` / `bubblewrap` |
| Linux | x86_64 musl（musl ≥ 1.2） | `nsjail` / `bubblewrap` |
| Linux | aarch64 GNU（glibc ≥ 2.35） | `nsjail` / `bubblewrap` |
| Linux | aarch64 musl（musl ≥ 1.2） | `nsjail` / `bubblewrap` |

其他架构（如 FreeBSD amd64）可从源码构建精简二进制（需要 **Rust 1.99+**）并通过 `MINK_BINARY` 指定；FreeBSD 启用沙箱时还需安装 `mink-jail-exec` 并配置 `doas`（或设置 `sandbox_jail_exec` / `MINK_JAIL_EXEC`，详见[快速开始 · FreeBSD 安装与沙箱配置](../start/quickstart.md#freebsd-安装与沙箱配置)与[安全边界与故障排查](../guides/security-and-ops.md#freebsd-jail-沙箱mink-jail-exec)）：

```bash
# Linux / macOS
cargo build -p mink-core --release --no-default-features --features sdk-bin --bin mink-core
export MINK_BINARY="$(pwd)/target/release/mink-core"

# FreeBSD（同时构建并安装 mink-jail-exec）
cargo build -p mink-jail-exec --release
doas install -m 0755 -o root -g wheel target/release/mink-jail-exec /usr/local/bin/mink-jail-exec
```
