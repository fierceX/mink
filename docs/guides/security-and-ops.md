# 安全边界与故障排查

> 适用版本：`v1.0.0-rc.2`

本页汇总 Mink 的工作区隔离、进程与 WASI 沙箱、Web 与互控安全边界，以及高频故障的快速定位手册。

## 进程级 OS 沙箱

在 `.minkrc` 中配置 `[sandbox]`，由 OS 原生隔离工具（Linux `nsjail` / `bubblewrap`、macOS `sandbox-exec`、FreeBSD `mink-jail-exec`）包裹 Mink 进程：

```toml
[sandbox]
enabled = true
backend = "auto"                 # nsjail | bwrap | sandbox-exec | jail | off
read_dirs = ["src", "tests"]
write_dirs = ["src"]
allow_network = true

# Linux nsjail cgroup 或 FreeBSD racct/rctl 开启时生效（FreeBSD 15.2 内存限制见下文）：
max_memory_mb = 1024
max_pids = 64
timeout_secs = 7200
```

启用后 Mink 自举装入沙箱并设置 `MINK_SANDBOXED=1` 防递归；所选后端不可用时直接 fatal 退出，绝不静默降级。当 `allow_network = false` 且已配置 Provider 路由时，外层薄宿主会启动会话私有 **Host LLM Bridge**（监听短路径 `0700` Unix Domain Socket，剥离沙箱环境变量中的真实 API Key，仅经白名单 `POST /v1/chat/completions` 透传 SSE 流式请求），因此沙箱内工具彻底断网且拿不到真实凭证，而 Agent 自身仍可正常调用 LLM。同进程 Rust runtime 不自动隔离宿主，需完整进程隔离时由 worker 子进程自举（见[Rust 集成](../integration/rust.md#沙箱)）。

| 能力 | Linux `nsjail` | Linux `bwrap` | macOS `sandbox-exec` | FreeBSD `jail` (`mink-jail-exec`) |
|---|---|---|---|---|
| 写入限制 / 读取限制 | 内核强制 / 内核强制 | 内核强制 / 内核强制 | 内核强制 / 不生效 | 内核强制 / 内核强制 |
| 网络隔离 | namespace + LLM Bridge | namespace + LLM Bridge | `(deny network*)` + LLM Bridge | `ip4/ip6=disable` + LLM Bridge |
| 内存与 PID 上限 | cgroup | 不执行 | 不执行 | `rctl`（需 `kern.racct.enable=1`；`max_pids` 生效，`max_memory_mb` 在 FreeBSD 15.2 受上游 Bug 284815 影响对匿名内存不生效） |

- **`allow_network = false` 边界说明**：独立客户端联网工具（`WebSearch` / `WebFetch`，走常规 TCP）会被内核拦截，且 `[web.retrieval]` 专用凭据同样从子进程剥离；但若端点显式开启服务端原生联网（`web.native_search` / `web.native_read_url`），请求仍走 Chat Completions 会穿过 LLM Bridge。建议在 `.minkrc` 中使用 `api_key_env` 而非明文 `api_key`。
- **macOS 路径解析与 Bridge 保护**：写入白名单同步放行声明路径与解析后的真实路径（如 `/var/folders` 与 `/private/var/folders`），避免符号链接别名导致 `EPERM`。无网模式下对 Bridge socket 目录追加 `(deny file-write*)`，仅放行到 `llm.sock` 的 `network-outbound` unix-socket 连接；注意 macOS 无父死信号机制，外层被 `SIGKILL` 时沙箱子进程可能不会立即退出。
- **Linux（Ubuntu 24.04+）userns**：若系统启用 `kernel.apparmor_restrict_unprivileged_userns=1`，`bwrap` 会因缺少非特权 userns 报错，需为 `bwrap` 配置 AppArmor profile、改用 `nsjail` 或在受信环境放宽 sysctl。
- **Windows**：内置 OS 沙箱为 Unix-only，建议使用容器或受限账户隔离。

### FreeBSD Jail 沙箱（`mink-jail-exec`）

`mink-jail-exec` 是仅依赖 `libc` 的精简临时 Jail 监工二进制（不发布到 crates.io）。完整安装步骤见[快速开始 · FreeBSD 安装与沙箱配置](../start/quickstart.md#freebsd-安装与沙箱配置)。

- **安装方式**：直接安装 Release 包 `mink-jail-exec-freebsd-amd64`，或源码构建：

  ```sh
  pkg install -y doas
  cargo build -p mink-jail-exec --release
  doas install -m 0755 -o root -g wheel target/release/mink-jail-exec /usr/local/bin/mink-jail-exec
  ```

- **最小权限 `doas.conf` 与自检**：

  ```text
  # /usr/local/etc/doas.conf（chmod 0600，root:wheel）
  permit nopass <user> cmd /usr/local/bin/mink-jail-exec
  ```

  ```sh
  doas -n /usr/local/bin/mink-jail-exec --help
  ```

  正常授权时该命令会打印 `usage: mink-jail-exec ...` 并退出 `1`；若 stderr 以 `doas:` 开头，说明规则未生效或路径不匹配。若二进制不在 `/usr/local/bin` 或 `PATH` 中，可设置环境变量 `MINK_JAIL_EXEC`（Python SDK 中用 `sandbox_jail_exec`）显式指定路径。
- **安全边界与内核限制**：
  - `doas` 模式下权威读取 `DOAS_USER`（拒绝越权 `--uid`/`--gid`），仅允许挂接目标用户自身可访问的目录（避免 `nullfs` 绕过父目录权限；普通文件在降权上下文内以 `O_NOFOLLOW | O_NONBLOCK` 读入并只读复制），且不挂接 `/usr` 根目录以防泄露 `/usr/home`。
  - FreeBSD < 15.1 缺失 `renameat2(2)` 时，独占会话目录发布自动回退为父目录 `..mink-publish.lock` 锁保护的排他重命名。
  - `rctl` 限额需在 `/boot/loader.conf` 开启 `kern.racct.enable=1` 并重启：`max_pids` 正常生效；`max_memory_mb` 使用 `memoryuse:deny`，但 FreeBSD 15.2 受上游 [Bug 284815](https://bugs.freebsd.org/bugzilla/show_bug.cgi?id=284815) 影响，规则可注册并计数却不能阻止匿名内存分配，暂不能作为可靠内存边界。
  - `doas` 会关闭 FD > 2，因此 FreeBSD 非 root 用户无法单独为走 `pass_fd` 的子进程（如独立沙箱化的 PTC `RunCode`）启用 `wrap_child_argv`；建议开启整会话 `[sandbox]`（PTC 将在会话 Jail 内原生运行），或以 root 身份运行。

## PythonSandbox（CPython WASI 沙箱）

默认构建不包含 `python-sandbox`；需显式启用（如 `cargo build -p mink-cli --release --features python-sandbox`）并下载 [cpython-wasi-build](https://github.com/brettcannon/cpython-wasi-build) 的 Python 3.13+ WASI 包（含 `python.wasm` 与 `lib/python3.13/`）后，可在 `wasmtime` 中无网络、无子进程、无原生 C 扩展地运行 Python：

```toml
[tools]
enabled_tools = ["Read", "Write", "Bash", "PythonSandbox"]

[sandbox_python]
wasm_path = "cpython-wasi/python.wasm"
stdlib_dir = "cpython-wasi"
timeout = 30
max_memory_mb = 256
read_dirs = ["./data"]
write_dirs = ["./output"]
package_dirs = ["./packages"]
```

`enabled_tools` 为精确白名单，`PythonSandbox` 须显式列出；路径穿越（`../`）无法逃逸 WASI preopen 边界。

## Web 服务端与多端互控边界

- **`mink-server` 网络隔离**：默认仅监听 `127.0.0.1` 且不内置登录/TLS。跨机暴露时须显式配置 `MINK_SERVER_HOST` / `--host` 并置于带认证与 TLS 的反向代理后（反代域名填入 `MINK_SERVER_ALLOWED_HOSTS`）。中间件严格校验 `Host`、`Origin` 与 `Sec-Fetch-Site`，附加 `nosniff`、`X-Frame-Options: DENY`、CSP 与 `Cache-Control: no-store`。
- **载荷与文件安全**：API 默认请求体上限 2 MiB（`/attachments` 与文件上传 16 MiB）；`/files` 与 `/artifacts/{name}` 使用 `O_NONBLOCK | O_NOFOLLOW` 校验普通文件与体积上限（文本/artifact 2 MiB、二进制 20 MiB），拒绝符号链接、设备文件与 `.minkrc` 预览（403）。
- **多进程互斥与超时**：会话由跨进程 `fs2` 租约锁互斥（server 冲突返回 409），只读 `SessionReader` 不持锁；`MINK_SERVER_TURN_TIMEOUT`（默认 7200 秒）防止挂起占满容量。
- **多端互控边界**：`/api/peers/**` 仅在绑定回环地址且无额外允许主机时挂载；配对默认不授控制权；端到端运行 Ed25519 RPK TLS 1.3 与 EKM 8 位核对码，`IdentityMismatch` 绝不降级；自建 `mink-relay` 默认 fail-closed 仅盲转发密文。详见[多端互控与中继](../surfaces/peers.md)。

## 故障排查手册

定位问题时先记录完整错误前缀、会话 ID 与失败步骤，再结合以下分类检查：

### 模型、认证与缓存

```bash
# 检查 API key 与端点连通性
curl -H "Authorization: Bearer $DEEPSEEK_API_KEY" https://api.deepseek.com/v1/models

# 开启 verbose 查看请求与工具细节
mink -m flash -v "hello"

# 查看信念变化、前缀快照指纹与请求级缓存明细
grep '"belief"' events.jsonl | jq '{type, belief}'
grep '"prefix_snapshot"' events.jsonl | jq '{version, fingerprint, dependency_fingerprint}'
cat usage.jsonl | jq '{input_tokens, cache_read_tokens, cache_creation_tokens}'
```

- **缓存命中率排查**：比对 `events.jsonl` 中 `prefix_snapshot` 指纹是否漂移；`cache_read_tokens` 优先解析 `prompt_tokens_details.cached_tokens`，命中率不计入 `cache_creation_tokens`。
- **`ArgumentInvalid`**：由内置有界格式恢复反馈给模型重试，通常无需手工干预。

### 会话格式 v2、锁冲突与持久化故障

- **`unsupported session format` 或旧会话不可见**：1.0 RC 要求 SessionFormat v2。停止写入后按[升级到 1.0](../start/upgrading.md)运行 `scripts/migrate_sessions_v1_to_v2.py` 离线升级，切勿手改 `session-format.json`。
- **`Corrupt: message_address` 或工具配对损坏**：停止写入后运行 `mink session check <session> --json` 定位具体行号；`recoverable` 先备份再由兼容版本打开续写，`corrupt` 保留原件并在副本排查或从备份恢复。
- **残留 `.mink-initializing`**：新会话初始化中途中断所致；保留目录核查，勿复制到损坏目录，`Direct`/`HomeScoped` 可换名新建。
- **`session.lock` 冲突 / `persistence fault`**：锁冲突说明其他进程正持有写租约，勿强删锁文件；持久化闩锁须先核对磁盘空间与权限，再关闭重开会话恢复。

### 沙箱、PTC、编辑恢复与 Goal

- **Linux `bwrap` 报 `setting up uid map: Permission denied`**：Ubuntu 24.04+ AppArmor 限制非特权 userns，按上文放行或改用 `nsjail`。
- **FreeBSD `mink-jail-exec` 未找到或 `doas` 拒绝**：确认 `/usr/local/bin/mink-jail-exec` 属主为 `root:wheel`、权限 `0755`，并运行 `doas -n /usr/local/bin/mink-jail-exec --help` 校验 `/usr/local/etc/doas.conf`；排查异常中断残留时可执行 `mount | grep mink-jail` 与 `doas -n ls -A /var/run/mink-jail`（正常应为空）。
- **PTC（`RunCode`）版本拒绝**：要求 Unix 环境与 **Python ≥ 3.10**（macOS 15 需显式配置 Python 3.10+ 路径）；Windows/受限宿主需通过 `with_shell_backend()` / `with_python_backend()` / `with_ptc_runtime()` 注入实现。
- **`[edit-recovery]` / `execution outcome unknown`**：前者提示重读受影响文件核对 diff；后者表示超时/中断时外部写入可能已生效，核实实际状态后再决定重试（Goal 中须先 `/goal reconcile <证据>`）。
- **Goal 状态异常**：`mink-server` 与 Rust 宿主重启后不自动续跑 active goal，需显式点击「恢复」；`blocked` 需同一阻断连续达到 `blocked_after_consecutive_rounds`（默认 3）轮才停止；Web 中 `/goal verified` 不可用说明服务端未设置 `MINK_GOAL_CHECK`；`409` 表示并发修改了同一 revision，刷新快照后重试。
- **LAN 直连受阻**：Wi-Fi 隔离、VPN、防火墙或手机后台冻结会阻断局域网直连，建议在互控设置中启用自建 `mink-relay` 并设为「局域网优先，失败走中继」。
