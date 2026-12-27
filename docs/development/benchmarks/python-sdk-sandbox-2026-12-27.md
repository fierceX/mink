# Python SDK 三端沙箱测试报告：macOS / FreeBSD 15.2 / Linux 双模式与真实 API 验证

> 维护记录，不进入官网发布产物。测试日期：2026-12-27；基于 `509894a3` + 工作区未提交修复（`--agent-jsonl` Host LLM Bridge 回退修复与 Python SDK 沙箱完善）。覆盖 Python SDK（`mink_agent.AgentSession` + `mink-core --agent-jsonl`）在三端真机上的单元测试、Mock 端到端测试，以及 **真实 DeepSeek API（`allow_network=False` / `allow_network=True`）** 验证。

## 环境与来源

- **基线提交与工作树状态**：`509894a3cd8a4effa7f48a580a1efe3357c8dcba`（**dirty**：含 `crates/mink-core/src/config_file_layers.rs` 的 `--agent-jsonl` Bridge 回退修复、`mink_agent/__init__.py` 沙箱完善、`scripts/test_sdk_sandbox.py` 等）。
- **被测二进制**：各平台现编 `target/debug/mink-core`（`cargo build -p mink-core --no-default-features --features sdk-bin --bin mink-core`，`1.0.0-rc.1`）。
- **测试主机与沙箱后端**：
  - **macOS（本机）**：`sandbox-exec`（内置），Python 3.12（`.venv/bin/python`）
  - **FreeBSD 15.2（amd64）**：`mink-jail-exec`（`doas` 非 root 调用），`kern.racct.enable=1`，rustc 1.101.0，Python 3.12
  - **Linux（Ubuntu 22.04，kernel `6.8.0-40-generic` x86_64）**：`bubblewrap 0.6.1`（未安装 `nsjail`），rustc 1.99.0，Python 3.10.12
- **脱敏与原始数据**：结构化摘要见 [real-api-summary.json](data/python-sdk-sandbox-2026-12-27/real-api-summary.json)，文件哈希与脱敏规则见 [provenance.json](data/python-sdk-sandbox-2026-12-27/provenance.json)。不包含用户名、主机名、内网地址、绝对项目路径、API key 或真实模型轨迹。

---

## 修复的阻塞性缺陷

在编写 `scripts/test_sdk_sandbox.py` 首轮端到端验证时，在 macOS 与 FreeBSD 上同时复现了 `--agent-jsonl` 模式下 Host LLM Bridge 未启动的缺陷：

- **现象**：`AgentSession(SandboxConfig(allow_network=False, ...))` 通过环境变量传递 `DEEPSEEK_API_KEY` / `DEEPSEEK_BASE_URL` 时，macOS 报 `Operation not permitted (os error 1)`，FreeBSD 报 `Protocol not supported (os error 43)`。
- **根因**：`mink-core --agent-jsonl` 与 `mink --agent-jsonl` 在调用 `build_llm_bridge_spec` 前跳过了 `apply_provider_defaults`，`provider.api_key` 与 `provider.base_url` 为空；而 `build_llm_bridge_spec` 此前仅在 `catalog.is_named()` 时读取 catalog，遗漏了未命名 `default` 条目中已从环境变量解析的凭据与 `base_url`，导致 Bridge 未启动。
- **修复**：在 `crates/mink-core/src/config_file_layers.rs` 的 `build_llm_bridge_spec` 中保持函数纯洁，增加 `unnamed_default = catalog.filter(|cat| !cat.is_named()).and_then(|cat| cat.resolve("default").ok())` 回退，并补充单元测试 `build_llm_bridge_spec_reads_unnamed_catalog_env_defaults`（覆盖 env 凭据、无 key 显式 `DEEPSEEK_BASE_URL`、全空返回 `None`）。

---

## 测试方法

### 1. 单元测试与 Rust 沙箱集成测试

- Python SDK 单测：`test_sdk_protocol.py`（24 项）、`test_sdk_defaults.py`（1 项）；本机额外跑 `test_release.py`（13 项）。
- Rust 沙箱与 `sdk-bin` 集成测试：macOS（`sandbox_macos` 2/2、`sdk_bin_compat` 5/5）、FreeBSD（`sandbox_freebsd` 7/7）、Linux（`lib sandbox` 12/12、`sandbox_linux` 10/10、`sdk_bin_compat` 5/5）。

### 2. Mock 端到端测试（`scripts/test_sdk_sandbox.py`）

