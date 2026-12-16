# 沙箱与安全

> 更新日期：2026-12-16

限定访问范围、审批和平台隔离。


## 操作起点

先明确工作目录与读写白名单，再选择平台支持的隔离方式。验证允许目录可读、禁止目录不可写；Rust 同进程 runtime 不自动隔离宿主，完整进程隔离需要 worker。

## 沙箱与安全

### mink-server 跨网部署与 HTTP 边界

`mink-server` 自身不提供登录、Token 或 TLS，默认只监听 loopback 地址 `127.0.0.1`（监听地址在监听前先校验 `IpAddr`，绑定非 loopback 地址时在 stderr 打印明确警告）。会话工具可以执行 Bash/Python 并读写 server 文件系统。需要从其他机器访问时，显式设置 `MINK_SERVER_HOST` 或 `--host`，并放在带 TLS 与身份认证的反向代理之后（反代域名需配置 `MINK_SERVER_ALLOWED_HOSTS`），或限制在受信内网；部署侧负责限制访问源。REST 与 SSE 走同一入口。服务端现已对 REST/静态资源启用 gzip/brotli，SSE 不压缩以避免逐帧缓冲。

- **来源与头部防护**：HTTP 中间件校验 `Host`、`Origin` 与 `Sec-Fetch-Site`，阻止跨站页面或未知 Host 调用 API；为响应附加 `X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY` 与 `Referrer-Policy`，为 API 附加 `Cache-Control: no-store`，为 HTML 附加 CSP，并仅对 `assets/*` 指纹资源设置 `immutable` 缓存。
- **载荷与文件边界**：API 默认请求体上限 2 MiB（`/attachments` 为 16 MiB），未匹配 `/api/*` 路由统一返回 404 JSON 信封；`/files` 与 `/artifacts/{name}` 使用 `O_NONBLOCK | O_NOFOLLOW` 并校验普通文件类型与 1 MiB 上限，拒绝符号链接/FIFO/设备文件，目录遍历上限 `2000` 项并返回 `truncated` 标记。

### 设备互控与自建中继边界

- **本地管理隔离**：`/api/peers/**` 管理路由与配对接口仅在 `mink-server` 绑定回环地址且未放开额外允许主机时挂载，并受 `local_guard` 校验（严格比对回环 `Host`、`Origin`、`Sec-Fetch-Site`，拒绝 `Forwarded`/`X-Forwarded-For` 与 `HEAD` 请求）。
- **最小权限与显式白名单**：互控默认关闭；配对确认后默认不授予控制权（需在邀请端勾选「同时允许它控制本机」或随后在被控端显式开启「允许本机被控」与单设备权限）；远端请求只能通过 `/api/peers/{peer}/proxy` 访问会话与只读文件/计划/目标/产物端点，配置修改、端点凭据与普通文件上传/删除默认屏蔽。
- **端到端加密与中继盲转发**：端到端链路运行 Ed25519 RPK TLS 1.3 双向公钥认证（跨网连接不依赖 IP，仅认 64 位主机指纹），配对基于一次性秘密与 EKM 8 位核对码，`IdentityMismatch` 绝不降级；自建 `mink-relay` 默认 fail-closed（未配置 `--token` 或 `--allow-peer` 拒绝启动），支持 `spki_pin_sha256` 证书指纹钉扎与 `gate_token` 配对窗口门禁，仅盲转发加密流，但中继侧仍可观察连接元数据与流量字节数。

### 进程级沙箱

通过 OS 原生工具（Linux nsjail/bubblewrap、macOS sandbox-exec）包裹 Mink 进程。

`.minkrc` 的 `[sandbox]` 段：

```toml
[sandbox]
enabled = true
backend = "auto"                 # nsjail | bwrap | sandbox-exec | off
read_dirs = ["src", "tests"]
write_dirs = ["src"]
allow_network = true

# 仅 Linux nsjail cgroup：
max_memory_mb = 1024
max_pids = 64
timeout_secs = 7200
```

### 平台差异

| 功能 | Linux nsjail | Linux bwrap | macOS sandbox-exec |
|------|-------------|-------------|---------------------|
| 写入限制 | ✅ 内核强制 | ✅ 内核强制 | ✅ 内核强制 |
| 读取限制 | ✅ 内核强制 | ✅ 内核强制 | ❌ 不生效 |
| 网络隔离 | ✅ namespace | ✅ namespace | ❌ 不生效 |
| memory/pids 资源限制 | ✅ cgroup | ❌ 不执行 | ❌ 不执行 |
| 后台自动启用 | ✅ | ✅ | ✅（写入限制） |

macOS 写入白名单同时包含所声明目录与可解析的真实路径，临时目录和会话存储同样处理；例如 `/var/folders` 的真实路径可能位于 `/private/var/folders`。目录尚不存在时尝试解析已有父目录，避免符号链接别名使允许的写入返回 `EPERM`。

### 启动机制

Mink 检测 `[sandbox] enabled = true` 后自动通过 `exec()` 装入沙箱，设置 `MINK_SANDBOXED=1` 防无限递归。
不可用的后端会 fatal 退出，不会静默降级。

### PythonSandbox（CPython WASI 沙箱）

在 wasmtime + CPython WASI 中执行 Python，WASI 级进程隔离，无网络、无子进程、无 C 扩展。

**准备工作：** 下载 [cpython-wasi-build](https://github.com/brettcannon/cpython-wasi-build) 发布的 Python 3.13+ WASI 包：

```bash
curl -sL "https://github.com/brettcannon/cpython-wasi-build/releases/download/v3.13.13/python-3.13.13-wasi_sdk-24.zip" -o python-wasi.zip
unzip python-wasi.zip -d cpython-wasi
```

项目结构：
```
cpython-wasi/
├── python.wasm          # ~29MB
├── lib/python3.13/
└── LICENSE
```

配置：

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

`enabled_tools` 是精确列表；`PythonSandbox` 必须显式列出。

路径权限规则：
- 仅在 `read_dirs` / `write_dirs` 中声明的目录可访问
- `write_dirs` 优先于 CWD 只读
- 路径穿越（`../`）无法逃逸 preopen 范围

## 8. 部署注意

- **单二进制分发**：`target/release/mink-server` 即可（含前端），无需 node/npm
- **重启更新前端**：嵌入产物随 `cargo build` 更新——修改前端后需**重新构建 mink-server** 再重启
- **多进程一致性**：core lease 锁文件是跨进程稳定对象，不依赖 PID 存活判断；CLI、Rust、Python worker 和 server 的可写 runtime 在恢复前互斥，server 冲突返回 409。只读 Reader 不持锁或自动续跑；运行中的工具实际退出前保留租约。详见 [Goal 契约](../reference/goals.md)。
- **超时保护**：`MINK_SERVER_TURN_TIMEOUT`（默认 7200s，2 小时）防止 LLM/工具挂起卡死 running 状态；
  超时后进入 forced terminal 并关闭该会话 runtime
- **安全**：单用户部署假设；`sk-fake`/受限 key 可用于测试环境
