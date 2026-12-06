# mink-rim

Optional declarative microkernel rim (`Scope`, `Disposer`, `SeatRegistry`, `RimProfile`, `RimBundle`, `RuntimeAssembler`) built on top of [`mink-core`](https://crates.io/crates/mink-core).

Requires Rust 1.99+.

## Usage

```toml
[dependencies]
mink = { package = "mink-core", version = "0.12", default-features = false, features = ["runtime"] }
mink-rim = "0.1"
```

See the [Extension Contracts](https://fiercex.github.io/mink/#docs/integration/extensions.md) and [Architecture](https://fiercex.github.io/mink/#docs/concepts/architecture.md) docs in the main [mink](https://github.com/fierceX/mink) repository for details.
