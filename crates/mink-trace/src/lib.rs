//! Read-only offline trace assembly and export for `mink` session directories.
//!
//! Parses persisted `session.json`, `turns.jsonl`, `events.jsonl`, `usage.jsonl`,
//! and recursive `subagents/` into a normalized [`TraceGraph`], then exports to
//! Chrome Trace / Perfetto JSON, OpenTelemetry GenAI OTLP/JSON, or a
//! self-contained interactive HTML report.

pub mod builder;
pub mod html;
pub mod model;
pub mod otlp;
pub mod perfetto;
pub mod schema;

pub use builder::load_trace;
pub use html::to_html;
pub use model::{
    LoadOptions, SpanKind, SpanStatus, TimingSource, TraceGraph, TraceSpan, TraceSummary,
};
pub use otlp::{to_otlp_json, to_otlp_value};
pub use perfetto::{to_perfetto_json, to_perfetto_value};
pub use schema::HTML_CSP;
