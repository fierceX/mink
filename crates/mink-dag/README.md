# mink-dag

可嵌入的单机持久化 DAG 调度库：模块化工作流、逐项子图、条件路由、汇合、只读产物副本、检查点续跑，以及可选的内置驱动。

## 核心概念

每个模块声明 `schema = "mink-dag/v1"`。`imports` 相对当前模块解析。节点使用 `action`、`graph`、`switch`、`join` 四选一，其中 `graph` 加 `map` 按字段组合的摘要展开子图（只能展开一层）。输入引用 `input.name`、`node.port`、`node.outcome` 或 Map 的 `item`，末尾问号允许缺失并返回 `null`。`when` 引用布尔端口。`after` 为各上游指定可接受的状态列表，Join 仅用其键指定成员。Join 提供 `results` 和 `summary`。Map 结果以稳定摘要为键。

节点可声明人读 `title`；它只用于展示，不计入 `Plan::fingerprint()`，修改标题不会使缓存失效。

## 最小示例

```rust
use mink_dag::*;
use std::collections::BTreeMap;

let plan = Graph::load("examples/pipeline/pipeline.toml".as_ref())?;
let (bus, mut events) = BroadcastObserver::new(256);
let report = plan
    .run(
        Run::new(root, "daily-pipeline", &driver)
            .with_concurrency(8)
            .with_deadline_ms(Some(30 * 60 * 1000))
            .with_observer(bus),
        BTreeMap::from([("records".into(), serde_json::json!(records))]),
    )
    .await?;
assert_eq!(report.status, RunStatus::Succeeded);
let trace = report.to_trace_json();
```

## 运行报告与观测

- `Run` 通过 `Run::new(root, id, driver)` 构造，可用 `with_concurrency`、`with_deadline_ms`、`with_observer`、`with_reset`、`with_retry_confirmed` 组合。`concurrency` 默认 4，`deadline_ms` 为 `None` 或 `0` 表示不限。
- `Report::instances` 为每个实例给出 `status`、`kind`（`task` / `graph` / `map` / `switch` / `join`）、`node_id`（模块内节点名）、`title`、`step_id`（`{map_id}.{相对路径}`，同一逻辑步骤在各 item 间稳定）、`item_key`（map 项摘要）、`dependencies`、`reused`、墙钟耗时、本次运行的 `attempts` 与驱动 `metrics`。下游无需再正则解析 `map` 实例名或反推拓扑边。
- `Report::to_trace_json()` 输出 `mink-dag-trace/v1` 自包含文档：运行元信息、全量实例与由依赖推导的有序 `edges`。渲染留在宿主。
- `Observer` 只收到 owned `DagEvent`（`run_started`、`attempt_started`、`attempt_finished`、`instance_settled`、`run_finished`），回调必须非阻塞；事件不含凭据、输入或产物内容。`BroadcastObserver` 提供 `tokio::sync::broadcast` 扇出，慢订阅者丢旧事件而不阻塞调度。
- `RunStatus`：`succeeded`（完整）、`partial`（有任务成功但图不完整）、`failed`（零成功任务）、`timed_out`（`deadline_ms` 触发）。`timed_out = true` 时已完成节点仍写入检查点，放宽期限重跑会直接复用。
- 无论成功、超时、取消还是报错，运行结束都会写检查点。

## 缓存、持久化与恢复

宿主实现 `Driver`，`fingerprint` 必须覆盖脚本、提示词和外部资源版本。`execute` 返回 `ExecuteResult`：声明的具名输出加通用 `metrics`。`file` 输出使用本次 `Attempt.dir` 下的文件相对路径，发布后以 SHA256 摘要引用运行根目录下 `artifacts` 中的文件。`directory` 输出按相对路径生成文件清单（不保留空目录）。在消费节点声明 `mounts = ["tree"]`，引擎会按摘要验证并复制到本次尝试的 `inputs/tree`，文件设置为只读，输入值替换为本地路径。仅挂载来自可信生产者的清单。宿主负责进程隔离、清理和权限。

运行目录须私有且受信任。日志保存输出与错误，禁止写入凭据。恢复校验检查点及日志前缀摘要，只反序列化并应用后续记录；日志读取仍与字节数成正比。并发开始记录合并刷盘，执行前等待持久化，普通完成记录在下一批开始或最终检查点提交，外部副作用完成时单独刷盘。`reset` 指定需重跑的完整任务路径，后继按实际输入变化失效。`external` 标识外部副作用，未确认时停止自动重试，仅在宿主对账后向 `retry_confirmed` 传入允许重试的实例路径。超时先通知 `Attempt.cancel`，最多等待两秒清理，再丢弃未结束的执行 future。驱动负责停止子进程。示例使用合成数据。

