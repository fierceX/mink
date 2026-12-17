# mink-core

> 更新日期：2026-12-17

`mink-core` 是对外发布的 Rust 包；库 crate 名为 `mink`。

这个子包承载可嵌入的 agent runtime 与核心能力，不包含 REPL/TUI 的具体终端实现。默认库构建（`default = ["runtime"]`）不生成任何二进制入口；启用可选 feature `sdk-bin`（`--no-default-features --features sdk-bin --bin mink-core`）时可构建供 Python SDK / Agent JSONL 协议使用的精简 `mink-core` 二进制。完整终端二进制 `mink` 位于 workspace 内部包 [`mink-cli`](../mink-cli/README.md)。

## 包内容

- `mink::runtime` / `mink::prelude`：Rust 嵌入式入口，提供唯一 shutdown owner `AgentRuntime`、可克隆 `AgentRuntimeHandle`、分组子模块 `mink::runtime::{llm, tools, vfs, ptc, ui}`、Python 宿主 PTC（`RunCode`）、异步 `EventSink`、流式事件和 turn outcome。
- `mink::sdk_protocol`：Agent JSONL 协议类型和 SDK 适配。
- `mink::runtime::session`：只读会话发现、历史读取与用量汇总。停止写入后可用 `SessionReader::integrity_check()` 检查会话。
- 启用 `config-file` 后可用 `mink::config_file` 解析配置。默认运行时只使用 `mink-config` 基础类型。
- `src/agent`、`src/tools`、`src/session`、`src/llm`：Mink 的主循环、工具、持久化和 LLM 流式客户端核心。

跨轮 Goal 编排与声明式外环装配不在本包内：分别由独立可选 crate `mink-goal` 与 `mink-rim` 通过公开扩展接缝组合；只嵌入 runtime 的宿主无需引入它们。

## 依赖方式

需要 Rust 1.99+。主要面向 macOS 与 Linux（Unix-first）运行时验证；Windows 为最佳努力兼容（`subprocess_python` PTC 与内置 OS 沙箱仅支持 Unix，需在受限/非 Unix 平台通过 `with_shell_backend()`、`with_python_backend()` 或 `with_ptc_runtime()` 注入自定义实现）。`wasi_python`（`python-sandbox` feature）目前处于实验状态，默认 CI 未附带 `python.wasm` 真机端到端校验。

```toml
[dependencies]
mink = { package = "mink-core", version = "1.0.0-rc.1", default-features = false, features = ["runtime"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
anyhow = "1"
```

```rust
use mink::prelude::{AgentOptions, AgentRuntime};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let rt = AgentRuntime::start(
        AgentOptions::new("/tmp/mink-session", ".")
            .with_api_key(std::env::var("DEEPSEEK_API_KEY")?)
            .with_model("flash"),
    ).await?;

    let outcome = rt.run_turn("解释这段代码").await?;

    // 本轮 LLM 请求的 Token 汇总
    let u = &outcome.usage;
    println!("billing_turn_id: {}", outcome.billing_turn_id);
    println!("input: {}, cache_read: {}, output: {}",
             u.tokens.input_tokens, u.tokens.cache_read_tokens, u.tokens.output_tokens);

    // 每笔 LLM 请求明细
    for record in &outcome.usage_records {
        println!("  request {}: kind={:?}, status={:?}",
                 record.request_id, record.kind, record.status);
    }

    // usage.jsonl 文件路径（完整历史记录）
    println!("usage file: {}", outcome.session.usage_path.display());

    rt.shutdown().await?;
    Ok(())
}
```

## 详细说明

[Rust 集成](https://fiercex.github.io/mink/#docs/integration/rust.md)说明可靠流、Busy 门禁与 shutdown；[扩展契约](https://fiercex.github.io/mink/#docs/integration/extensions.md)说明 backend、只读 VFS 和初始化扩展；[配置参考](https://fiercex.github.io/mink/#docs/reference/configuration.md)与[上下文与用量](https://fiercex.github.io/mink/#docs/guides/context-and-usage.md)维护完整定义。

可运行示例：[custom_llm_backend.rs](examples/custom_llm_backend.rs)、[redb_vfs.rs](examples/redb_vfs.rs)、[web_api.rs](examples/web_api.rs)。
