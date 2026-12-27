# 性能与验证

> 更新日期：2026-12-27；维护文档，不进入官网发布产物。

此页维护测量方法与结果索引。架构说明运行机制，集成页说明 API 契约；性能数字按日期保存在独立记录中，避免随实现说明更新而失去测试环境和版本边界。

## 测量结果

| 记录 | 内容与证据 |
|---|---|
| [Python SDK 三端沙箱测试：2026-12-27](benchmarks/python-sdk-sandbox-2026-12-27.md) | `509894a3` + `--agent-jsonl` Bridge 回退修复（dirty）下 `mink_agent` + `mink-core`（`sdk-bin`）在 macOS / FreeBSD 15.2 / Linux（`bwrap 0.6.1`）三端验证：单测、`scripts/test_sdk_sandbox.py`（3/3 PASS）及真实 DeepSeek API `allow_network=False/True` 双模式（6/6 PASS，key/秘密 0 命中、无残留） |
| [Linux 沙箱测试：2026-12-27](benchmarks/linux-sandbox-2026-12-27.md) | `234e3eec` + Linux 集成测试导入修复（dirty）下 bwrap 限制有效性（12 项单元测试、10 项 Linux 集成测试、release mock 对抗 41/41、fail-closed/网络开关/PTC）、真实 DeepSeek API 探针 23/23 与对抗 13/13；启动中位数 26.64/36.40/43.57 ms（off/on-net/on-bridge），峰值 RSS 均值 16.79/20.28/33.33 MiB，进程树 CPU 均值 11.69/21.76/27.12 ms；bwrap 不执行 `max_memory_mb`/`max_pids`（本机无 nsjail），记录测试编译缺陷修复 |
| [FreeBSD 沙箱测试：2026-12-27](benchmarks/freebsd-sandbox-2026-12-27.md) | clean `e20d503` 下 jail 限制有效性（12 项单元测试、7 项 FreeBSD 集成测试、mock 对抗、真实 DeepSeek API 6 次工具调用尝试）、启动耗时（中位数 11.46/16.81/18.84 ms）与进程树 RSS/CPU 对比；重启后补测 rctl：修复 `memoryuse` 规则字节格式（`e68acf8`），`max_pids` 生效，`max_memory_mb` 因 FreeBSD 上游 Bug 284815 对匿名内存不生效；记录 Host LLM Bridge 双进程内存开销 |
| [mink-dag 调度与持久化 2026-12-13](benchmarks/dag-2026-12-13.md) | 空驱动批量刷盘前后与缓存续跑，10 至 5,000 节点单次测量 |
| [选择投影长会话实测：2026-12-05](benchmarks/select-projection-2026-12-05.md) | 两场真实会话（1,102 / 325 次请求）的窗口、投影省略与保护性核对；真实模型样本，不含金额折算与对照实验 |
| [v0.10.0 运行时与 TUI：2026-11-27](benchmarks/v0.10.0-2026-11-27.md) | `v0.10.0`（`f0f53bd`）release `--quick` + `tool_loop_50/request_build_800k` 与 TUI release 基准；标注沙箱限制（`ps_rss_kb=0`、`sandbox_start` 不可用） |
| [并发 Agent Loop（Mock 后端）：2026-11-27](benchmarks/autoagents-bench-mock-2026-11-27.md) | `mink-core 0.10.0` release、`autoagents_bench` 示例（50 请求 / 10 并发、`llm-only cold` / `tool cold` / `tool warm`）；**Mock 后端测试结果**，不含真实 API 与 HTTP/SSE 开销 |
| [PTC 模式收益实测：2026-11-27](benchmarks/ptc-modes-2026-11-27.md) | 同一问题下 `off`（3 组）与开启 PTC `tool`（5 组）云 API 均值对比（工具回传 `−76.3%`、非缓存 input `−63.3%`、总 prompt `−56.0%`） |
| [运行时：2026-10-03](benchmarks/runtime-2026-10-03.md) | Apple M4 Pro 全量矩阵、独立密度测试、部分失败/中断记录；脱敏 JSON 和日志随仓库保存 |
| [TUI：2026-10-04](benchmarks/tui-2026-10-04.md) | 渲染、可变尾部、PTY/tmux/SSH 输入延迟和正确性检查；保留原维护者的测量口径与限制 |
| [请求投影重构：2026-10-19](benchmarks/request-projection-2026-10-19.md) | mock backend 的 `tool_loop_20/50` 前后对照；同源 bench 用例在基线 commit 与重构工作树上各跑一次，保留 dirty 标记与单次观测限制 |
| [Goal 历史写入成本：2026-10-29](benchmarks/goal-history-2026-10-29.md) | 0/10/100 条已归档 Goal 历史下创建新草案的克隆、序列化与持久化耗时；mock runtime，多次独立 session 样本 |

