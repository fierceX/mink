# Microkernel Rim Invariants (`mink-rim`)

> 归属：`crates/mink-rim/`；更新日期：2026-12-07；架在 `mink-core` 极简可逆接缝之上的可选声明式外环微内核 crate。

## 关键不变式

- **零反向耦合**：`mink-core` 对 `mink-rim` 零依赖；`mink-rim` 仅通过 `mink::runtime` 与 `mink::runtime::ext` 公开接缝装配和撤销扩展（由 `crates/mink-core/tests/public_api_boundary.rs` 守护）。
- **实例级所有权与作用域隔离**：禁止进程全局单例；`RimSession` 与根 `Scope` 绑定到单个 `AgentRuntime` 的 `on_closing`（排空前联动 `root_scope.close()`）与 `teardown` 栈；`Scope::try_fork` 并发下保证继承父 closing；`RimSession` 区分 `root_scope`（`""`，全会话含子代理）、`primary_scope` / `fork_scope`（`"primary/..."`，仅主代理）与 `try_fork_subagent_scope`（`"subagent/<id>"`，仅该子代理及其后代），并结合 `scopes_related` 实现挂点隔离。
- **零残留与异步 LIFO 撤销**：`Disposer` 同时支持同步闭包（`Disposer::sync` / `Disposer::new`）与异步工厂（`Disposer::async_fn`）；`Scope::dispose_async` / `dispose_async_with_timeout` 在锁外按严格 LIFO 顺序递归异步释放子作用域与所有清理器（错误/超时记录到 `DisposeReport` 而不短路后续清理）；`RimSession::shutdown` 统一编排 `runtime.shutdown().await` → `root_scope.dispose_async().await`；已释放作用域上的迟到注册立即撤销；`try_push_labeled` / `try_push_labeled_async` 在 closing/disposed 时原子回滚并拒绝挂入；子作用域提前释放后父作用域通过 `spent_when` 自动剪枝。
- **三态显式仲裁与 Fail-Closed 去重**：`SeatRegistry<P>` 只返回 `Ok(Arc<P>)` 或 `UnknownProvider` / `Unavailable` / `Ambiguous`，禁止静默降级或盲猜；重复同 ID 注册返回 `SeatError::DuplicateProvider`，关闭态作用域返回 `SeatError::ScopeClosed`；`SeatHub` 在 `RimInstallContext`、`RimPostStartContext` 与 `RimSession` 间共享并在 `resolve_seat` 中遵循 `seat_overrides`，宿主传入的进程共享 `SeatHub`（`start_runtime_with_seats`）不会因单会话退出而释放。
- **原生异步两段式启动与原子回滚**：`RimBundle` 为原生 `async_trait`，分为启动前 `install` 与启动后 `post_start`（用于 `GoalEngine::attach` 等需 live handle 的扩展）；`RuntimeAssembler::assemble_options` / `assemble_options_with_seats` 消费 `AgentOptions` 所有权并在未知 bundle、重复启用同 ID bundle、非法 `bundle.id()`（通过 `try_fork` 返回 `Err`，绝不 panic）或任意 `RimBundle::install` 失败时立即丢弃半成品 `options` 并触发已创建 `Scope` 的异步 LIFO 回滚；`start_runtime` / `start_runtime_with_seats` 在 `AgentRuntime::start` 或任意 `post_start` 失败时先关闭 runtime 再异步 LIFO 回滚 `Scope`；`mink-core::runtime::tools::RuntimePlugin` 仅作无配置纯 Rust 快捷方式。