`Outcome` 与检查点对旧版 `journal.jsonl` / `checkpoint.json` 保持反序列化兼容：缺少 `timing`、`metrics`、`reused` 的历史记录照常恢复。

`reused` 是本次运行的实例事实，只发布在 `Report.instances` 与 `instance_settled` 事件上，不写入 `Outcome`。`join`/`map` 的 `results` 会嵌入上游 `Outcome`，若把该标记序列化进去，续跑命中缓存时 `results` 字节就会变化，进而使所有下游任务（含 LLM 任务）失效重算。因此续跑复用不改变上游 `Outcome` 的内容，下游缓存键保持稳定。

语义边界：`results` 仍内嵌完整 `Outcome`（含 `timing`：journal 序号、墙钟与耗时）。显式 `reset` 重跑某上游节点时，即使它产出了相同 `outputs`，消费 `results` 的下游节点仍会因 `timing` 变化而重算；消费 `join.summary` 或直接消费上游端口则不受影响。这是“重跑就是你要求的重算”的既定设计。`map` 嵌入的嵌套 `Report` 固定使用零值运行字段且不带 `instances`，以免同样的问题从另一条路径进门。

## 驱动与 feature 开关

默认启用 `mink` 和 `command`。只用调度器时设置 `default-features = false`，再按需打开。

- `mink`：内置 `MinkDriver`，在隔离 runtime 中运行提示词，返回 `text`、`usage` 与声明的文件端口，并把 `driver`、`session_dir`、`sessions` 与标准 `usage` 汇总（请求数、输入/输出/缓存 token）写入 `metrics`。
- `command`：内置 `CommandDriver`，执行宿主显式注册的可执行文件。`program` 必须命中 `programs` 白名单，`args` 逐参数替换 `{{inputs}}` 与 `{{attempt_dir}}`，不经过 shell；子进程先 `env_clear()`，仅注入 `inherit_env` 白名单与 `spec.env`；Unix 下每次尝试独立进程组，取消时以 `SIGTERM`/`SIGKILL` 回收整组并 `wait()`。输出端口支持 `stdout_text`、`stdout_json` 与 `file:<相对路径>`，端口名与相对路径在 `validate` 阶段校验；共享 cwd 下已存在的 `file` 目标在首次执行时 fail-closed，重试时先归档到 `attempt.dir/previous/<rel>`，避免把上一次的残缺文件当作本次产物。stdout/stderr 各自有内存上限（默认 16 MiB，可用 `with_max_output_bytes` 调整）：超出后继续排空管道防止子进程阻塞，然后以 `stdout|stderr exceeds N bytes` 判为失败并保留截断日志。取消回收（进程组终止、stdin/输出排空）限制在运行时两秒宽限内。

`CompositeDriver::register` 优先匹配精确名称，其次匹配最长的 `prefix`。运行前对全部节点（含未选中的分支）调用 `validate`。引擎另外计算实际输入、输出声明、挂载和副作用标记的摘要，调整池、退避、重试或调度超时不单独触发重跑。

`MinkDriver::new(root, revision)` 以宿主目录定位提示词和技能。`revision` 由宿主在后端、端点或外部资源语义变化时更新，禁止使用密钥。`provider` 从宿主注入的 `profiles` 解析。`prompts` 依次复用会话，支持 `file:`、以 `.md` 或 `.txt` 结尾的相对文件、`inline:` 文本和 `{{inputs}}` JSON 插值。每次尝试默认独立 cwd 和 home。共享 cwd 首次执行要求 `required_outputs` 不存在。重试将旧文件按相对路径归档到本次尝试的 `previous` 目录，拒绝覆盖、越界和符号链接。`isolated` 为保留字。`extra_read_dirs` 是宿主信任的额外只读路径，可指向工作目录以外的知识库。`with_worker_options` 用于将已配置的 `AgentOptions` 单次交给隔离进程内的驱动。使用 `attempt_trace` 读取本地会话。仅对可信工作流开放驱动，运行时配置本身不建立操作系统级隔离。

## 调度边界

每个 Run 共享命名资源，重复声明容量必须相同。任务必须同时持有全局和命名池许可，若第二项不可用，先释放已持有的许可再等待。图调用自身不占许可。可用 `Plan::run_with_cancel` 传入外部取消令牌。

对 Map 可设置 `min_success`、`min_ratio`，二者同时设置时均须满足。默认要求全部成功，`on_failure="partial"` 可接受部分成功，非空列表全部失败始终失败。超时后 `on_timeout="partial"` 保留已收集结果和子项状态，外层状态仍为 `timed_out`。条件支持 `!`、嵌套字段和与 JSON 字面量比较。示例见 `examples/pipeline/` 与 `tests/`。
