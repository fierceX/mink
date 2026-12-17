# mink-relay

> 更新日期：2026-12-17

`mink-relay` 是面向 Mink 多端互控的轻量自建中继服务端（workspace 内部包，独立维护内部版本号，当前 `0.15.0`，不发布到 crates.io，对 `mink-core` 零依赖）。

## 设计要点

- **端到端盲转发**：只转发已加密的 WebSocket 字节流，不解析明文载荷，也不代替被控端做业务授权。
- **默认 fail-closed**：未配置 `--token` 或 `--allow-peer` 时拒绝启动（除非显式传入 `--unsafe-open-dev`）。
- **控制面鉴权**：支持可选 Bearer 令牌（双令牌平滑轮换）、PeerId 白名单与 Ed25519 challenge 签名校验。

## 快速运行

```bash
cargo build --release -p mink-relay
./target/release/mink-relay --listen 0.0.0.0:8443 --token "<secret>"
```

完整部署、TLS 反向代理、SPKI 证书钉扎与安全边界见[多端互控与中继](../../docs/surfaces/peers.md)。
