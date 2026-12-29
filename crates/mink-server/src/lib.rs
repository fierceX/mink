//! mink-server 的库表面：会话注册表与运行时，供桌面二进制与嵌入式宿主共用。
//!
//! `web-api` feature 才编入 axum 路由（`api`）与前端资产（`web_assets`）。
//! 移动端嵌入依赖本 crate 并 `default-features = false`，只取 `session`——
//! 这一层没有任何 HTTP 类型，因此可以在没有监听端口的进程里直接驱动多个
//! 会话。桌面二进制默认开启 `web-api`，行为与拆分前一致。

// 关闭 `web-api` 时（移动端嵌入），原本只被路由层消费的接缝（事件投影、
// 准入许可、中间件辅助）在本 crate 内不再有调用者。它们仍是会话层对外契约
// 的一部分，保留原样以保证两种编译单元行为一致。
#![cfg_attr(not(feature = "web-api"), allow(dead_code, unused_imports))]

pub mod bridge;
pub mod notifications;
pub mod session;

#[cfg(feature = "web-api")]
pub mod api;
#[cfg(feature = "peer")]
pub mod peer;
#[cfg(feature = "web-api")]
pub mod web_assets;
