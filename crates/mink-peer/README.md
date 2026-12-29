# mink-peer

> 更新日期：2026-12-29

`mink-peer` 是 Mink 多端互控的独立传输与信任层（workspace 内部包，独立维护内部版本号，当前 `0.15.0`，不发布到 crates.io）。

## 职责边界

- **端到端身份与加密**：基于 Ed25519 原始公钥（RPK）的双向 TLS 1.3（`PeerIdentity`），跨网仅认证 64 位主机指纹，不依赖 IP；`IdentityMismatch` 绝不降级。
- **传输抽象与多路复用**：`TransportBackend` / `CompositeRouter` 抽象已认证双向字节流，`mink-mux/1` 提供带信用流控的帧多路复用。
- **局域网直连（`lan`）**：mDNS 同子网附近发现与已配对设备互见、多网卡 Happy-Eyeballs 并发竞争建连与自动回切 LAN。
- **多组中继客户端（`relay`）**：对接多组自建 [`mink-relay`](../mink-relay/README.md)（最多保存 16 组、并发启用 4 组），支持 `Auto`（RTT 择优 + 活跃隧道防抖）与 `Preferred`（指定优先 + 故障回退/回切）、被动 Ping/Pong RTT 采集、`spki_pin_sha256` 证书指纹钉扎、`gate_token` 配对门禁与节点级增量热更新。
- **信任与邀请存储**：`$MINK_HOME/peer/peers.json`（schema v4，自动迁移 v1–v3）与 `mink-pair-v2` 邀请码编码/多中继指纹交集校验（`relay_fps` + 兼容 `relay_fp`）。

操作与部署说明见[多端互控与中继](../../docs/surfaces/peers.md)，架构细节见[架构与运行时](../../docs/concepts/architecture.md#独立扩展-crate-与互控边界)。
