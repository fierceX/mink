# Core 正确性契约与验证入口

> 更新日期：2026-12-12。维护文档。下列测试钉住具体路径，覆盖边界见末节。

| 编号 | 所有者与约束 | 验证入口 |
|---|---|---|
| INV-01 | SessionLease / SessionWrites 持有唯一可写租约 | `reopen_after_process_exit`、`cancelled_shutdown` |
| INV-02 | Handle / InputInbox 拒绝过期写入 | `old_writer`、`old_inbox`、`backfill_title_is_exclusive_across_registries`、`stale_plan_cannot_remove_the_next_owners_draft`、`stale_goal_cannot_remove_the_next_owners_journal` |
| INV-03 | JSONL 保留完整记录，中部损坏拒绝续写 | `every_byte_cut_preserves_complete_history_and_recovers_once`、`invalid_interior_is_not_repaired` |
| INV-04 | Exchanges 按调用出现顺序配对 | `recover_crashed_tool_batch`、`recovery_replays_bound_confirm_once` |
| INV-05 | ConversationStore 对中断调用保留未知结果，不自动重放 | `interrupted_tool_output_and_teardown_do_not_replay` |
| INV-06 | 会话初始化重复恢复保持正式状态 | `reopen_after_process_exit` |
| INV-07 | CompactionEngine 通过投影保留完整历史 | `requests_rebuild_from_durable_session_logs`、`reopen_after_process_exit` 中的 projection 样本 |
| INV-08 | Projection 保持工具交换闭合并按实际请求估算预算 | `checks_persisted_references_without_writable_startup`、`candidate_estimate_matches_real_projection` |
| INV-09 | PlanStore / TodoStore / InputInbox 保持权威状态与历史一致 | `receipt_publish_after_history_failure_latches_and_restart_reconciles`、`reopen_after_process_exit` |
| INV-10 | TurnExecutor 丢弃损坏候选，避免执行其中的工具 | `damaged_attempt_discards_candidate_without_side_effects` |
| INV-11 | UsageCapture 对请求结算一次，未知用量显式记录 | `usage_settles_once_per_attempt`、`cancelled_compaction_records_unknown_usage` |
| INV-12 | TurnsJournal 按 billing_turn_id 区分正式终态 | `interrupted_tool_output_and_teardown_do_not_replay`、检查器的 invalid_turn |
| INV-13 | PersistenceFault 在无法确认发布时阻止后续状态写入 | `exhaustive_snapshot_publication_faults` |
| INV-14 | AgentRuntime 让关闭工作独立于等待者 | `cancelled_shutdown`、`runtime_shutdown_stops_orchestrator_before_disposing_lifecycle` |
| INV-15 | 格式预检允许旧会话续写，拒绝未知必需特性 | `unmarked_session_remains_writable_and_snapshot_versions_precede_recovery`、`incompatible_format_refuses_before_tail_repair` |
| INV-16 | 配置和请求恢复处理外部边界输入 | `impossible_timeout_is_invalid`、`structured_status_and_codes_precede_overflow_text` |

## 嵌入与跨平台检查

`tests/public_api_boundary.rs` 使用真实下游的导入路径和异步返回类型检查基础接口，固定 v3 状态字符串与不完整请求行为。PR 使用 cargo-semver-checks 对比目标基线，CI 单独构建 `sdk-bin` 并运行 `sdk_bin_compat`。定时工作流在 Linux、macOS 和 Windows 上执行会话恢复与离线检查。工作流定义本身不能证明某个平台已通过，需检查对应运行记录。

## 复跑与证据范围

```bash
cargo test -p mink-core --test integrity --test recovery --test invariants
cargo test -p mink-core --lib -- reopen_after_process_exit exhaustive_snapshot_publication_faults append_faults_repair every_byte_cut read_faults_abort_history todo_directory_loss
cargo test -p mink-cli --test cli_compat
```

子进程测试使用隔离临时目录。测试进程在选定边界调用进程退出，跳过 Rust 析构。父进程通过正常 Runtime 恢复两次，并用只读检查器和字节比较检查结果。Plan 覆盖未绑定回滚与已绑定补交，Input 覆盖登记后未消费，Todo 覆盖快照发布后未同步到模型。投影样本用权威发布接口构造缺少派生摘要的状态，事件样本模拟部分记录。Artifact 在正文同步后、索引打开前退出，孤立正文保留供检查。工具测试在执行前门控及 Read 输出过滤处中断，另有关闭时 teardown 中断。

正式历史读取会在缓冲区续读时注入错误，覆盖中途读取长记录与 EOF 检查。错误携带文件路径与物理行，测试要求原始字节保持不变。

Todo 测试以已持久化的原目录和旧快照为起点。假定文件同步使新正文先于替换持久化，目录同步持续失败时分别保留和撤销替换。两种情况下都重新载入两次，校验 revision、条目与 ID，且原写入者必须停止写入。此模型只覆盖丢失最后一次目录替换的情形。

同步文件操作测试通过测试线程局部状态逐个移动故障位置。原子替换覆盖临时文件创建、部分写入、flush、文件 sync、rename 和父目录 sync。追加覆盖 open、部分写入、flush 和文件 sync。失败后可能已有完整记录落盘，调用方应核对记录身份。普通会话追加和事件应答没有逐条掉电持久性保证。当前测试未模拟内核或设备写入重排、设备缓存丢失、外部操作恰好执行一次或所有文件系统的断电结果。
