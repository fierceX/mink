# mink-trace

Read-only offline session trace builder and exporter for `mink`.

`mink-trace` loads persisted `session.json`, `turns.jsonl`, `events.jsonl`,
`usage.jsonl`, and recursive `subagents/` directories via
`mink::runtime::session::SessionReader` into a normalized `TraceGraph`, and
exports:

- Chrome Trace / Perfetto JSON (`to_perfetto_json` / `to_perfetto_value`, with dynamic concurrent sub-lanes across turns, LLM requests, tools, and PTC)
- OpenTelemetry GenAI OTLP/JSON (`to_otlp_json` / `to_otlp_value`)
- Self-contained CSP-hardened single-file interactive HTML report (`to_html`, zero external CDN/script dependencies)

It never writes the session directory, starts no runtime, and needs no API key:
`mink trace export <session_ref_or_dir>` reads the same on-disk data offline with `include_tool_io = false` by default and
produces deterministic byte-identical output for the same input.

## Usage

```toml
[dependencies]
mink-trace = "0.1"
```

```bash
mink trace export 20261203-073710-27a2a310 --format html -o trace.html
```

## Documentation

- [导出 trace](https://fiercex.github.io/mink/#docs/guides/trace-export.md)
- [离线 Trace 装配与导出](https://fiercex.github.io/mink/#docs/concepts/trace-observability.md)
- [Trace 契约](https://fiercex.github.io/mink/#docs/reference/trace.md)
- [AGENTS.md](https://github.com/fiercex/mink/blob/main/crates/mink-trace/AGENTS.md) — invariants for contributors

## Tests

```bash
cargo test -p mink-trace
```
