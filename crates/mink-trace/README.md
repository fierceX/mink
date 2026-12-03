# mink-trace

Read-only offline session trace builder and exporter for `mink`.

`mink-trace` loads persisted `session.json`, `turns.jsonl`, `events.jsonl`,
`usage.jsonl`, and recursive `subagents/` directories via
`mink::runtime::session::SessionReader` into a normalized `TraceGraph`, and
exports:

- Chrome Trace / Perfetto JSON (`to_perfetto_json` / `to_perfetto_value`)
- OpenTelemetry GenAI OTLP/JSON (`to_otlp_json` / `to_otlp_value`)
- Self-contained single-file interactive HTML report (`to_html`)
