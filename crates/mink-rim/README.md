# mink-rim

Optional declarative microkernel rim (`Scope`, `Disposer`, `SeatRegistry`, `RimProfile`, `RimBundle`, `RuntimeAssembler`) built on top of [`mink-core`](https://crates.io/crates/mink-core).

Requires Rust 1.99+.

## Usage

```toml
[dependencies]
mink = { package = "mink-core", version = "1.0.0-rc.1", default-features = false, features = ["runtime"] }
mink-rim = "0.3"
```

See the [Extension Contracts](https://fiercex.github.io/mink/#docs/integration/extensions.md) and [Architecture](https://fiercex.github.io/mink/#docs/concepts/architecture.md) docs in the main [mink](https://github.com/fierceX/mink) repository for details.

## Demo

Run the zero-network end-to-end demo (demonstrating async `RimBundle::install` / `post_start`, `SeatHub` resolution, `ToolOutputFilter` redaction, and strict LIFO `RimSession::shutdown`):

```bash
cargo run -p mink-rim --example rim_demo
```
