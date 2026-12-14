# mink-dag
更新日期 2026-12-13

调度内核仅依赖通用 Rust 库。内置驱动由 mink feature 隔离，CommandDriver 由 command feature 隔离。TOML 和 Rust 使用同一编译器。动态 Map 只能展开一层。
任务执行前必须持久化开始记录。未知副作用不得静默重试。测试使用模拟驱动。
`Node.title` 与 `Pool`/超时/重试一样不计入 `Plan::fingerprint()`；任何影响执行语义的字段必须进入驱动 `fingerprint`。
`Outcome.timing`/`metrics`/`reused` 与 `Instance` 的新字段只增不改，必须保持对旧版 `journal.jsonl`/`checkpoint.json` 的反序列化兼容。`Outcome.reused` 永不序列化：`join`/`map` 的 `results` 嵌入上游 `Outcome`，持久化运行期标记会让缓存命中改变下游缓存键；复用信息只走 `Instance.reused` 与 `instance_settled` 事件。嵌套 `Report`（map 逐项）的运行字段恒为零值且不带 `instances`，不得引入随运行变化的值。
每次运行结束（含超时、取消、错误）必须写检查点，保证已完成节点可续跑。
`DagEvent` 不带凭据、输入或产物内容，`Observer::on_event` 必须非阻塞。
CommandDriver 只执行宿主显式注册的可执行文件：禁止 shell、先 `env_clear()` 再注入白名单，Unix 下每次尝试独立进程组并在取消时回收整组。输出端口名与 `file:<rel>` 相对路径在 `validate` 阶段校验；共享 cwd 的旧文件首次执行 fail-closed、重试归档到 `previous/`；stdout/stderr 有单流内存上限（超出后排空管道并判失败）。取消回收（SIGTERM 宽限、stdin 与输出排空）必须落在运行时两秒宽限内，且 `libc::kill` 仅在 pgid > 0 时发送。
运行 cargo test -p mink-dag 和 cargo clippy -p mink-dag --all-targets -- -D warnings。feature 矩阵同样通过：--no-default-features、--features mink、--features command。
检查点必须校验运行身份、摘要、前缀和增量链。输入挂载只交付经验证的独立副本，禁止可写硬链接。执行器的进程权限由宿主控制。运行租约在 fork 继承窗口内做有界重试（最长 50ms），持续被占仍 fail-closed。