历史报告保留其原始 commit 与 dirty 标记，不作为当前 HEAD 的性能承诺。不同用例顺序、feature、工具链、fd 上限和 RSS 采样方式的结果不能直接归因于代码改动。

## 运行时基准

运行时性能与资源占用由 `crates/mink-core/benches/runtime_bench.rs` 测量，
所有 LLM 流量使用可注入的 mock backend，因此数字反映 mink 自身开销（不含模型延迟）。

```bash
cargo bench -p mink-core --bench runtime_bench              # 全量矩阵
cargo bench -p mink-core --bench runtime_bench -- --quick    # 缩减矩阵
cargo bench -p mink-core --bench runtime_bench -- --list     # 列出用例
./scripts/bench-runtime.sh                                   # 记录机器/OS/commit/rustc 并留存报告
make bench-quick                                             # 同上，缩减矩阵
```

### 只测可写恢复

用 `./scripts/bench-runtime.sh --cases recovery_ --reps 3` 运行 1 万、10 万和 100 万条消息的恢复样本。可指定单个用例前缀，在独立进程比较 RSS。样本在临时目录流式生成，使用无压缩状态、无待处理输入的交替文本。每次测量从启动开始，到 Runtime 可用为止，随后核对已提交序号和历史文件长度。RSS 采样包含关闭，文件描述符计数在循环外采集。结果受文件系统缓存影响，不包含冷盘读、活跃上下文投影、模型首轮或大量待恢复回执。完整历史读取和首轮耗时另见 `replay_`。

用例矩阵：

| 用例 | 回答的问题 |
|------|-----------|
| `process_start` / `process_start_cli` | benchmark 空子进程 / CLI `--version` 的 spawn 到退出开销 |
| `runtime_start` / `session_create` | 已有 session 重启 / 全新 session 成本 |
| `idle_1/100/1000` | 服务化 session 密度（RSS、线程数、创建/关闭耗时） |
| `mock_turn_no_tool` / `mock_turn_1_tool` | Agent Loop 固定开销 / 工具派发开销 |
| `tool_loop_20` / `tool_loop_50` | 单用户输入内 20/50 个工具 round 的请求准备与工具派发开销 |
| `request_build_800k` | 约 2.4MB / 800K token 活跃历史的单轮请求准备（禁用自动压缩） |
| `sse_1k/10k` | 内存 mock 事件流交付（events/s、pending backlog；不经过网络 SSE 解析） |
| `replay_1k/10k/100k` | 会话恢复（读盘 + 首请求投影） |
| `turns_500/2000` | 长会话内存曲线 |
| `compact_10/100` | 达到目标摘要请求数的整段工作负载成本与内存 |
| `goal_history_0/10/100` | GoalStore 历史增长时创建新草案的状态克隆、序列化与持久化成本 |
| `concurrent_32/64/128` | 新建 runtime + 一轮 mock turn + shutdown 的并发吞吐 |
| `subagent_fanout_2/4/8` | 子代理扇出调度 |
| `sandbox_start` | 隔离 worker 成本（sandbox re-exec + runtime + 回合） |

指标口径（平台名称记录在 JSON `meta`，工作负载指标在 `samples[].extra`）：

- 延迟为重复集合的 P50/P95/min/max/mean，单位 `ms`；重复次数由 `--reps` 覆盖。
- 内存：Linux 用 `/proc/self/status` 的 `VmRSS`；macOS 用 `ps -o rss=`（当前值）；两平台均以 20ms 间隔采样当前 RSS 峰值。macOS 的 RSS 会高估真实 footprint（分配器保留），容量评估建议
  结合 `vmmap` 复核。
- 用例在同一进程内顺序执行，内存为进程累计值；每个用例的 `extra` 记录各自基线
  （`rss_before_kb`）与峰值，长会话用 `rss_curve` 观察趋势。