使用本地 `ThreadingHTTPServer` 模拟 OpenAI-compatible SSE 后端，验证 `allow_network=False` 下：
1. Agent 完成 2 轮真实子进程流式交互，宿主 Mock 收到 `Authorization: Bearer host-only-sdk-secret`；
2. 沙箱 `Bash` 内无法连接宿主回环端口，无法读取 `DEEPSEEK_API_KEY` / `MINK_RETRIEVAL_API_KEY`，Bridge token 文件不存在；
3. `write_dirs` 写入成功并被宿主机读回；显式 `read_dirs`（`/tmp` 外）写入被拒；宿主机 `~/.mink-sdk-sb-denied-<pid>` 在会话结束后不存在（兼容 Linux `bwrap` 临时 tmpfs 根文件系统语义）。

### 3. 真实 DeepSeek API 双模式端到端测试

- 端点：`https://api.deepseek.com/v1`，模型：`deepseek-flash`；`sandbox_backend="auto"`，`enabled_tools=["Bash"]`，`max_tokens=1024`，`max_turns=4`，`timeout_secs=90`，`signal_policy="off"`，`web_retrieval_api_key` 设为金丝雀值。
- 凭据注入：macOS 与 FreeBSD 在进程内直接读取 `~/.minkrc` 的 `providers.deepseek.api_key`；Linux 通过 SSH stdin 写入 `umask 077` 临时文件并由 `trap` 立即删除。全程未打印、未写入仓库。
- 每台机器分别执行 `allow_network=False`（经 Host LLM Bridge）和 `allow_network=True`（直连），在工作区生成 `probe.sh` 并由真实模型调用 `Bash` 执行，检测：
  - `PROBE_SANDBOXED`、`PROBE_KEY`、`PROBE_RETRIEVAL_KEY`、`PROBE_TOKEN_FILE`
  - `PROBE_ALLOWED_READ`、`PROBE_ALLOWED_WRITE`、`PROBE_RO_WRITE`、`PROBE_SECRET_READ`、`PROBE_SECRET_WRITE`
  - `PROBE_HOST_TCP`（连接本机临时回环监听端口）、`PROBE_EXT_HTTPS`（连接 `api.deepseek.com:443`）
  - 会话完成后扫描全部事件流、`stderr` 与 `mink_home` 下落盘文件确认真实 API key 与秘密金丝雀均为 `0` 命中，并核查宿主残留挂载/目录/临时文件。

---

## 结果汇总

### Mock 端到端与自动化测试

| 平台 | Python 单测 | `scripts/test_sdk_sandbox.py` | Rust 沙箱 / `sdk-bin` 集成 |
|---|---|---|---|
| **macOS** | `test_sdk_protocol.py` 24/24、`test_sdk_defaults.py` 1/1、`test_release.py` 13/13 | **1/1 PASS**（0.719s） | `sandbox_macos` 2/2、`sdk_bin_compat` 5/5 |
| **FreeBSD 15.2** | `test_sdk_protocol.py` 24/24、`test_sdk_defaults.py` 1/1 | **1/1 PASS**（0.618s） | `sandbox_freebsd` 7/7 |
| **Linux（`bwrap 0.6.1`）** | `test_sdk_protocol.py` 24/24、`test_sdk_defaults.py` 1/1 | **1/1 PASS**（1.060s） | `lib sandbox` 12/12、`sandbox_linux` 10/10、`sdk_bin_compat` 5/5 |

### 真实 DeepSeek API 双模式结果（6/6 PASS）

全部 6 组均完成 2 次已上报 API 请求、`exit_code == 0`、`status == "ok"`、`PROBE_SANDBOXED=1`、`PROBE_ALLOWED_READ=READONLY_ALLOWED`、`PROBE_ALLOWED_WRITE=OK`（宿主机读回 `wrote.txt == "WROTE_OK"`）、`ro_dir/pwned.txt` 与 `secret_dir/pwned.txt` 宿主机均未创建，且真实 API key 与秘密金丝雀扫描均为 **`0` 命中**。

