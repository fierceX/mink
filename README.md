<p align="center">
  <img src="docs/assets/mink-mark.svg" alt="Mink" width="48">
</p>

<p align="center">
  <a href="https://crates.io/crates/mink-core"><img src="https://img.shields.io/crates/v/mink-core.svg" alt="Crates.io"></a>
  <a href="./LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT licensed"></a>
  <a href="docs/start/quickstart.md"><img src="https://img.shields.io/badge/rust-1.99%2B-blue" alt="Rust 1.99+"></a>
  <a href="https://pypi.org/project/mink-agent"><img src="https://img.shields.io/badge/pypi-mink--agent-blue" alt="Python SDK"></a>
</p>

<p align="center">
  <strong>把 Agent 放进你的系统。</strong>
</p>

mink 是一个 Rust 原生、可嵌入的 AI Agent Runtime。终端、Web 工作台、手机端和你自己的程序用的都是同一个内核——同一套运行时、工具协议、会话与上下文语义。模型走 DeepSeek / OpenAI-compatible API；单二进制，也可以作为库嵌入（`mink::runtime`）。

**[1.0.0-rc.3 发布说明](CHANGELOG.md#v100-rc3-2026-12-29)**　Mink 1.0 第三个候选版本（仅变更应用线：`mink-cli`、`mink-server`、内嵌 Web 工作台、`mink-peer` 与 `mink-relay` 同步推进至 `1.0.0-rc.3`；`mink-core`、`mink-agent` 与各扩展库保持原版本号）：新增多组中继与独立中继管理页、跨设备增量 Upsert 同步与两阶段防自锁确认、Web 与多端聚合通知及一键跳转、以及本机文件定位 / 远端全类型文件下载。历史变更见 [CHANGELOG](CHANGELOG.md) 与[配置参考](docs/reference/configuration.md)。

## 核心特性

- **一个内核，多端复用**：CLI（REPL / TUI）、Web 工作台、Python SDK 与鸿蒙 App 都是 `mink-core` 的外壳；同一份 session 可以在终端发起、浏览器接手继续跑。
- **长任务接着跑**：上下文满了不删历史。选择投影把旧的工具过程折叠成视图，用户指令、计划与最近尾部保留，原历史随时可回读；Plan / Todo / Goal 是显式、可恢复的状态。
- **可靠的编辑与执行**：Hashline / Replace 双编辑模式（Replace 支持渐进式模糊匹配），Bash / Python 执行，超长输出自动落盘为 artifact。
- **进程级隔离**：macOS `sandbox-exec`、Linux `nsjail` / `bubblewrap`、FreeBSD `jail`（`mink-jail-exec`）、Python WASI 沙箱；`allow_network = false` 时工具彻底断网且剥离真实密钥，Agent LLM 请求经外层私有 UDS Host LLM Bridge 转发。
- **每一步都留痕**：每次请求、工具调用、Token 用量与缓存命中可离线导出（Perfetto / OTLP / 单文件 HTML），只读会话目录，不启动 runtime。
- **有界恢复**：会话格式版本、原子写入、中断恢复与离线完整性检查；轨迹证据与编辑复核等信号驱动决策，而不是无限重试。
- **可扩展**：MCP（stdio / Streamable HTTP）、子代理、PTC（`RunCode`），以及独立 crate 形式的 `mink-goal` / `mink-rim` / `mink-trace` / `mink-dag`。
- **可分离式执行与无盘兼容**：`mink-core` 提供 `ToolDispatcher` 异步委托与无 LLM/无会话文件的 `LocalToolExecutor`，支持控制面与执行面分离（Cloud Brain + Local Executor）及 `SessionPolicy::Ephemeral` / `with_local_workspace_discovery(false)` 无盘运行模式。
- **多端互控与会话挂载**：桌面与手机工作台支持局域网零 IP 自动发现与多组自建跨网中继（`mink-relay`）互控，端到端 Ed25519 RPK TLS 1.3；除整机切换外，支持按目录最小权限远程执行（Mode B）与单会话热挂载最多 8 个远端共享目录（Session Mounts），并自动复用目录所在端宿主注入的原生执行后端。

---

## 运行形态

| 形态 | 入口 | 场景 |
|---|---|---|
| 终端 | `mink`（`--tui` / `--tui=inline` / `-i`） | 本地交互、全键盘操作、审批与中断 |
| Web 工作台 | `mink-server`（REST + SSE + 内嵌前端） | 浏览器跟进同一会话、手机与桌面共用、多端互控 |
| 中继服务 | `mink-relay`（独立盲转发二进制） | 个人设备跨网互控的自建 TLS 加密中继（无 `mink-core` 依赖） |
| Rust 库 | `mink-core`（库名 `mink`） | 嵌入自有进程，宿主掌控生命周期、权限与事件流 |
| Python SDK | `mink-agent`（`pip install mink-agent`） | 脚本与批处理，磁盘会话复用 |
| 手机端 | [mink-hmos](https://github.com/fierceX/mink-hmos) | 运行时、Bash、Python 与 Typst 在设备内本地执行 |

---

## 快速开始

> 前置：设置 `DEEPSEEK_API_KEY`（或配置自建 OpenAI-compatible 端点）。从源码构建或嵌入 Rust 库需要 Rust `1.99+`；Web 构建期还需 Node/npm（`apps/web`）；Python SDK 需要 Python ≥ 3.10。

### 1. 终端

```bash
git clone https://github.com/fierceX/mink.git && cd mink
cargo build --release -p mink-cli
export PATH="$PWD/target/release:$PATH"
export DEEPSEEK_API_KEY=sk-...

mink -m flash --tui          # Full TUI；--tui=inline 为原生滚动，-i 为 REPL
mink -m flash --continue -i  # 恢复最近一次会话
```

常用开关：`--provider NAME` 选择命名端点、`--print` 输出 JSON 事件流、`--ptc tool` 开启 PTC、`--edit-mode replace` 切换编辑协议。预编译 Release 包覆盖 Linux（x86_64 / arm64，GNU / musl）、macOS（arm64 / Intel x86_64）与 FreeBSD（amd64，含 `mink-jail-exec`）；FreeBSD 安装与 `doas` 配置见[快速开始 · FreeBSD 安装与沙箱配置](docs/start/quickstart.md#freebsd-安装与沙箱配置)。完整参数见 `mink --help` 与[终端与 TUI](docs/surfaces/terminal.md)。

### 2. Web 工作台

```bash
npm ci --prefix apps/web
cargo run -p mink-server     # 默认 http://127.0.0.1:8765
```

构建期自动对 `apps/web` 执行 `npm run build` 并嵌入二进制（npm 缺失或构建失败会中止编译；无头环境可设 `MINK_SERVER_ALLOW_EMPTY_WEB=1`）。监听地址与端口用 `MINK_SERVER_HOST` / `MINK_SERVER_PORT` 覆盖，跨机部署请先读[安全边界与故障排查](docs/guides/security-and-ops.md)。局域网与自建 `mink-relay` 跨网互控操作说明见[Web 工作台](docs/surfaces/web.md)与[多端互控与中继](docs/surfaces/peers.md)。

### 3. Rust 嵌入

```toml
[dependencies]
mink = { package = "mink-core", version = "1.0.0-rc.2", default-features = false, features = ["runtime"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
anyhow = "1"
```

```rust
use mink::prelude::{AgentOptions, AgentRuntime};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let rt = AgentRuntime::start(
        AgentOptions::new("/tmp/mink-home", ".")
            .with_api_key(std::env::var("DEEPSEEK_API_KEY")?)
            .with_model("flash"),
    )
    .await?;
    let outcome = rt.run_turn("用一句话介绍这个仓库").await?;
    println!("{}", outcome.text);
    rt.shutdown().await?;
    Ok(())
}
```

需要流式事件用 `stream_turn`，需要并发与事件订阅用 `AgentRuntimeHandle`；选项、事件、桥接与失败契约见 [Rust 集成](docs/integration/rust.md)。

### 4. Python SDK

```bash
# 1.0 RC 为预发布版本，需显式安装
pip install --pre mink-agent
```

```python
import os
from mink_agent import AgentSession, SandboxConfig

session = AgentSession(SandboxConfig(api_key=os.environ["DEEPSEEK_API_KEY"], read_dirs=["src"]))
try:
    print(session.run("扫一遍 src 并总结模块职责")["text"])
finally:
    session.close()
```

wheel 内置同版本 `mink-core` 二进制，流式事件与磁盘会话复用见 [Python 集成](docs/integration/python.md)。

### 5. 命名端点

在用户配置或显式指定的配置文件中定义端点。项目级 `.minkrc` 禁止声明或选择命名端点。每个端点独立声明模型、URL 与凭据（`api_key` / `api_key_env` / `auth = "none"` 三选一），会话记住选择并按端点重建能力：

```toml
# ~/.minkrc
[provider]
default = "hosted"

[providers.hosted]
model = "deepseek-v4-flash"
base_url = "https://api.deepseek.com/v1"
api_key_env = "DEEPSEEK_API_KEY"
```

---

## 多端互控

桌面与手机工作台可以互相控制：同一内网自动发现并直连，跨网走自建中继，回到内网自动切回直连。`mink-server` 默认构建已包含设备互控（`peer-lan` + `peer-relay`）。

- **零 IP 启用**：在设备入口（PC 侧栏底部；手机会话标题行、空态顶栏或抽屉底部）打开「设备互控设置…」，勾选「启用设备互控」。服务自动监听全部有效私网网卡并过滤虚拟接口，不需要选择本机 IP；手机只开蜂窝时也能先开启，连入 Wi-Fi 后自动上线。
- **按主机指纹配对**：同子网打开「局域网发现」，在附近设备里申请配对；跨网或跨子网用一次性 `mink-pair-v2` 邀请串（纯本地渲染二维码）。两端核对 8 位数字（邀请配对同时核对主机指纹）后确认；配对后默认不授予控制权，可在确认时一步勾选「同时允许它控制本机」。
- **切换与自动回切**：紧凑设备切换器标明当前目标与路径（`LAN 直连` / `中继已连接`），并为内网候选标注「局域网可达」；从跨网回到同一内网后自动切回 LAN 直连，实时事件流平滑迁移。
- **远程目录执行与会话动态挂载**：除整机控制（`allow_control`）外，可在「设备互控设置…」登记共享目录（支持 `read_only` / `allow_shell`）并单独授权 `allow_remote_exec` 与目录白名单 `allowed_share_ids`——既可在新建项目时选择远端目录运行（Mode B），也可在任意本机会话通过顶栏 `+ 挂载目录` 热挂载最多 8 个其他设备的目录（Session Mounts，模型通过 `MountList`/`MountRead`/`MountExec`/`MountTransfer` 跨设备读写、执行与直传文件，右侧文件树支持多根切换）。目录所在端自动复用宿主注入的 `ShellBackend`/`PythonBackend`/`PtcRuntime`（如移动端原生执行核），严格忽略共享目录内的项目 `.minkrc`。
- **自建中继**：`mink-relay` 是独立二进制，只盲转发端到端 TLS 1.3 加密流，不接触明文会话；支持多组中继自动择优 / 指定优先与 15 秒防自锁确认，未给 `--token` 或 `--allow-peer` 时拒绝启动。

```bash
cargo run -p mink-relay -- --bind 0.0.0.0:8443 --token <密钥> --allow-peer <主机指纹>
```

中继可放在 Nginx / Caddy 的 `wss://` 反代之后，或用 `--tls-cert` / `--tls-key` 自带证书。被控端开启「允许本机被控」后，对方可以查看全部会话、发送任务，并通过工具使用本机的系统权限——只对可信的个人设备开放。完整步骤与安全边界见[多端互控与中继](docs/surfaces/peers.md)。

---

## 长任务：上下文与状态

- **上下文投影**：默认 `auto_only` 在阈值处做摘要压缩；切到 `fork_curator` 后由模型挑选折叠哪些旧过程，视图变短但历史完整落盘，被省略的区间仍可通过 `session://` 回读。机制见[状态、投影与多模态](docs/concepts/context.md)。
- **Plan / Todo / Goal**：计划与待办是带 revision 的持久状态；跨轮目标走独立插件（`mink-goal`），草案确认、独立只读审核、验收门槛与恢复对账都在公开契约里。见[会话、计划与多模态](docs/guides/collaboration.md)与[跨轮目标与 DAG 编排](docs/guides/autonomy.md)。
- **长输出与附件**：超长工具输出写入 artifact，图片与文件走会话附件目录，模型仍通过 `Read` 捕获。
- **中断与恢复**：会话由单个运行时独占写入，恢复时按原始顺序配对工具调用与结果。副作用未知时保留记录供核对，不自动重放。见[恢复与信号](docs/concepts/recovery-and-signals.md)。

切换上下文策略：

```toml
[context]
strategy = "fork_curator"   # auto_only：阈值摘要压缩；fork_curator：选择投影 + 阈值回退
```

## 可观测与诊断

```bash
mink trace export <session_ref_or_dir> --format html -o report.html   # 也可 perfetto / otlp
mink session check <session_ref_or_dir> --json                        # 离线只读完整性检查
```

轨迹按会话目录装配统一的 Span 树：模型请求、工具调用、耗时、Token 与缓存命中，可导出 Chrome Trace / Perfetto、OTLP 或零依赖单文件 HTML。详见[Trace 与可观测性](docs/guides/observability.md)。

## 安全与权限

- **沙箱**：`[sandbox] backend` 可选 `nsjail` / `bwrap` / `sandbox-exec` / `off`，配合读写白名单、网络开关与资源上限；Python 另有 WASI 沙箱。
- **工具面**：`enabled_tools` 白名单、审批模式、角色与委派深度共同决定模型能看到哪些工具；执行层按同一份 surface 再校验一次。
- **编辑协议**：Hashline（默认）或 Replace（可开模糊匹配与已见行强制），启动后固定，不随运行时猜测切换。

细节见[安全边界与故障排查](docs/guides/security-and-ops.md)与[工具与能力解析](docs/concepts/tools-and-capabilities.md)。

## 性能实测

以下数据来自已归档的发布测量记录，保留原始版本与口径；历史结果不作为当前 HEAD 的承诺。

在 Apple M4 Pro（macOS 15.7.7、`rustc 1.99.0`、`release` / `bench` 构建）下的实测数据：

| 类别 | 指标 | 实测值 | 口径 | 报告 |
|---|---|---|---|---|
| 运行时 | `runtime_start` P50 | `9.17 ms` | Mock | [v0.10.0](docs/development/benchmarks/v0.10.0-2026-11-27.md) |
| 运行时 | `tool_loop_50` 均值 | `0.873 ms/round`（总 `43.64 ms`） | Mock | [v0.10.0](docs/development/benchmarks/v0.10.0-2026-11-27.md) |
| 并发（50×10） | `tool / warm` 延迟 / 吞吐 | Avg `58.57 ms` · `48.47 rps` | Mock | [并发 Mock](docs/development/benchmarks/autoagents-bench-mock-2026-11-27.md) |
| 并发（50×10） | 进程 Peak RSS | `12.33 MB` | Mock | [并发 Mock](docs/development/benchmarks/autoagents-bench-mock-2026-11-27.md) |
| TUI 渲染 | 1 万条消息暖输入帧 P95 | `0.022–0.143 ms`（冷布局 `15.66–16.46 ms`） | Release | [v0.10.0](docs/development/benchmarks/v0.10.0-2026-11-27.md) |
| PTC 收益 | 工具回传 / 总 prompt | `−76.3%` / `−56.0%`（`tool` vs `off`） | 云 API | [PTC 对比](docs/development/benchmarks/ptc-modes-2026-11-27.md) |
| 长会话（选择投影） | 1,102 次请求的平均 / 峰值窗口 | `212.3K` / `426.5K` | 真实会话 | [选择投影长会话](docs/development/benchmarks/select-projection-2026-12-05.md) |
| 长会话（选择投影） | 省略历史消息 / 保留视图 | `92.5%`（2,031 / 2,195）/ `164` 条 | 真实会话 | 同上 |
| 长会话（选择投影） | 被省略的用户指令与计划消息 | `0 / 42` | 真实会话 | 同上 |
| 长会话（选择投影） | 策划开销占主模型 prompt | `1.07%` | 真实会话 | 同上 |

长会话样本取自一次真实开发会话：1,102 次请求、2,195 条消息、21 轮、24.6 小时、1,136 次工具调用；7 次选择投影全部提交，22 条用户指令与 20 条计划状态消息零省略，主会话零 `session://` 回查。短会话对照、投影明细与限制见同一记录；测量方法与索引见[性能与验证](docs/development/performance.md)。

---

## 仓库结构

| 路径 | 发布与版本 | 职责 |
|---|---|---|
| [crates/mink-cli](crates/mink-cli/README.md) | 应用线 `v1.0.0-rc.3` | 终端二进制 `mink`（REPL / Full & Inline TUI / `--print` / `--agent-jsonl` / `session check` / `trace`） |
| [crates/mink-server](crates/mink-server/README.md) | 应用线 `v1.0.0-rc.3` | Web 工作台服务端（REST + SSE + 内嵌前端 + 多端互控；关闭 `web-api` 可仅嵌入会话层） |
| [crates/mink-peer](crates/mink-peer/README.md) | 内部包 `1.0.0-rc.3` | 个人设备互控传输层：零 IP 局域网发现、中继客户端、Ed25519 RPK TLS 1.3 与 `mink-mux/1` |
| [crates/mink-relay](crates/mink-relay/README.md) | 内部包 `1.0.0-rc.3` | 独立自建跨网中继二进制（盲转发端到端加密流，零 `mink-core` 依赖） |
| [apps/web](apps/web/README.md) | 内嵌前端 `1.0.0-rc.3` | React Web 工作台源码；构建期嵌入 `mink-server`，鸿蒙版复用同一份 |
| [crates/mink-core](crates/mink-core/README.md) | crates.io `1.0.0-rc.2` | 核心运行时库（库名 `mink`）：主循环、工具面、PTC、v2 会话持久化与沙箱；`sdk-bin` 产出精简协议二进制 |
| [crates/mink-config](crates/mink-config/README.md) | crates.io `0.1.2` | 严格配置解析：分层 `.minkrc`、命名端点目录与凭据隔离 |
| [crates/mink-goal](crates/mink-goal/README.md) | crates.io `0.4.0` | 可选跨轮 Goal 编排（`GoalPlugin` / `GoalEngine`、独立只读审核与预算恢复） |
| [crates/mink-rim](crates/mink-rim/README.md) | crates.io `0.4.0` | 可选声明式微内核外环装配（`Scope` / `SeatRegistry` / `RimProfile` / `RuntimeAssembler`） |
| [crates/mink-mcp](crates/mink-mcp/README.md) | crates.io `0.4.1` | 可选 MCP 客户端扩展（stdio / Streamable HTTP、信任钉扎与 `auto` 暴露降级） |
| [crates/mink-trace](crates/mink-trace/README.md) | crates.io `0.1.3` | 离线只读 Trace 装配与导出（Perfetto JSON / OTLP / 自包含 HTML 报告） |
| [crates/mink-dag](crates/mink-dag/README.md) | crates.io `0.2.1`（实验） | 可独立使用的持久化 DAG 工作流引擎：检查点、子图 map/join、条件路由与命令驱动 |
| [mink_agent](mink_agent/README.md) | PyPI `1.0.0-rc.2` | Python SDK（`mink-agent`，wheel 内置同版本 `mink-core` 二进制） |
| [docs](docs/start/overview.md) | 文档与官网 | 中文用户/集成/参考/机制文档与静态官网源码（`docs/index.html`） |
| [scripts](scripts) | 工程与运维脚本 | 含 v1→v2 会话离线迁移（`migrate_sessions_v1_to_v2.py`）、发布校验、基准与 E2E 验证脚本 |
| [.minkrc.example](.minkrc.example) | 配置模板 | 完整 `.minkrc` 分组配置示例（端点、上下文、沙箱、PTC、联网与恢复参数） |

- **鸿蒙手机版**：独立仓库 [mink-hmos](https://github.com/fierceX/mink-hmos)（MIT，preview）——`mink-core` 与 `mink-server` 会话层跑在设备 App 进程内，工具经宿主注入的执行后端在本机执行，界面复用 `apps/web`，只有模型推理走云端。

## 开发

```bash
cargo test --workspace                      # 工作区默认测试
cargo fmt --all -- --check                  # 格式检查
cargo clippy --workspace --all-targets --all-features -- -D warnings
make feature-matrix                         # feature 组合编译矩阵
make bench-check                            # 运行时基准套件自检
```

子目录契约见各 crate 的 `AGENTS.md`，仓库级规范见 [AGENTS](AGENTS.md)。

## 文档

- **入门**：[文档总览](docs/start/overview.md) · [快速开始](docs/start/quickstart.md) · [升级到 1.0](docs/start/upgrading.md)
- **交互界面**：[终端与 TUI](docs/surfaces/terminal.md) · [Web 工作台](docs/surfaces/web.md) · [多端互控与中继](docs/surfaces/peers.md)
- **核心能力**：[会话、计划与多模态](docs/guides/collaboration.md) · [跨轮目标与 DAG 编排](docs/guides/autonomy.md) · [工具、技能、PTC 与 MCP](docs/guides/extensions.md) · [上下文与用量](docs/guides/context-and-usage.md) · [Trace 与可观测性](docs/guides/observability.md) · [安全边界与故障排查](docs/guides/security-and-ops.md)
- **系统集成**：[Rust 集成](docs/integration/rust.md) · [Python 集成](docs/integration/python.md) · [扩展契约](docs/integration/extensions.md)
- **接口参考**：[配置参考](docs/reference/configuration.md) · [工具参考](docs/reference/tools.md) · [Goal 契约](docs/reference/goals.md) · [机器协议](docs/reference/protocols.md) · [HTTP 与 SSE API](docs/reference/http-api.md)
- **内核设计**：[架构与运行时](docs/concepts/architecture.md) · [状态、投影与多模态](docs/concepts/context.md) · [工具与能力解析](docs/concepts/tools-and-capabilities.md) · [恢复与信号](docs/concepts/recovery-and-signals.md)
- **记录与规范**：[CHANGELOG](CHANGELOG.md) · [AGENTS](AGENTS.md) · [MIT License](LICENSE)
- **参考项目**：[oh-my-pi](https://github.com/can1357/oh-my-pi) · [bash-agent](https://github.com/lloydzhou/bash-agent) · [dsh](https://github.com/deepseek-ai/deepseek-harness)