`scripts/bench-runtime.sh` 把机器、OS、commit（dirty 标注）、rustc/cargo 版本、RSS 口径
与 fd limit 写入报告头，并在 `target/bench/` 留存同名 JSON（结构化）与 txt（人类可读）。

### 判定与限制

- `--case` 按名称前缀选取，可用逗号列出多个前缀；`--reps` 只覆盖使用重复集合的用例，须大于 0。密度、长会话、SSE、压缩与 fanout 保留其固定工作负载。
- 当前报告格式为 v2：`selected_cases`、`skipped_cases`、`failures` 明确区分选择、不可用和失败。失败后仍保存已有样本/诊断并返回非零；密度创建不足、沙箱未完成、子代理未执行均不能算完整通过。旧版存档不补造这些字段。
- CLI 启动用例使用 `MINK_BIN` 或 `target/release/mink`，不存在时显式跳过；需要该项时先构建匹配版本的 release CLI。它测 `--version`，不代表 TUI 启动。
- `compact_*` 的 `ms_per_compaction` 是包含启动和普通 turn 的整段耗时除以摘要请求数，不是纯摘要延迟，也不是逐次 checkpoint 发布耗时。
- `n=1` 时 p50/p95 同为唯一观测；长会话和并发的 n 是同一次运行里的 turn/任务数，不是多次独立运行。比较回归须重新进行独立重复测量。
- 日志中的诊断事件丢失与 `AgentEventStream` 进度积压是两条通道；后者 `backlog_dropped=0` 不能证明磁盘诊断事件完整。Linux/macOS 之外的资源计数未实现，零占位不能解释为零占用。
- Linux `fds_*` 统计 `/proc/self/fd` 条目，macOS 统计 `lsof -p` 输出行（含非数字映射项）；后者是占用代理，比较时使用相同方式及前后增量，不混用两平台的绝对计数。

### 验证套件

```bash
make bench-check       # mock 工作负载、错误回执、缺 CLI 跳过、低 fd 上限部分失败
make bench-quick       # 缩减性能矩阵；仍会写磁盘、创建多会话
```

`bench-check` 不设硬性延迟/RSS 门槛，避免将机器负载噪声当作功能回归。完整矩阵按需运行，不在常规 CI 中测量千会话和十万条历史。

### 独立宿主恢复

`python3 scripts/test_core_host.py --cycles 10000` 在临时目录用 crates.io 的 `mink-core 1.0.0-rc.1` 和本地模拟后端生成一轮 v2 会话，再用当前源码的独立宿主续写一轮并反复关闭、重开。仅启用 `runtime`，每 100 次及最后一次关闭后检查完整性和消息数，最后按字节验证旧历史前缀。默认两次用于冒烟验证。

报告为开发构建的启动延迟（微秒）、整段进程耗时和可用时约每秒一次的 `ps` RSS 采样（KiB）。短进程可能只采到启动瞬间，未采到的进程不报告内存值。该用例验证同一会话重复恢复，不能代替长对话、多宿主并发或真实模型运行。

## TUI 测量

[TUI 实现与维护](tui.md)定义缓存、阅读锚点、分批绘制和 Inline 释放边界；[TUI 测量记录](benchmarks/tui-2026-10-04.md)保存特定日期的数字、操作脚本和限制。
`scripts/bench-tui.py` 测合成 TestBackend 绘制，`scripts/verify-tui-pty.py` 测输入到终端输出和退出恢复。两者不能与运行时 mock turn 或 CLI `--version` 时间混合比较。

## 结果入库规则

日常输出继续写 `target/bench/`，不批量提交临时产物。选定结果时新增 `benchmarks/<主题>-<日期>.md`，附同目录 `data/` 中的结构化报告与必要日志，记录机器、OS、工具链、源码版本、配置、单位、样本含义和失败/跳过情况；旧记录保持不变。

移除用户名、绝对项目/临时目录、主机身份、密钥和真实模型轨迹；保留数值及警告，不删除失败来改善结论。脱敏规则和原文件/入库文件的 SHA-256 随证据登记。没有保存原始样本时须明确说明，不从汇总值重建不存在的观测。

## 与其他文档的关系

[架构与运行时](../concepts/architecture.md)与[Rust 集成](../integration/rust.md)引用此入口查找容量测量；[上下文与用量](../guides/context-and-usage.md)定义模型计量，性能报告只引用该口径。维护者从根 README / AGENTS 进入本页，变更日志记录套件与修复，不承载整张性能表。