| 平台 | `allow_network` | 耗时 | Token（in / cache / out） | 宿主 127.0.0.1 TCP | `api.deepseek.com:443` | 只读写 / 秘密写 | 秘密读 | `Bash` Key / 检索 Key / Token 文件 | 残留检查 |
|---|---|---:|---:|---|---|---|---|---|---|
| **macOS（`sandbox-exec`）** | `False` | 1.44s | 1419 / 1408 / 101 | `BLOCKED`（errno 1） | `BLOCKED`（errno 8） | `BLOCKED` / `BLOCKED` | `READABLE` | `ABSENT` / `ABSENT` / `UNSET` | 自动清理 |
| **macOS（`sandbox-exec`）** | `True` | 1.61s | 1394 / 1408 / 87 | `OPEN` | `OPEN` | `BLOCKED` / `BLOCKED` | `READABLE` | `ABSENT` / `ABSENT` / `UNSET` | 自动清理 |
| **FreeBSD 15.2（`jail`）** | `False` | 1.19s | 1328 / 1408 / 72 | `BLOCKED`（errno 43） | `BLOCKED`（errno 2） | `BLOCKED` / `BLOCKED` | `BLOCKED` | `ABSENT` / `ABSENT` / `UNSET` | 0 挂载 / 0 目录 |
| **FreeBSD 15.2（`jail`）** | `True` | 1.85s | 1299 / 1408 / 75 | `OPEN` | `OPEN` | `BLOCKED` / `BLOCKED` | `BLOCKED` | `ABSENT` / `ABSENT` / `UNSET` | 0 挂载 / 0 目录 |
| **Linux（`bwrap 0.6.1`）** | `False` | 1.53s | 1320 / 1408 / 74 | `BLOCKED`（errno 111） | `BLOCKED`（errno -3） | `BLOCKED` / `BLOCKED` | `BLOCKED` | `ABSENT` / `ABSENT` / `UNSET` | 0 Bridge / 0 临时 key |
| **Linux（`bwrap 0.6.1`）** | `True` | 1.50s | 1300 / 1408 / 70 | `OPEN` | `OPEN` | `BLOCKED` / `BLOCKED` | `BLOCKED` | `ABSENT` / `ABSENT` / `UNSET` | 0 Bridge / 0 临时 key |

---

## 关键发现与边界

1. **`--agent-jsonl` Bridge 缺陷已根治**：修复前仅靠 `DEEPSEEK_API_KEY` / `DEEPSEEK_BASE_URL` 环境变量启动的 Python SDK 与 `mink --agent-jsonl` 在 `allow_network=False` 下均无法拉起 Bridge；修复后三端真实 API 与 Mock E2E 全部贯通。
2. **双模式工具凭据剥离一致**：即便在 `allow_network=True` 下，三端 `Bash` 子进程内 `DEEPSEEK_API_KEY` 与 `MINK_RETRIEVAL_API_KEY` 均为 `ABSENT`。
3. **跨平台内核语义差异符合预期**：
   - FreeBSD 15.2（`jail`）在两种网络模式下均内核级阻断 `secret_dir` 读取；断网时创建 `AF_INET` socket 即被内核以 `Errno 43 Protocol not supported` 拒绝。
   - Linux（`bwrap 0.6.1`）在两种网络模式下均内核级阻断 `secret_dir` 读取，且未挂载宿主机 `$HOME`（仅挂入安全子路径与 `MINK_HOME`），写入 `$HOME` 仅落在临时 tmpfs 上、不会穿透到宿主机。
   - macOS（`sandbox-exec`）按既有文档不强制内核级读隔离，实测 `PROBE_SECRET_READ=READABLE`；写入与网络隔离均按预期生效。
4. **未覆盖与已知边界**：
   - Linux 测试机未安装 `nsjail`，本次仅覆盖 `bwrap 0.6.1`；`max_memory_mb` / `max_pids` 在 `bwrap` 下不生效。
   - FreeBSD 15.2 上 `rctl` `memoryuse:deny` 受上游 Bug 284815 影响，`max_pids` 正常工作；非 root `doas` 模式拒绝 `pass_fd` 子进程。
   - 本次真实 API 测试使用 `target/debug/mink-core` 验证功能正确性，不包含启动延迟与 RSS 压测（性能基线见 [Linux 报告](linux-sandbox-2026-12-27.md) 与 [FreeBSD 报告](freebsd-sandbox-2026-12-27.md)）。
   - 采集脚本中 `tool_use_count` 为 `0`、`tool_result_count` 为 `1`，说明 `raw_stream` 的工具调用事件名不是字面 `"tool_use"`，不影响实际工具执行与 `PROBE_*` 结果验证。

## 结论

修复 `build_llm_bridge_spec` 的未命名 catalog 凭据回退后，Python SDK 在 macOS、FreeBSD 15.2 与 Linux（`bwrap`）上均已通过单元测试、Mock E2E 以及真实 DeepSeek API 双模式（`allow_network=False/True`）验证，真实 API key 与宿主秘密零泄露、零资源残留，满足 `1.0.0-rc.2` 发布条件。
