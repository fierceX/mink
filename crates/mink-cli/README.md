# mink-cli

> 更新日期：2026-12-26

`mink-cli` 是 workspace 内部应用包（随应用线 `v1.0.0-rc.1` 发布，不发布到 crates.io）。它依赖 [`mink-core`](../mink-core/README.md)，提供面向终端用户的完整 `mink` 二进制入口，支持单次 prompt、REPL、Full / Inline TUI、stream-json、`--agent-jsonl` 以及 `mink session check` 离线会话完整性检查。

面向 Python SDK 的精简 `mink-core` 二进制位于 [`crates/mink-core`](../mink-core/README.md)（通过 `--no-default-features --features sdk-bin --bin mink-core` 构建），不包含 Goal、MCP 或终端 UI 依赖。

## 包内容

- `src/cli/`：`mink` CLI adapter，负责参数解析、配置合并、sandbox re-exec 与模式分发。
- `src/ui/`：REPL / 普通终端输出实现。
- `src/tui/`：ratatui Full / Inline 双 TUI surface，共享结构化 transcript、工具卡片、Markdown、输入、剪贴板图片暂存（`clipboard.rs` / `attachments.rs`）、详情面板、通知与 session replay。
- `src/main.rs`：`mink` thin wrapper。

## 构建

```bash
# 默认终端二进制，包含 REPL / TUI / MCP（不含 PythonSandbox）
cargo build -p mink-cli --release

# 额外启用 PythonSandbox（WASI CPython 沙箱，引入 wasmtime）
cargo build -p mink-cli --release --features python-sandbox

# 无默认 feature 的最小 mink 二进制
cargo build -p mink-cli --release --no-default-features --bin mink

# SDK 精简二进制 mink-core（由 mink-core 提供，不含 TUI / REPL / Goal / MCP / PythonSandbox）
cargo build -p mink-core --release --no-default-features --features sdk-bin --bin mink-core

# SDK 精简二进制，手动加入 PythonSandbox
cargo build -p mink-core --release --no-default-features --features "sdk-bin python-sandbox" --bin mink-core
```

## Feature

| Feature | 说明 |
|---|---|
| `full-cli` | 默认 feature，包含 CLI + REPL + TUI + MCP（不含 PythonSandbox） |
| `cli` | 普通 CLI / REPL 基础能力 |
| `repl` | rustyline 交互输入 |
| `tui` | ratatui Full / Inline 双 TUI 界面 |
| `python-sandbox` | 可选，透传启用 `mink-core/python-sandbox` |
| `mcp` | 启用 `mink-mcp` 客户端集成 |

## 验证

```bash
make feature-matrix
cargo test -p mink-cli --all-features
```

更多用户说明见根项目 [README](../../README.md)、[快速开始](../../docs/start/quickstart.md)与[升级到 1.0 RC](../../docs/start/upgrading.md)。
