# mink-mcp

MCP (Model Context Protocol) client integration (`McpHub`, `McpPlugin`) for [`mink-core`](https://crates.io/crates/mink-core), supporting `stdio` and `streamable-http` transports plus optional [`mink-rim`](https://crates.io/crates/mink-rim) bundle assembly.

Requires Rust 1.99+.

## Usage

```toml
[dependencies]
mink = { package = "mink-core", version = "1.0.0-rc.1", default-features = false, features = ["runtime"] }
mink-mcp = "0.3"
```

See the main [mink](https://github.com/fierceX/mink) repository for transport features (`stdio`, `streamable-http`, `rim`) and trust policy documentation.
