# mink-server

> 更新日期：2026-12-17

`mink-server` 是 workspace 内部应用包（随应用线 `v1.0.0-rc.1` 发布，不发布到 crates.io），提供单二进制 Web 工作区服务器（REST + SSE + 内嵌 `apps/web` 前端）以及局域网/跨网多端互控能力，与 `mink-cli` 共享同一 `~/.mink/projects` 会话目录。

## 构建与运行

源码构建需要 Rust 1.99+ 与 Node.js ≥ 22.22.2（npm）：

```bash
npm ci --prefix apps/web
cargo build --release -p mink-server
./target/release/mink-server                     # 默认监听 8765 端口，读取 ~/.minkrc
```

常用开发与部署参数：

```bash
MINK_SERVER_PORT=9000 ./target/release/mink-server
./target/release/mink-server path/to/mink-server.toml
MINK_SERVER_DEV_WEB=apps/web/dist ./target/debug/mink-server   # 前端热迭代：直接服务磁盘产物
```

配置优先级：环境变量 > `mink-server.toml` > 项目 `<cwd>/.minkrc` > 用户 `~/.minkrc` > 默认值。

## Feature

| Feature | 说明 |
|---|---|
| `web-api` | 默认启用：REST / SSE 接口与内嵌 Web 工作台 |
| `peer-lan` | 默认启用：局域网 mDNS 发现与 LAN 直连互控（经 `mink-peer`） |
| `peer-relay` | 默认启用：跨网中继与 `mink-pair-v2` 主机指纹配对（配合 `mink-relay`） |
| `mcp-http` | 可选：支持 Streamable HTTP MCP Server 集成 |

## 详细文档

- 使用指南：[Web 工作台](../../docs/surfaces/web.md)、[多端互控与中继](../../docs/surfaces/peers.md)
- 接口契约：[HTTP 与 SSE API](../../docs/reference/http-api.md)
- 升级迁移：[升级到 1.0 RC](../../docs/start/upgrading.md)
